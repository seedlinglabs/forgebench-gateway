//! From the client's Chat request to the provider's.
//!
//! The options are few and small, so there is one set of rules for them. Messages and tools are
//! large. If [`plain`] can tell that they stay as they are, the provider gets the client's
//! bytes with a few cuts. Otherwise they are parsed, edited, and only what changed is written
//! again. Both ways give the same request, and `tests/` checks that they do.

use crate::catalog::{self, Provider, Rules};
use crate::plain::{self, Facts};
use crate::tree::{self, CACHE, is, strip_key, truthy};
use bytes::Bytes;
use gw_size::{Api, Extra, Sizes, estimate_tokens, scan_request, token_sizes};
use gw_types::{
    ApiRequest, Body, Call, ErrorKind, Family, GatewayError, JsonText, Operation, PyStyle, Splice,
    Value, py_dumps,
};
use std::borrow::Cow;
use std::ops::Range;

/// Why a request is refused before it is sent. All of these are a 400.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) enum Refusal {
    /// This model can't serve it, or the rules for it aren't known.
    Unsupported,
    /// Not a Chat model of the OpenAI catalog.
    UnknownModel,
    /// Malformed, as the server reports it.
    Request(Cow<'static, str>),
    /// Malformed, as an adapter reports it.
    Adapter(&'static str),
}

impl From<Refusal> for GatewayError {
    fn from(refusal: Refusal) -> Self {
        let text: Cow<'static, str> = match refusal {
            Refusal::Unsupported => "Unsupported chat parameters for this model".into(),
            Refusal::UnknownModel => "Model is not in the bundled OpenAI Chat catalog".into(),
            Refusal::Request(text) => text,
            Refusal::Adapter(text) => return Self::unsupported(text),
        };
        Self::local(ErrorKind::Request, 400, text)
    }
}

pub(crate) type Checked<T> = Result<T, Refusal>;

fn need(condition: bool) -> Checked<()> {
    if condition { Ok(()) } else { Err(Refusal::Unsupported) }
}

/// A translated request.
#[derive(Debug)]
pub(crate) struct Built {
    pub body: Body,
    pub call: Call,
    /// The client declared tools, so the reply may call them.
    pub tools: bool,
    /// The messages were never parsed.
    pub plain: bool,
}

// --- the client's request --------------------------------------------------------------------

/// A top-level member. `value` is `None` for messages and tools.
#[derive(Debug)]
struct Member<'t> {
    name: &'t str,
    span: Range<usize>,
    value: Option<Value>,
}

struct Payload<'t>(Vec<Member<'t>>);

/// Which null members count as absent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Nulls {
    /// None. They are refused or sent.
    Keep,
    /// Options that SDKs send as null when they are unset.
    DropKnown,
    DropAll,
}

const NULLABLE: [&str; 31] = [
    "audio",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "max_completion_tokens",
    "max_tokens",
    "metadata",
    "modalities",
    "n",
    "parallel_tool_calls",
    "prediction",
    "presence_penalty",
    "prompt_cache_key",
    "prompt_cache_retention",
    "reasoning_effort",
    "response_format",
    "safety_identifier",
    "seed",
    "service_tier",
    "stop",
    "store",
    "stream",
    "stream_options",
    "temperature",
    "tool_choice",
    "tools",
    "top_logprobs",
    "top_p",
    "user",
    "verbosity",
    "web_search_options",
];

impl<'t> Payload<'t> {
    fn read(text: &'t JsonText, nulls: Nulls) -> Checked<Self> {
        let raw = text.bytes();
        let mut members = Vec::with_capacity(16);
        for (name, span) in text.members() {
            let null = raw.get(span.start) == Some(&b'n');
            if matches!(name, "source" | "trace_id") {
                // For correlation only. No provider sees them.
                if !null && raw.get(span.start) != Some(&b'"') {
                    let text = format!("Expected a string for {name}");
                    return Err(Refusal::Request(text.into()));
                }
                continue;
            }
            let dropped = match nulls {
                Nulls::Keep => false,
                Nulls::DropKnown => NULLABLE.contains(&name),
                Nulls::DropAll => true,
            };
            if null && dropped {
                continue;
            }
            let large = matches!(name, "messages" | "tools") && !null;
            let value = if large { None } else { text.value_at(span.clone()) };
            members.push(Member { name, span, value });
        }
        Ok(Self(members))
    }

    fn member(&self, name: &str) -> Option<&Member<'t>> {
        self.0.iter().find(|m| m.name == name)
    }

    fn has(&self, name: &str) -> bool {
        self.member(name).is_some()
    }

    /// An option that is there and not null.
    fn get(&self, name: &str) -> Option<&Value> {
        self.member(name)?.value.as_ref().filter(|v| !v.is_null())
    }

    fn only(&self, allowed: &[&[&str]]) -> bool {
        self.0.iter().all(|m| allowed.iter().any(|names| names.contains(&m.name)))
    }
}

// --- messages and tools ----------------------------------------------------------------------

enum Messages {
    Plain { span: Range<usize>, facts: Facts, edits: Vec<(Range<usize>, Bytes)>, bound: i64 },
    Tree { span: Range<usize>, list: Vec<Value>, changed: Vec<bool> },
}

enum Tools {
    Absent,
    Plain { span: Range<usize>, count: usize },
    Tree { span: Range<usize>, value: Value, changed: bool },
}

const SYSTEM: &[u8] = b"\"system\"";
const USER: &[u8] = b"\"user\"";

impl Messages {
    fn parse(text: &JsonText, span: Range<usize>) -> Checked<Self> {
        let expected = Refusal::Adapter("Expected messages");
        let Some(Value::Array(list)) = text.value_at(span.clone()) else { return Err(expected) };
        if list.is_empty() {
            return Err(expected);
        }
        let changed = vec![false; list.len()];
        Ok(Self::Tree { span, list, changed })
    }

    /// Parse the messages if they are only known to be plain. No edit is lost, because every
    /// caller does this before it makes one.
    fn tree(&mut self, text: &JsonText) -> Checked<(&mut [Value], &mut [bool])> {
        if let Self::Plain { span, .. } = self {
            *self = Self::parse(text, span.clone())?;
        }
        match self {
            Self::Tree { list, changed, .. } => Ok((list, changed)),
            Self::Plain { .. } => Err(Refusal::Unsupported),
        }
    }

    fn each(&mut self, mut edit: impl FnMut(&mut Value) -> Checked<bool>) -> Checked<()> {
        if let Self::Tree { list, changed, .. } = self {
            for (message, changed) in list.iter_mut().zip(changed) {
                *changed |= edit(message)?;
            }
        }
        Ok(())
    }

    fn strip_cache(&mut self) -> Checked<()> {
        self.each(|message| Ok(strip_key(message, CACHE)))
    }

    /// What every translated request needs: Python's `_message`.
    fn normalize(&mut self) -> Checked<()> {
        if let Self::Plain { facts, edits, bound, .. } = self {
            for role in &facts.developer {
                edits.push((role.clone(), Bytes::from_static(SYSTEM)));
                *bound += SYSTEM.len() as i64 - role.len() as i64;
            }
            edits.extend(facts.nulls.iter().map(|cut| (cut.clone(), Bytes::new())));
        }
        self.each(tree::message)
    }

    /// Text and function conversations only.
    fn validate(&self) -> Checked<()> {
        match self {
            Self::Plain { facts, .. } => need(!facts.parts && !facts.silent),
            Self::Tree { list, .. } => need(list.iter().all(|m| {
                let role = m.get("role").and_then(Value::as_str);
                let Some(role @ ("user" | "system" | "developer" | "assistant" | "tool")) = role
                else {
                    return false;
                };
                match m.get("content") {
                    Some(Value::String(_)) => true,
                    None | Some(Value::Null) => role == "assistant" && truthy(m.get("tool_calls")),
                    _ => false,
                }
            })),
        }
    }
}

impl Tools {
    fn read(text: &JsonText, raw: &str, member: Option<&Member<'_>>, parse: bool) -> Self {
        let Some(member) = member else { return Self::Absent };
        let span = member.span.clone();
        match plain::tools(raw, span.start).filter(|_| !parse) {
            Some(count) => Self::Plain { span, count },
            None => {
                let value = text.value_at(span.clone()).unwrap_or(Value::Null);
                Self::Tree { span, value, changed: false }
            }
        }
    }

    fn any(&self) -> bool {
        match self {
            Self::Absent => false,
            Self::Plain { count, .. } => *count > 0,
            Self::Tree { value, .. } => truthy(Some(value)),
        }
    }

    fn validate(&self) -> Checked<()> {
        let Self::Tree { value, .. } = self else { return Ok(()) };
        let function = |tool: &Value| {
            is(tool.get("type"), "function")
                && tool.get("function").is_some_and(|f| f.as_object().is_some())
        };
        need(value.as_array().is_some_and(|tools| tools.iter().all(function)))
    }

    fn clean(&mut self, openai_host: bool) -> Checked<()> {
        if let Self::Tree { value, changed, .. } = self {
            *changed |= tree::clean_tools(value, openai_host)?;
        }
        Ok(())
    }

    fn strip_cache(&mut self) {
        if let Self::Tree { value, changed, .. } = self {
            *changed |= strip_key(value, CACHE);
        }
    }

    /// Whether `choice` is one that is known to be kept: a mode, or one of these functions.
    fn offers(&self, text: &JsonText, choice: &Value) -> bool {
        let parsed;
        let tools = match self {
            Self::Absent => return false,
            Self::Tree { value, .. } => value,
            Self::Plain { span, .. } => {
                parsed = text.value_at(span.clone()).unwrap_or(Value::Null);
                &parsed
            }
        };
        let name = |tool: &Value| {
            let name = tool.get("function")?.get("name")?.as_str()?;
            (is(tool.get("type"), "function") && !name.is_empty()).then(|| name.to_owned())
        };
        let names: Option<Vec<String>> =
            tools.as_array().and_then(|tools| tools.iter().map(name).collect());
        let Some(names) = names else { return false };
        if let Some(mode) = choice.as_str() {
            return matches!(mode, "auto" | "none" | "required");
        }
        let function = choice.get("function");
        choice.as_object().is_some_and(|c| c.len() == 2)
            && is(choice.get("type"), "function")
            && function.and_then(Value::as_object).is_some_and(|f| f.len() == 1)
            && names.iter().any(|name| is(function.and_then(|f| f.get("name")), name))
    }
}

// --- the provider's request ------------------------------------------------------------------

#[derive(Clone)]
enum Field<'p> {
    Messages,
    Tools,
    /// As the client wrote it.
    Kept(&'p Member<'p>),
    New(Value),
}

/// The members of the provider's body. Behaves like a Python dict.
struct Fields<'p>(Vec<(&'p str, Field<'p>)>);

impl<'p> Fields<'p> {
    fn from<'t: 'p>(payload: &'p Payload<'t>, keep: impl Fn(&str) -> bool) -> Self {
        let mut all = Vec::with_capacity(payload.0.len() + 4);
        for member in payload.0.iter().filter(|m| keep(m.name)) {
            let field = match (member.name, &member.value) {
                ("messages", None) => Field::Messages,
                ("tools", None) => Field::Tools,
                _ => Field::Kept(member),
            };
            all.push((member.name, field));
        }
        Self(all)
    }

    fn has(&self, name: &str) -> bool {
        self.0.iter().any(|(n, _)| *n == name)
    }

    /// The value of an option.
    fn get(&self, name: &str) -> Option<&Value> {
        match self.0.iter().find(|(n, _)| *n == name).map(|(_, field)| field)? {
            Field::Kept(member) => member.value.as_ref(),
            Field::New(value) => Some(value),
            Field::Messages | Field::Tools => None,
        }
    }

    fn remove(&mut self, name: &str) -> Option<Field<'p>> {
        let at = self.0.iter().position(|(n, _)| *n == name)?;
        Some(self.0.remove(at).1)
    }

    fn drop_all(&mut self, names: &[&str]) {
        self.0.retain(|(n, _)| !names.contains(n));
    }

    fn set(&mut self, name: &'p str, field: Field<'p>) {
        match self.0.iter_mut().find(|(n, _)| *n == name) {
            Some((_, old)) => *old = field,
            None => self.0.push((name, field)),
        }
    }

    /// Move an option to another name, at the end.
    fn rename(&mut self, from: &str, to: &'p str) {
        if let Some(field) = self.remove(from) {
            self.set(to, field);
        }
    }

    /// The same, unless the other name is taken.
    fn rename_if_free(&mut self, from: &str, to: &'p str) {
        if let Some(field) = self.remove(from)
            && !self.has(to)
        {
            self.0.push((to, field));
        }
    }
}

const PASSED: [&str; 21] = [
    "messages",
    "temperature",
    "top_p",
    "n",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "top_logprobs",
    "seed",
    "response_format",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "service_tier",
    "store",
    "prompt_cache_key",
    "safety_identifier",
];
/// Kept or dropped by the rules of the model.
const DECIDED: [&str; 3] = ["user", "reasoning_effort", "verbosity"];
/// Read by the gateway, never sent as they are.
const CONTROLS: [&str; 8] = [
    "model",
    "stream",
    "stream_options",
    "api_key",
    "metadata",
    "disable_fallbacks",
    "num_retries",
    "max_retries",
];
const OPENROUTER_EXTRA: [&str; 3] = ["transforms", "models", "route"];
/// OpenRouter models that take cache marks.
const OPENROUTER_CACHE: [&str; 5] = ["claude", "gemini", "minimax", "glm", "z-ai"];
const DIRECT: [&str; 23] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "temperature",
    "top_p",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "presence_penalty",
    "frequency_penalty",
    "seed",
    "response_format",
    "user",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "store",
    "safety_identifier",
    "prompt_cache_key",
    "service_tier",
    "reasoning_effort",
    "verbosity",
];
const SEARCH: [&str; 13] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "web_search_options",
    "service_tier",
    "safety_identifier",
    "response_format",
    "user",
    "store",
    "verbosity",
];

/// Python's `value == number`, where `True` equals 1.
fn equals(value: &Value, number: u8) -> bool {
    match value {
        Value::Bool(b) => u8::from(*b) == number,
        // An integer beyond 2^53 can't round to a number this small.
        Value::Number(n) => n.as_f64() == f64::from(number),
        _ => false,
    }
}

fn is_int(value: &Value) -> bool {
    value.as_number().is_some_and(|n| n.is_int())
}

/// The value of a positive integer. Beyond 64 bits it is the largest one.
fn positive(value: Option<&Value>) -> Option<u64> {
    let number = value?.as_number().filter(|n| n.is_int() && !n.as_str().starts_with('-'))?;
    Some(number.as_u64().unwrap_or(u64::MAX)).filter(|n| *n > 0)
}

/// `stream_options` with usage switched on.
fn with_usage(options: Option<&Value>) -> Field<'static> {
    let mut options = options.cloned().unwrap_or(Value::Null);
    if options.as_object().is_none() {
        options = Value::Object(Vec::new());
    }
    options.set("include_usage", true.into());
    Field::New(options)
}

struct Builder<'p, 't> {
    provider: &'static Provider,
    model: &'p str,
    text: &'t JsonText,
    /// The same as a string. Checking a long text again would cost more than reading it.
    raw: &'t str,
    payload: &'p Payload<'t>,
    stream: bool,
    messages: Messages,
    tools: Tools,
}

impl<'p> Builder<'p, '_> {
    fn build(&mut self) -> Checked<Fields<'p>> {
        match self.provider.rules {
            Rules::Direct => self.direct(),
            Rules::Customer => self.customer(),
            Rules::OpenAi if catalog::OPENAI_SEARCH.contains(&self.model) => self.search(),
            Rules::OpenAi if catalog::OPENAI_REASONING.contains(&self.model) => self.reasoning(),
            _ => self.shared(),
        }
    }

    /// Python's `_Request.build`.
    fn shared(&mut self) -> Checked<Fields<'p>> {
        let (payload, model, rules) = (self.payload, self.model, self.provider.rules);
        let extra: &[&str] = if rules == Rules::OpenRouter { &OPENROUTER_EXTRA } else { &[] };
        need(payload.only(&[&PASSED, &DECIDED, &CONTROLS, extra]))?;
        let options = payload.get("stream_options");
        need(options.is_none_or(|o| o.as_object().is_some()))?;
        let openai = rules == Rules::OpenAi;
        let openai_wire = openai || rules == Rules::OpenAiHost;
        let fresh = openai && catalog::is_new_model(model);
        let gpt5 = openai_wire && (fresh || catalog::is_gpt5(model));
        if openai {
            if !fresh && !catalog::is_openai_chat(model) {
                return Err(Refusal::UnknownModel);
            }
            let unknown_rules = catalog::is_o_series(model)
                || (gpt5 && model.contains("search"))
                || matches!(model, "gpt-4" | "gpt-3.5-turbo-16k");
            need(!unknown_rules)?;
        } else if openai_wire {
            need(!gpt5 && !catalog::looks_like_openai(model))?;
        }

        let mut out =
            Fields::from(payload, |name| !CONTROLS.contains(&name) && !DECIDED.contains(&name));
        let kept = |name: &str| payload.member(name).map(Field::Kept);
        let effort = match payload.get("reasoning_effort") {
            None => None,
            Some(effort) => Some(effort.as_str().ok_or(Refusal::Unsupported)?),
        };
        if gpt5 {
            self.gpt5(&mut out, effort, fresh)?;
        } else if let Some(effort) = effort {
            if rules == Rules::OpenRouter && effort == "max" {
                out.set("reasoning_effort", Field::New("xhigh".into()));
            } else if !openai && let Some(field) = kept("reasoning_effort") {
                out.set("reasoning_effort", field);
            }
        }
        if openai
            && payload.get("user").is_some()
            && let Some(field) = kept("user")
        {
            out.set("user", field);
        }

        if self.provider.name == "sarvam" {
            // It takes developer messages.
            self.keep_developer()?;
        } else {
            self.messages.normalize()?;
        }
        if openai_wire {
            self.tools.clean(openai)?;
        }
        if openai {
            self.tools.strip_cache();
            self.messages.strip_cache()?;
        }
        if rules == Rules::OpenRouter {
            let lower = model.to_lowercase();
            if OPENROUTER_CACHE.iter().any(|name| lower.contains(name)) {
                self.messages.each(tree::move_cache_control)?;
            } else {
                self.messages.strip_cache()?;
                self.tools.strip_cache();
            }
        }
        if !self.tools.any() {
            out.remove("tool_choice");
        }

        out.remove("messages");
        let model = Field::New(model.into());
        out.0.splice(0..0, [("model", model), ("messages", Field::Messages)]);
        if self.stream {
            out.set("stream", Field::New(true.into()));
            out.set("stream_options", with_usage(options));
        } else if self.provider.stream_false {
            out.set("stream", Field::New(false.into()));
            if options.is_some()
                && let Some(field) = kept("stream_options")
            {
                out.set("stream_options", field);
            }
        }
        if rules == Rules::OpenRouter {
            let include = vec![("include".to_owned(), true.into())];
            out.set("usage", Field::New(Value::Object(include)));
        }
        Ok(out)
    }

    /// Normalize the messages, but leave developer messages alone.
    fn keep_developer(&mut self) -> Checked<()> {
        if let Messages::Plain { facts, .. } = &mut self.messages {
            facts.developer.clear();
            return self.messages.normalize();
        }
        self.messages
            .each(|m| if is(m.get("role"), "developer") { Ok(false) } else { tree::message(m) })
    }

    /// `fresh` if the model is newer than the catalog. It gets the rules that hold for every
    /// GPT-5 and 6, and OpenAI checks the rest.
    fn gpt5(&self, out: &mut Fields<'p>, effort: Option<&str>, fresh: bool) -> Checked<()> {
        let (payload, model) = (self.payload, self.model);
        let sampling = ["top_p", "logprobs", "top_logprobs"];
        // The first gpt-5 always reasons. Later ones differ, and what isn't known is refused.
        let first = model == "gpt-5";
        if effort == Some("none") {
            need(self.strict_schema())?;
        } else if first {
            out.drop_all(&sampling);
            if !out.get("temperature").is_some_and(|t| equals(t, 1)) {
                out.remove("temperature");
            }
        } else {
            need(
                sampling.iter().all(|name| payload.get(name).is_none())
                    && payload.get("temperature").is_none_or(|t| equals(t, 1)),
            )?;
        }
        need(match effort {
            None | Some("none" | "medium" | "high") => true,
            Some("minimal" | "low" | "xhigh" | "max") if fresh => true,
            Some("max" | "low") => first,
            Some(_) => false,
        })?;
        if !first
            && self.tools.any()
            && let Some(choice) = payload.get("tool_choice")
        {
            let known = fresh || catalog::GPT5_TOOL_SNAPSHOTS.contains(&model);
            need(known && self.tools.offers(self.text, choice))?;
        }
        out.drop_all(&["presence_penalty", "frequency_penalty", "stop", "logit_bias"]);
        out.rename_if_free("max_tokens", "max_completion_tokens");
        for name in ["reasoning_effort", "verbosity"] {
            if payload.get(name).is_some()
                && let Some(member) = payload.member(name)
            {
                out.set(name, Field::Kept(member));
            }
        }
        Ok(())
    }

    /// The one kind of request without reasoning whose handling is known.
    fn strict_schema(&self) -> bool {
        let payload = self.payload;
        let allowed = [
            "messages",
            "response_format",
            "reasoning_effort",
            "temperature",
            "user",
            "max_tokens",
            "max_completion_tokens",
        ];
        if !catalog::SCHEMA_NO_REASONING.contains(&self.model)
            || !payload.only(&[&allowed, &CONTROLS])
            || (payload.get("max_tokens").is_some()
                && payload.get("max_completion_tokens").is_some())
            || payload.get("temperature").is_some_and(|t| t.as_number().is_none() || !equals(t, 0))
        {
            return false;
        }
        let format = payload.get("response_format");
        let spec = format.and_then(|f| f.get("json_schema"));
        let name = spec.and_then(|s| s.get("name")).and_then(Value::as_str).unwrap_or_default();
        let schema = spec.and_then(|s| s.get("schema"));
        format.and_then(Value::as_object).is_some_and(|f| f.len() == 2)
            && is(format.and_then(|f| f.get("type")), "json_schema")
            && spec.and_then(Value::as_object).is_some_and(|spec| {
                let known = ["name", "description", "schema", "strict"];
                spec.iter().all(|(key, _)| known.contains(&&**key))
            })
            && (1..=64).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
            && spec.and_then(|s| s.get("description")).is_none_or(|d| d.as_str().is_some())
            && spec.and_then(|s| s.get("strict")) == Some(&Value::Bool(true))
            && is(schema.and_then(|s| s.get("type")), "object")
    }

    /// The options and shapes that text providers take. Python's `_validate`.
    fn validate(&self, allowed: &[&[&str]]) -> Checked<()> {
        need(self.payload.only(allowed))?;
        if let Some(options) = self.payload.member("stream_options") {
            let options = options.value.as_ref().and_then(Value::as_object);
            let known = |(name, value): &(String, Value)| {
                matches!(&**name, "include_usage" | "include_obfuscation")
                    && value.as_bool().is_some()
            };
            need(options.is_some_and(|o| o.iter().all(known)))?;
        }
        if let Some(effort) = self.payload.get("reasoning_effort") {
            need(matches!(effort.as_str(), Some("low" | "medium" | "high" | "max")))?;
        }
        self.messages.validate()?;
        self.tools.validate()
    }

    /// Python's `direct_chat.build_request`.
    fn direct(&mut self) -> Checked<Fields<'p>> {
        let (payload, model) = (self.payload, self.model);
        let name = self.provider.name;
        need(self.provider.models.contains(&model))?;
        self.validate(&[&DIRECT])?;
        if name == "groq"
            && let Some(format) = payload.get("response_format")
        {
            let tools = payload.has("tools") || payload.get("tool_choice").is_some();
            need(!self.stream && !tools && groq_format(model, format))?;
        }
        // It can't force a tool call.
        need(name != "moonshot" || !is(payload.get("tool_choice"), "required"))?;

        let mut out = self.shared()?;
        let strips = ["xai", "groq", "deepseek", "mistral", "moonshot", "nvidia", "together_ai"];
        if strips.contains(&name) {
            self.messages.strip_cache()?;
            self.tools.strip_cache();
        }
        self.direct_messages()?;
        if name == "moonshot" && model == catalog::KIMI_K3 {
            out.remove("temperature");
        }

        let keeps_effort = name == "xai"
            || (name == "moonshot" && model == catalog::KIMI_K3)
            || (name == "groq" && model == catalog::GROQ_OSS);
        if !keeps_effort && out.remove("reasoning_effort").is_some() {
            if name == "deepseek" {
                let enabled = vec![("type".to_owned(), "enabled".into())];
                out.set("thinking", Field::New(Value::Object(enabled)));
            } else if name == "mistral" && model == catalog::MISTRAL_SMALL {
                out.set("reasoning_effort", Field::New("high".into()));
            }
        }
        if ["xai", "groq", "mistral", "moonshot", "nvidia", "sarvam"].contains(&name) {
            out.rename("max_completion_tokens", "max_tokens");
        }
        if ["xai", "mistral", "nvidia", "zai"].contains(&name) {
            out.drop_all(&["store", "prompt_cache_key", "safety_identifier", "service_tier"]);
        }
        if ["mistral", "nvidia"].contains(&name) {
            out.remove("stream_options");
        }
        match name {
            "xai" => {
                if payload.get("user").is_some()
                    && let Some(user) = payload.member("user")
                {
                    out.set("user", Field::Kept(user));
                }
                if !self.tools.any() {
                    out.remove("tools");
                }
                out.drop_all(&["stop", "frequency_penalty"]);
            }
            "mistral" => {
                match out.get("tool_choice") {
                    Some(Value::Object(_)) => {
                        out.remove("tool_choice");
                    }
                    choice if is(choice, "required") => {
                        out.set("tool_choice", Field::New("any".into()));
                    }
                    _ => {}
                }
                out.drop_all(&["presence_penalty", "frequency_penalty"]);
                out.rename("seed", "random_seed");
            }
            "zai" => {
                // Without this the request would lose its only output limit.
                out.rename_if_free("max_completion_tokens", "max_tokens");
                out.drop_all(&[
                    "response_format",
                    "parallel_tool_calls",
                    "presence_penalty",
                    "frequency_penalty",
                    "seed",
                ]);
            }
            "sarvam" => {
                if payload.get("tool_choice").is_some()
                    && let Some(choice) = payload.member("tool_choice")
                {
                    out.set("tool_choice", Field::Kept(choice));
                }
            }
            _ => {}
        }
        Ok(out)
    }

    /// Message rules of single providers.
    fn direct_messages(&mut self) -> Checked<()> {
        let kimi = self.provider.name == "moonshot" && self.model == catalog::KIMI_K3;
        match self.provider.name {
            // Reasoning goes back to Together, but not the gateway's own notes.
            "together_ai" => self.messages.each(|m| {
                let assistant = is(m.get("role"), "assistant");
                let blocks = assistant && m.remove("thinking_blocks").is_some();
                let fields = assistant && m.remove("provider_specific_fields").is_some();
                Ok(blocks || fields)
            }),
            "moonshot" if kimi => self.messages.each(|m| {
                let bare = is(m.get("role"), "assistant")
                    && truthy(m.get("tool_calls"))
                    && !truthy(m.get("reasoning_content"));
                Ok(bare && m.set("reasoning_content", " ".into()))
            }),
            "mistral" => match &mut self.messages {
                Messages::Tree { list, changed, .. } => tree::mistral_messages(list, changed),
                Messages::Plain { .. } => Ok(()),
            },
            _ => Ok(()),
        }
    }

    /// Python's `openai_reasoning_request`.
    fn reasoning(&mut self) -> Checked<Fields<'p>> {
        self.validate(&[&DIRECT])?;
        let mut out = Fields::from(self.payload, |_| true);
        // These models ignore some options. Only a default is safe to leave out.
        if is(out.get("verbosity"), "medium") {
            out.remove("verbosity");
        }
        if self.tools.any() {
            if out.get("parallel_tool_calls") == Some(&Value::Bool(true)) {
                out.remove("parallel_tool_calls");
            }
        } else if let Some(choice) = out.get("tool_choice") {
            need(matches!(choice.as_str(), Some("auto" | "none")))?;
            out.remove("tool_choice");
        }
        let unsupported = [
            "top_p",
            "presence_penalty",
            "frequency_penalty",
            "parallel_tool_calls",
            "verbosity",
            "stop",
        ];
        need(!unsupported.iter().any(|name| out.has(name)))?;
        need(!is(out.get("reasoning_effort"), "max"))?;
        need(out.get("temperature").is_none_or(|t| t.as_bool().is_none() && equals(t, 1)))?;
        self.tools.clean(true)?;
        self.tools.strip_cache();

        // These three don't know the system role. They do know the developer role.
        if let Messages::Plain { facts, edits, bound, .. } = &mut self.messages {
            facts.developer.clear();
            for role in &facts.system {
                edits.push((role.clone(), Bytes::from_static(USER)));
                *bound += USER.len() as i64 - role.len() as i64;
            }
            self.messages.normalize()?;
        } else {
            self.messages.each(|m| match m.get("role").and_then(Value::as_str) {
                Some("system") => {
                    let content = m.remove("content").unwrap_or(Value::Null);
                    *m = Value::Object(vec![
                        ("role".into(), "user".into()),
                        ("content".into(), content),
                    ]);
                    Ok(true)
                }
                Some("developer") => Ok(false),
                _ => tree::message(m),
            })?;
            self.messages.strip_cache()?;
        }
        self.finish_openai(out)
    }

    /// Python's `openai_search_request`.
    fn search(&mut self) -> Checked<Fields<'p>> {
        self.validate(&[&SEARCH])?;
        if let Messages::Tree { list, .. } = &self.messages {
            let plain = |m: &Value| {
                let members = m.as_object().unwrap_or_default();
                members.iter().all(|(key, _)| matches!(&**key, "role" | "content" | CACHE))
                    && !is(m.get("role"), "tool")
            };
            need(list.iter().all(plain))?;
        }
        if let Some(options) = self.payload.get("web_search_options") {
            let options = options.as_object().ok_or(Refusal::Unsupported)?;
            need(options.iter().all(|(name, value)| {
                name == "search_context_size"
                    && matches!(value.as_str(), Some("low" | "medium" | "high"))
            }))?;
        }
        self.messages.normalize()?;
        self.messages.strip_cache()?;
        self.finish_openai(Fields::from(self.payload, |_| true))
    }

    fn finish_openai(&self, mut out: Fields<'p>) -> Checked<Fields<'p>> {
        if out.has("max_tokens") {
            need(!out.has("max_completion_tokens"))?;
            out.rename("max_tokens", "max_completion_tokens");
        }
        if let Some(limit) = out.get("max_completion_tokens") {
            need(is_int(limit) && positive(Some(limit)).is_some())?;
        }
        out.set("model", Field::New(self.model.into()));
        if self.stream {
            out.set("stream", Field::New(true.into()));
            let options = with_usage(out.get("stream_options"));
            out.set("stream_options", options);
        } else {
            need(!out.has("stream_options"))?;
            out.remove("stream");
        }
        Ok(out)
    }

    /// Python's `customer_gateway.chat_body`. Nothing is cleaned for the operator's own server.
    fn customer(&mut self) -> Checked<Fields<'p>> {
        self.validate(&[&DIRECT])?;
        let mut out = Fields::from(self.payload, |_| true);
        out.set("model", Field::New(self.model.into()));
        if self.stream {
            let options = with_usage(out.get("stream_options"));
            out.set("stream_options", options);
        }
        Ok(out)
    }

    /// Whether the provider's rules leave plain messages alone, but for cuts and roles.
    fn leaves_plain(&self, facts: &Facts) -> bool {
        match self.provider.name {
            "mistral" => !facts.reasoning && !facts.long_ids,
            "together_ai" => !facts.thinking,
            "moonshot" => self.model != catalog::KIMI_K3 || !facts.bare_calls,
            "openai" if catalog::OPENAI_REASONING.contains(&self.model) => !facts.odd_system,
            "openai" if catalog::OPENAI_SEARCH.contains(&self.model) => {
                !facts.extra && !facts.results
            }
            _ => true,
        }
    }

    // --- sizes -------------------------------------------------------------------------------

    /// Size the request from the client's bytes. `None` if that could give another number than
    /// sizing the provider's.
    fn scanned(&self, out: &Fields<'_>) -> Option<(Sizes, u64)> {
        let Messages::Plain { facts, bound, .. } = &self.messages else { return None };
        if matches!(self.tools, Tools::Tree { .. }) || facts.thinking {
            return None;
        }
        let limits = ["max_tokens", "max_completion_tokens"];
        let limit = |fields: &mut dyn Iterator<Item = &Member<'_>>| {
            let mut found = fields.filter(|m| limits.contains(&m.name)).map(|m| m.span.clone());
            (found.next(), found.next().is_some())
        };
        let mut kept = out.0.iter().filter_map(|(_, field)| match field {
            Field::Kept(member) => Some(*member),
            _ => None,
        });
        let (ours, theirs) = (limit(&mut kept), limit(&mut self.payload.0.iter()));
        if ours != theirs || theirs.1 {
            return None;
        }
        for name in ["tools", "tool_choice", "response_format", "n"] {
            let sent = out.0.iter().find(|(n, _)| *n == name).map(|(_, field)| field);
            let same = match self.payload.member(name).filter(|m| m.value != Some(Value::Null)) {
                None => sent.is_none_or(|f| matches!(f, Field::Kept(_))),
                Some(_) => matches!(sent, Some(Field::Kept(_) | Field::Tools)),
            };
            if !same {
                return None;
            }
        }
        let mut sizes = scan_request(self.text.bytes(), Api::Chat).ok()?.sizes;
        if sizes.bound.cache_writes {
            // A mark in a field that isn't sent wouldn't count.
            return None;
        }
        sizes.bound.text = sizes.bound.text.checked_add_signed(*bound)?;
        let full = sizes.prompt.saturating_add(self.hidden(facts));
        Some((sizes, full))
    }

    /// Size the provider's request from the finished body. `None` if it isn't plain text.
    fn scanned_result(&self, body: &Splice) -> Option<(Sizes, u64)> {
        let Messages::Plain { facts, .. } = &self.messages else { return None };
        if facts.thinking {
            return None;
        }
        let sizes = scan_request(&body.to_bytes(), Api::Chat).ok()?.sizes;
        let full = sizes.prompt.saturating_add(self.hidden(facts));
        Some((sizes, full))
    }

    /// Size the provider's request from its values.
    fn sized(&self, out: &Fields<'_>) -> Checked<(Sizes, u64)> {
        let Messages::Tree { list, .. } = &self.messages else { return Err(Refusal::Unsupported) };
        let tools = match &self.tools {
            Tools::Plain { span, .. } => self.text.value_at(span.clone()),
            _ => None,
        };
        let null = Value::Null;
        let mut extra = Extra::default();
        for (name, field) in &out.0 {
            let value = match (field, &self.tools) {
                (Field::Messages, _) => continue,
                (Field::Tools, Tools::Tree { value, .. }) => Some(value),
                (Field::Tools, _) => tools.as_ref(),
                (Field::Kept(member), _) => member.value.as_ref(),
                (Field::New(value), _) => Some(value),
            };
            extra.set(name, value.unwrap_or(&null));
        }
        let sizes = token_sizes(list, &extra, &[], false)
            .map_err(|_| Refusal::Adapter("Cannot estimate this request"))?;
        let full = sizes.prompt.saturating_add(hidden_tokens(list));
        Ok((sizes, full))
    }

    /// Tokens of the texts that the prompt estimate leaves out.
    fn hidden(&self, facts: &Facts) -> u64 {
        let raw = self.raw;
        let tokens = |span: &Range<usize>| {
            let part = raw.get(span.start + 1..span.end.saturating_sub(1)).unwrap_or_default();
            if part.contains('\\') {
                let text = self.text.value_at(span.clone());
                return text.as_ref().and_then(Value::as_str).map_or(0, estimate_tokens);
            }
            estimate_tokens(part)
        };
        facts.hidden.iter().map(tokens).sum()
    }

    // --- the result --------------------------------------------------------------------------

    fn compose(&self, out: &Fields<'_>) -> Checked<Splice> {
        let raw = self.text.bytes();
        let failed = |_| Refusal::Adapter("Invalid chat JSON");
        let write = |value: &Value| py_dumps(value, PyStyle::CompactUnicode).map_err(failed);
        let (Messages::Plain { span, .. } | Messages::Tree { span, .. }) = &self.messages;
        // Everything before and after the messages is short and written new.
        let mut around = [Vec::with_capacity(128), Vec::with_capacity(256)];
        let mut side = 0;
        let mut first = true;
        around[0].push(b'{');
        for (name, field) in &out.0 {
            let part = &mut around[side];
            if !std::mem::take(&mut first) {
                part.push(b',');
            }
            part.push(b'"');
            part.extend_from_slice(name.as_bytes());
            part.extend_from_slice(b"\":");
            let mut keep = |span: &Range<usize>| {
                part.extend_from_slice(raw.get(span.clone()).unwrap_or_default());
            };
            match field {
                Field::Messages => side = 1,
                Field::Kept(member) => keep(&member.span),
                Field::New(value) => part.extend_from_slice(write(value)?.as_bytes()),
                Field::Tools => match &self.tools {
                    Tools::Tree { value, changed: true, .. } => {
                        part.extend_from_slice(write(value)?.as_bytes());
                    }
                    Tools::Tree { span, .. } | Tools::Plain { span, .. } => keep(span),
                    Tools::Absent => {}
                },
            }
        }
        around[1].push(b'}');
        let [before, after] = around;
        let mut splice = Splice::new(raw.clone());
        splice.replace(0..span.start, before.into());
        match &self.messages {
            Messages::Plain { edits, .. } => {
                for (span, with) in edits {
                    splice.replace(span.clone(), with.clone());
                }
            }
            Messages::Tree { list, changed, .. } if changed.contains(&true) => {
                let spans = plain::elements(self.raw, span.start);
                need(spans.len() == list.len())?;
                for ((message, changed), span) in list.iter().zip(changed).zip(spans) {
                    if *changed {
                        splice.replace(span, write(message)?.into());
                    }
                }
            }
            Messages::Tree { .. } => {}
        }
        splice.replace(span.end..raw.len(), after.into());
        need(splice.is_valid())?;
        Ok(splice)
    }
}

/// Text of assistant messages that the prompt estimate leaves out: refusals and reasoning.
fn hidden_tokens(messages: &[Value]) -> u64 {
    let text = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map_or(0, |text| if text.is_empty() { 0 } else { estimate_tokens(text) })
    };
    let assistants = messages.iter().filter(|m| is(m.get("role"), "assistant"));
    assistants
        .map(|m| {
            let reasoning = m.get("reasoning_content");
            let mut tokens = text(m.get("refusal")) + text(reasoning);
            if !truthy(reasoning) {
                let blocks = m.get("thinking_blocks").and_then(Value::as_array);
                let thoughts = blocks.unwrap_or_default().iter().map(|b| text(b.get("thinking")));
                tokens += thoughts.sum::<u64>();
            }
            tokens
        })
        .sum()
}

fn groq_format(model: &str, format: &Value) -> bool {
    let size = |value: &Value| value.as_object().map_or(0, <[_]>::len);
    if size(format) == 1 && is(format.get("type"), "json_object") {
        return true;
    }
    let schema = format.get("json_schema");
    model == catalog::GROQ_OSS
        && size(format) == 2
        && is(format.get("type"), "json_schema")
        && schema.and_then(|s| s.get("name")).is_some_and(|n| n.as_str().is_some())
        && schema.and_then(|s| s.get("schema")).is_some_and(|s| s.as_object().is_some())
}

/// The explicit output limit for all choices together, if it is unambiguous.
fn requested_output(out: &Fields<'_>) -> Option<u64> {
    let limits = ["max_completion_tokens", "max_tokens"];
    if limits.iter().filter(|name| out.has(name)).count() != 1 {
        return None;
    }
    let limit = positive(limits.iter().find_map(|name| out.get(name)))?;
    let count = if out.has("n") { positive(out.get("n"))? } else { 1 };
    Some(limit.saturating_mul(count))
}

/// Translate a request for one model. With `parse`, always take the way through the tree.
pub(crate) fn build(
    provider: &'static Provider,
    model: &str,
    req: &ApiRequest,
    parse: bool,
) -> Checked<Built> {
    let text = &req.text;
    let customer = provider.rules == Rules::Customer;
    let nulls = match provider.rules {
        Rules::Customer => Nulls::Keep,
        Rules::Direct => Nulls::DropKnown,
        Rules::OpenAi if catalog::OPENAI_REASONING.contains(&model) => Nulls::DropKnown,
        _ => Nulls::DropAll,
    };
    let payload = Payload::read(text, nulls)?;
    let raw = simdutf8::basic::from_utf8(text.bytes()).unwrap_or_default();

    let Some(member) = payload.member("messages") else {
        return Err(Refusal::Adapter("Expected messages"));
    };
    let span = member.span.clone();
    let facts = if raw.as_bytes().get(span.start) == Some(&b'[') && !parse {
        plain::messages(raw, span.start).filter(|facts| facts.count > 0)
    } else {
        None
    };
    let messages = match facts {
        Some(facts) => Messages::Plain { span, facts, edits: Vec::new(), bound: 0 },
        None => Messages::parse(text, span)?,
    };
    let tools = payload.member("tools");
    let mut builder = Builder {
        provider,
        model,
        text,
        raw,
        payload: &payload,
        stream: false,
        messages,
        tools: Tools::read(text, raw, tools, parse),
    };
    if let Messages::Plain { facts, .. } = &builder.messages
        && !builder.leaves_plain(facts)
    {
        builder.messages.tree(text)?;
    }
    if let Messages::Tree { list, changed, .. } = &mut builder.messages {
        if list.iter().any(|message| message.as_object().is_none()) {
            return Err(Refusal::Adapter("Expected messages"));
        }
        if !customer {
            for (message, changed) in list.iter_mut().zip(changed) {
                *changed |= tree::replay_message(message, provider.name == "openai");
            }
        }
    }
    builder.stream = match payload.member("stream") {
        None => false,
        Some(member) => member
            .value
            .as_ref()
            .and_then(Value::as_bool)
            .ok_or(Refusal::Adapter("Invalid stream option"))?,
    };

    let out = builder.build()?;
    let body = builder.compose(&out)?;
    let plain = matches!(builder.messages, Messages::Plain { .. });
    let (sizes, full) = if plain {
        match builder.scanned(&out).or_else(|| builder.scanned_result(&body)) {
            Some(sizes) => sizes,
            // Only the sizes need the tree, but the easiest way to them is to start again.
            None => return build(provider, model, req, true),
        }
    } else {
        builder.sized(&out)?
    };
    let call = Call {
        op: Operation::Chat,
        alias: req.alias.clone(),
        family: Family(provider.name),
        upstream_model: model.into(),
        stream: builder.stream,
        prompt_tokens: sizes.prompt,
        completion_tokens: sizes.completion,
        bound: (&sizes.bound).into(),
        requested_output: requested_output(&out),
        full_input: Some(full),
        units: None,
    };
    let body = Body::Spliced(body);
    Ok(Built { body, call, tools: builder.tools.any(), plain })
}
