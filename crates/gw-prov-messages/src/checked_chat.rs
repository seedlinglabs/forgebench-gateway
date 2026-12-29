//! An alias's tool allowlist, applied to Chat replies in the client's format.
//!
//! Text streams at once. Calls are put together and checked as a buffered reply is, before any
//! of them is released. Only members known here are passed on, because a provider can call a
//! tool in a way that this gateway doesn't know yet.

use crate::checked::{Check, Checked, Refused, blocked};
use crate::json::{Kind, Node, compact, strict};
use bytes::Bytes;
use gw_policy_rules::types::Value as Rule;
use gw_types::{Family, GatewayError, StreamStage};
use gw_wire::sse::SseFrame;
use std::collections::BTreeSet;

const MAX_CALLS: usize = 128;
/// UTF-8 bytes of all names, IDs and arguments.
const MAX_HELD: usize = 4 * 1024 * 1024;
const ENVELOPE: [&str; 7] =
    ["id", "object", "created", "model", "service_tier", "system_fingerprint", "obfuscation"];
/// Azure only.
const ANNOTATIONS: [&str; 2] = ["content_filter_results", "content_filter_offsets"];
const FINISH: [&str; 4] = ["stop", "tool_calls", "length", "content_filter"];

/// `None` marks a broken rule.
type Valid = Option<()>;

fn require(valid: bool) -> Valid {
    valid.then_some(())
}

/// Refuse a member that says something and isn't checked here, such as a new kind of call.
fn only(value: &Node<'_>, known: &[&str]) -> Valid {
    let unknown = |name: &[u8]| !known.iter().any(|k| k.as_bytes() == name);
    require(!value.object()?.iter().any(|m| unknown(&m.name) && m.value.truthy()))
}

fn text(value: &str) -> Rule {
    Rule::String(value.into())
}

/// For the shared rules. They never look at a number, except to see that one is there.
fn rule(node: &Node<'_>) -> Rule {
    match &node.kind {
        Kind::Null => Rule::Null,
        Kind::Bool(value) => Rule::Bool(*value),
        Kind::Int | Kind::Float => Rule::Bool(true),
        Kind::Text { .. } => node.string().map_or(Rule::Bool(true), |s| Rule::String(s.into())),
        Kind::Array(items) => Rule::Array(items.iter().map(rule).collect()),
        Kind::Object(members) => {
            let member = |m: &crate::json::Member<'_>| {
                (String::from_utf8_lossy(&m.name).into_owned(), rule(&m.value))
            };
            Rule::Object(members.iter().map(member).collect())
        }
    }
}

/// The identifying members, as `"name":value,` each.
fn envelope(chunk: &Node<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    for name in ENVELOPE {
        let known = |v: &&Node<'_>| matches!(v.kind, Kind::Text { .. } | Kind::Int | Kind::Bool(_));
        if let Some(value) = chunk.get(name).filter(known) {
            member(name, value.raw, &mut out);
            out.push(b',');
        }
    }
    out
}

fn member(name: &str, value: &[u8], out: &mut Vec<u8>) {
    out.push(b'"');
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(b"\":");
    compact(value, out);
}

/// Some providers use `stop` for a forced function. Take only one complete call then.
fn check_finish(calls: usize, arguments: Option<&[u8]>, reason: &str, named: bool) -> Valid {
    if calls == 0 || reason == "tool_calls" {
        return Some(());
    }
    require(named && reason == "stop" && calls == 1)?;
    require(strict(arguments?)?.object().is_some())
}

/// Reject calls outside the callable names in a buffered Chat reply. Settle first. Also for a
/// stored reply that is about to be replayed.
///
/// For an operator's own server use [`check_customer_chat_reply`].
///
/// # Errors
/// 502 with the code `tool_response_blocked`.
pub fn check_chat_reply(body: &[u8], offered: &BTreeSet<String>) -> Result<(), GatewayError> {
    let body = strict(body).ok_or_else(blocked)?;
    shared_rules(&body, offered)?;
    no_other_calls(&body).ok_or_else(blocked)
}

fn shared_rules(body: &Node<'_>, offered: &BTreeSet<String>) -> Result<(), GatewayError> {
    gw_policy_rules::check_response_tools(&rule(body), offered).map_err(|_| blocked())
}

/// Members with structured content that is no call, for each place. The same as the `opaque` ones
/// of Python's `providers/reply_members.py`, from the API references of OpenAI and Azure of
/// December 2026. The last ones of each list are what the gateway's own Anthropic and Gemini
/// adapters write, from `vertex_ai_`, `provider_specific_fields` and `citations` on.
const INERT_REPLY: [&str; 9] = [
    "usage",
    "metadata",
    "moderation",
    "prompt_filter_results",
    "prompt_annotations",
    "vertex_ai_citation_metadata",
    "vertex_ai_grounding_metadata",
    "vertex_ai_safety_results",
    "vertex_ai_url_context_metadata",
];
const INERT_CHOICE: [&str; 4] =
    ["logprobs", "content_filter_results", "content_filter_offsets", "provider_specific_fields"];
const INERT_MESSAGE: [&str; 7] = [
    "annotations",
    "audio",
    "citations",
    "images",
    "provider_specific_fields",
    "reasoning_details",
    "thinking_blocks",
];

/// Members that are a text or null, for each place.
const TEXT_REPLY: [&str; 5] = ["id", "object", "model", "service_tier", "system_fingerprint"];
const TEXT_MESSAGE: [&str; 3] = ["refusal", "reasoning", "reasoning_content"];

/// Refuse what the shared rules don't look at and a client could take for a call: an unknown list
/// or object, any other member of a call, and a checked name in another case, since some clients
/// ignore case.
fn no_other_calls(body: &Node<'_>) -> Valid {
    let known = |node: &Node<'_>, checked: &[&str], inert: &[&str]| {
        require(node.object()?.iter().all(|m| {
            let is = |name: &&str| *m.name == *name.as_bytes();
            let structured = matches!(m.value.kind, Kind::Array(_) | Kind::Object(_));
            checked.iter().any(is)
                || !m.value.truthy()
                || (!checked.iter().any(|name| m.name.eq_ignore_ascii_case(name.as_bytes()))
                    && (!structured || inert.iter().any(is)))
        }))
    };
    let texts = |node: &Node<'_>, names: &[&str]| {
        require(names.iter().all(|name| node.some(name).is_none_or(Node::is_text)))
    };
    known(body, &["choices"], &INERT_REPLY)?;
    texts(body, &TEXT_REPLY)?;
    let single = |node: Option<&Node<'_>>| {
        require(node.is_none_or(|n| !matches!(n.kind, Kind::Array(_) | Kind::Object(_))))
    };
    single(body.get("created"))?;
    for choice in body.get("choices")?.array()? {
        known(choice, &["message"], &INERT_CHOICE)?;
        texts(choice, &["finish_reason"])?;
        single(choice.get("index"))?;
        let message = choice.get("message")?;
        known(message, &["role", "content", "tool_calls", "function_call"], &INERT_MESSAGE)?;
        texts(message, &TEXT_MESSAGE)?;
        require(message.some("content").is_none_or(|content| no_call(content)))?;
        for call in message.some("tool_calls").and_then(Node::array).unwrap_or_default() {
            only(call, &["index", "id", "type", "function", "provider_specific_fields"])?;
            only(call.get("function")?, &["name", "arguments"])?;
            // The gateway's Gemini adapter puts the call's signature here, and nothing else.
            if let Some(fields) = call.get("provider_specific_fields") {
                require(fields.exactly(&["thought_signature"]))?;
                require(fields.get("thought_signature")?.is_text())?;
            }
        }
    }
    Some(())
}

/// Content is a text. Some providers send a list of parts instead, which may hold text and thinking.
fn no_call(content: &Node<'_>) -> bool {
    let plain = |part: &Node<'_>| {
        part.get("type").is_some_and(|kind| kind.one_of(&["text", "thinking"]).is_some())
    };
    content.is_text()
        || content.array().is_some_and(|parts| !parts.is_empty() && parts.iter().all(plain))
}

/// The same for an `openai_compatible` server, held to the rules of a checked stream. Returns
/// only the members that were checked. `named` is whether the request forced one function.
///
/// # Errors
/// 502 with the code `tool_response_blocked`.
pub fn check_customer_chat_reply(
    body: &[u8],
    offered: &BTreeSet<String>,
    named: bool,
) -> Result<Bytes, GatewayError> {
    let body = strict(body).ok_or_else(blocked)?;
    shared_rules(&body, offered)?;
    customer_reply(&body, named).ok_or_else(blocked)?;
    let mut out = vec![b'{'];
    out.append(&mut envelope(&body));
    for name in ["choices", "usage"] {
        if let Some(value) = body.get(name) {
            member(name, value.raw, &mut out);
            out.push(b',');
        }
    }
    out.pop();
    out.push(b'}');
    Ok(out.into())
}

fn customer_reply(body: &Node<'_>, named: bool) -> Valid {
    let [choice] = body.get("choices")?.array()? else { return None };
    only(choice, &["index", "message", "finish_reason"])?;
    require(choice.get("index")?.count() == Some(0))?;
    let message = choice.get("message")?;
    only(message, &["role", "content", "refusal", "tool_calls"])?;
    let plain = |name| message.some(name).is_none_or(Node::is_text);
    require(plain("content") && plain("refusal"))?;
    let reason = choice.get("finish_reason")?.one_of(&FINISH)?;
    let calls = match message.get("tool_calls").filter(|calls| calls.truthy()) {
        Some(calls) => calls.array()?,
        None => &[],
    };
    require(calls.len() <= MAX_CALLS)?;
    let mut size = 0;
    let mut first = None;
    for call in calls {
        only(call, &["id", "type", "function"])?;
        let function = call.get("function")?;
        only(function, &["name", "arguments"])?;
        let arguments = function.get("arguments")?.text()?;
        size += call.get("id")?.text()?.len() + function.get("name")?.text()?.len();
        size += arguments.len();
        require(size <= MAX_HELD)?;
        first.get_or_insert(arguments);
    }
    check_finish(calls.len(), first.as_deref(), reason, named)
}

/// Check a Chat stream of an OpenAI, Azure or `openai_compatible` target. `inner` observes
/// usage and must come before this stage. The filter that hides the usage event comes after it.
///
/// `named` is whether the request forced one function. For Azure, the annotations of its content
/// filter are checked and then dropped, since they can quote a withheld call.
pub fn check_chat_stream(
    inner: Box<dyn StreamStage>,
    offered: BTreeSet<String>,
    family: Family,
    named: bool,
) -> Box<dyn StreamStage> {
    let azure = family.0 == "azure";
    Box::new(Checked::new(
        inner,
        Reply {
            offered,
            azure,
            named,
            filtered: false,
            calls: Vec::new(),
            held: 0,
            finish: None,
            usage: None,
            done: false,
        },
    ))
}

struct Call {
    /// As JSON.
    id: Vec<u8>,
    name: String,
    /// The JSON between the quotes. Each part of it was checked, so joining them is safe.
    arguments: Vec<u8>,
}

struct Reply {
    offered: BTreeSet<String>,
    azure: bool,
    named: bool,
    filtered: bool,
    calls: Vec<Call>,
    held: usize,
    /// The envelope of the last event, and the reason.
    finish: Option<(Vec<u8>, &'static str)>,
    /// The complete usage event.
    usage: Option<Vec<u8>>,
    done: bool,
}

/// One event from its envelope and the rest of its members.
fn frame(envelope: &[u8], rest: &[&[u8]], out: &mut Vec<u8>) {
    out.extend_from_slice(b"data: {");
    out.extend_from_slice(envelope);
    for part in rest {
        out.extend_from_slice(part);
    }
    out.extend_from_slice(b"}\n\n");
}

impl Reply {
    fn chunk(&mut self, chunk: &Node<'_>, out: &mut Vec<u8>) -> Valid {
        require(chunk.object().is_some() && chunk.get("error").is_none() && !self.done)?;
        let envelope = envelope(chunk);
        if let Some(usage) = chunk.some("usage") {
            require(self.usage.is_none() && usage.object().is_some())?;
            let mut event = Vec::new();
            let mut raw = Vec::new();
            compact(usage.raw, &mut raw);
            frame(&envelope, &[b"\"choices\":[],\"usage\":", &raw], &mut event);
            self.usage = Some(event);
        }
        if self.azure {
            for name in ["prompt_filter_results", "prompt_annotations"] {
                if let Some(prompts) = chunk.get(name) {
                    for prompt in prompts.array()? {
                        self.annotated(prompt)?;
                    }
                }
            }
        }
        let choice = match chunk.get("choices")?.array()? {
            [] => return Some(()),
            [choice] => choice,
            _ => return None,
        };
        let annotated = self.azure && self.annotated(choice)?;
        require(choice.object().is_some())?;
        // Azure annotates a choice without a delta.
        let delta = choice.get("delta");
        let empty = annotated && choice.some("delta").is_none();
        let delta = if empty { None } else { Some(delta?) };
        let finish = choice.some("finish_reason");
        require(choice.get("index")?.count() == Some(0))?;
        let known = ["index", "delta", "finish_reason", ANNOTATIONS[0], ANNOTATIONS[1]];
        only(choice, if annotated { &known } else { &known[..3] })?;
        let members = match delta {
            Some(delta) => delta.object()?,
            None => &[],
        };
        if annotated && finish.is_none() && !members.iter().any(|m| m.value.truthy()) {
            // Azure can filter late and annotate after the finish reason.
            return Some(());
        }
        require(self.finish.is_none())?;
        let mut text = Vec::new();
        if let Some(delta) = delta {
            only(delta, &["role", "content", "refusal", "tool_calls"])?;
            require(delta.some("role").is_none_or(|role| role.is("assistant")))?;
            for name in ["role", "content", "refusal"] {
                if let Some(value) = delta.get(name) {
                    require(value.is_text() || matches!(value.kind, Kind::Null))?;
                    if !text.is_empty() {
                        text.push(b',');
                    }
                    member(name, value.raw, &mut text);
                }
            }
            if let Some(calls) = delta.get("tool_calls").filter(|calls| calls.truthy()) {
                calls.array()?.iter().try_for_each(|part| self.hold(part))?;
            }
        }
        if let Some(finish) = finish {
            self.finish = Some((envelope.clone(), finish.one_of(&FINISH)?));
        }
        if !text.is_empty() {
            let rest: [&[u8]; 3] =
                [b"\"choices\":[{\"index\":0,\"delta\":{", &text, b"},\"finish_reason\":null}]"];
            frame(&envelope, &rest, out);
        }
        Some(())
    }

    /// Note Azure's filter results without releasing them. Returns whether there are any.
    fn annotated(&mut self, part: &Node<'_>) -> Option<bool> {
        let sound = |node: &Node<'_>| node.object().is_some() && node.get("error").is_none();
        require(sound(part))?;
        require(part.get(ANNOTATIONS[1]).is_none_or(|offsets| offsets.object().is_some()))?;
        if let Some(results) = part.get(ANNOTATIONS[0]) {
            require(sound(results))?;
            for result in results.object()? {
                require(sound(&result.value))?;
                match result.value.get("filtered").map(|flag| &flag.kind) {
                    None | Some(Kind::Bool(false)) => {}
                    Some(Kind::Bool(true)) => self.filtered = true,
                    Some(_) => return None,
                }
            }
        }
        Some(ANNOTATIONS.iter().any(|name| part.get(name).is_some()))
    }

    fn hold(&mut self, part: &Node<'_>) -> Valid {
        only(part, &["index", "id", "type", "function"])?;
        let position = usize::try_from(part.get("index")?.count()?).ok()?;
        require(position <= self.calls.len() && position < MAX_CALLS)?;
        let function = part.get("function").filter(|function| function.truthy());
        if let Some(function) = function {
            only(function, &["name", "arguments"])?;
        }
        let arguments = function.and_then(|function| function.some("arguments"));
        let size = arguments.map_or(Some(0), |a| a.text().map(|text| text.len()))?;
        if position == self.calls.len() {
            let (id, name) = (part.get("id")?, function?.get("name")?.string()?);
            require(part.get("type")?.is("function"))?;
            self.held += id.text()?.len() + name.len();
            self.calls.push(Call {
                id: id.raw.to_vec(),
                name: name.into_owned(),
                arguments: Vec::new(),
            });
        } else {
            // SDKs append a repeated name or ID, so "lookup" could become another function.
            let repeated = |value: Option<&Node<'_>>| value.is_some_and(Node::truthy);
            require(!repeated(part.get("id")) && !repeated(function.and_then(|f| f.get("name"))))?;
            require(part.some("type").is_none_or(|kind| kind.is("function")))?;
        }
        self.held += size;
        require(self.held <= MAX_HELD)?;
        if let Some(arguments) = arguments {
            self.calls.get_mut(position)?.arguments.extend_from_slice(arguments.inner());
        }
        Some(())
    }
}

/// The JSON string with this between its quotes.
fn quote(inner: &[u8]) -> Vec<u8> {
    [b"\"", inner, b"\""].concat()
}

impl Check for Reply {
    fn event(&mut self, sse: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), Refused> {
        let Some(data) = sse.data() else { return Ok(()) };
        if *data == *b"[DONE]" {
            let again = std::mem::replace(&mut self.done, true);
            return if again { Err(Refused::Broken) } else { Ok(()) };
        }
        strict(&data).and_then(|chunk| self.chunk(&chunk, out)).ok_or(Refused::Broken)
    }

    fn end(&mut self, out: &mut Vec<u8>) -> Result<(), Refused> {
        let (envelope, reason) = self.finish.take().ok_or(Refused::Broken)?;
        // The client never sees the annotations. The reason must tell it of the filter.
        if !self.done || (self.filtered && reason != "content_filter") {
            return Err(Refused::Broken);
        }
        let arguments = match &self.calls[..] {
            [call] => {
                strict(&quote(&call.arguments)).and_then(|a| a.text().map(|t| t.into_owned()))
            }
            _ => None,
        };
        check_finish(self.calls.len(), arguments.as_deref(), reason, self.named)
            .ok_or(Refused::Broken)?;

        let id = |call: &Call| {
            strict(&call.id)
                .and_then(|id| id.string().map(|id| id.into_owned()))
                .unwrap_or_default()
        };
        let calls: Vec<Rule> = self
            .calls
            .iter()
            .map(|call| {
                let function = vec![
                    ("name".to_owned(), text(&call.name)),
                    // Only its type matters here.
                    ("arguments".to_owned(), text("")),
                ];
                Rule::Object(vec![
                    ("id".to_owned(), Rule::String(id(call))),
                    ("type".to_owned(), text("function")),
                    ("function".to_owned(), Rule::Object(function)),
                ])
            })
            .collect();
        let calls = if calls.is_empty() { Rule::Null } else { Rule::Array(calls) };
        let message = vec![("role".into(), text("assistant")), ("tool_calls".into(), calls)];
        let choice =
            vec![("message".into(), Rule::Object(message)), ("finish_reason".into(), text(reason))];
        let whole = vec![("choices".into(), Rule::Array(vec![Rule::Object(choice)]))];
        gw_policy_rules::check_response_tools(&Rule::Object(whole), &self.offered)
            .map_err(|_| Refused::Blocked)?;

        if !self.calls.is_empty() {
            let mut list = Vec::new();
            for (index, call) in self.calls.iter().enumerate() {
                if index > 0 {
                    list.push(b',');
                }
                list.extend_from_slice(format!("{{\"index\":{index},\"id\":").as_bytes());
                list.extend_from_slice(&call.id);
                // The rules allow only letters, digits, `_` and `-` in a name.
                let name = format!(
                    ",\"type\":\"function\",\"function\":{{\"name\":\"{}\",\"arguments\":",
                    call.name
                );
                list.extend_from_slice(name.as_bytes());
                list.extend_from_slice(&quote(&call.arguments));
                list.extend_from_slice(b"}}");
            }
            let rest: [&[u8]; 3] = [
                b"\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[",
                &list,
                b"]},\"finish_reason\":null}]",
            ];
            frame(&envelope, &rest, out);
        }
        let last =
            format!("\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{reason}\"}}]");
        frame(&envelope, &[last.as_bytes()], out);
        out.extend_from_slice(self.usage.as_deref().unwrap_or_default());
        out.extend_from_slice(b"data: [DONE]\n\n");
        Ok(())
    }

    fn failure(&self, error: &GatewayError, out: &mut Vec<u8>) {
        // Never [DONE]. The status is already sent.
        let code = error.code.as_deref().unwrap_or_default();
        let data = format!(
            "data: {{\"error\":{{\"code\":\"{code}\",\"message\":\"{}\"}}}}\n\n",
            error.message
        );
        out.extend_from_slice(data.as_bytes());
    }
}
