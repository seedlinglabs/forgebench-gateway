//! Google's `v1beta` API in front of a Chat provider: routes, model list and requests. Python's
//! `providers/gemini/routes.py` and `gemini_formats.py`.
//!
//! These routes accept inline text and functions. External files, built-in tools and stateful
//! resources are refused.

use crate::messages::source;
use crate::tree::{Node, Raw, Writer, dumps, escape, mode_of, python_str};
use gw_types::{ApiRequest, GatewayError, HttpRequest, JsonText, Operation, PromptBound, Value};
use std::borrow::Cow;
use std::collections::HashSet;

/// What the part of the path after the last colon asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    /// `:generateContent`
    Generate,
    /// `:streamGenerateContent`
    Stream,
    /// `:countTokens`, answered locally with an estimate.
    Count,
}

impl Method {
    /// In the order of the model list.
    pub const ALL: [Self; 3] = [Self::Generate, Self::Stream, Self::Count];

    /// The name in paths and in the model list.
    pub fn name(self) -> &'static str {
        match self {
            Self::Generate => "generateContent",
            Self::Stream => "streamGenerateContent",
            Self::Count => "countTokens",
        }
    }

    /// The name a client's operation grant uses.
    pub fn grant(self) -> &'static str {
        match self {
            Self::Generate => "/v1beta/models/{model:path}:generateContent",
            Self::Stream => "/v1beta/models/{model:path}:streamGenerateContent",
            Self::Count => "/v1beta/models/{model:path}:countTokens",
        }
    }
}

/// A Google route, with the public alias from its path.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Route {
    /// `GET /v1beta/models`. Grant: `/v1beta/models`.
    List,
    /// `GET /v1beta/models/ALIAS`. Grant: `/v1beta/models/{model:path}`.
    Get(String),
    /// `POST /v1beta/models/ALIAS:METHOD`
    Call(Method, String),
}

/// Match a method and a percent-decoded path. An alias can hold slashes and colons.
pub fn route(method: &str, path: &str) -> Option<Route> {
    let rest = path.strip_prefix("/v1beta/models")?;
    match (method, rest.strip_prefix('/')) {
        ("GET", None) if rest.is_empty() => Some(Route::List),
        ("GET", Some(alias)) => Some(Route::Get(alias.to_owned())),
        ("POST", Some(target)) => {
            let (alias, name) = target.rsplit_once(':')?;
            let method = Method::ALL.into_iter().find(|method| method.name() == name)?;
            Some(Route::Call(method, alias.to_owned()))
        }
        _ => None,
    }
}

/// The one header that holds the client's credential.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Credential {
    /// The whole value of `x-goog-api-key` or `x-api-key`.
    ApiKey,
    /// `authorization`, with its scheme.
    Authorization,
}

/// Find the credential header. Google clients can also put a key into the URL. That is refused,
/// because URLs end up in logs: don't log this query.
pub fn credential(request: &HttpRequest) -> Result<Credential, GatewayError> {
    if query_values(request.query.as_deref(), "key").next().is_some() {
        return Err(GatewayError::request("Send credentials in x-goog-api-key"));
    }
    let mut found = request.headers.iter().filter_map(|(name, _)| {
        let is = |other: &str| name.eq_ignore_ascii_case(other);
        if is("x-goog-api-key") || is("x-api-key") {
            Some(Credential::ApiKey)
        } else {
            is("authorization").then_some(Credential::Authorization)
        }
    });
    match (found.next(), found.next()) {
        (Some(only), None) => Ok(only),
        _ => Err(GatewayError::auth("Invalid gateway token")),
    }
}

/// Every value of one query parameter, decoded.
fn query_values<'q>(query: Option<&'q str>, name: &'q str) -> impl Iterator<Item = String> + 'q {
    query.unwrap_or_default().split('&').filter_map(move |pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        (!pair.is_empty() && form_decode(key) == name).then(|| form_decode(value))
    })
}

fn form_decode(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut at = 0;
    while let Some(c) = b.get(at) {
        let hex = |i: usize| b.get(i).and_then(|c| char::from(*c).to_digit(16));
        at += 1;
        out.push(match (c, hex(at), hex(at + 1)) {
            (b'%', Some(high), Some(low)) => {
                at += 2;
                (high << 4 | low) as u8
            }
            (b'+', ..) => b' ',
            _ => *c,
        });
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The answer to `GET /v1beta/models`. `aliases` are the ones the caller may use and for which
/// [`supported`] holds, in the operator's order. `methods` are the ones the caller may use.
pub fn list_models(
    aliases: &[&str],
    methods: &[Method],
    query: Option<&str>,
) -> Result<String, GatewayError> {
    let number = |name, default, digits| {
        let text = query_values(query, name).last().unwrap_or_else(|| String::from(default));
        let valid = (1..=digits).contains(&text.len()) && text.bytes().all(|c| c.is_ascii_digit());
        text.parse::<usize>().ok().filter(|_| valid)
    };
    let (Some(size @ 1..=1000), Some(offset)) =
        (number("pageSize", "50", 4), number("pageToken", "0", 10))
    else {
        return Err(GatewayError::request("Invalid model page"));
    };
    let end = offset.saturating_add(size);
    let mut out = Writer::new(false);
    out.fixed(r#"{"models": ["#);
    for (i, alias) in aliases.iter().skip(offset).take(size).enumerate() {
        out.fixed(if i > 0 { ", " } else { "" });
        model_entry(alias, methods, &mut out);
    }
    out.out.push(']');
    if end < aliases.len() {
        out.fixed(r#", "nextPageToken": "#);
        out.text(&end.to_string());
    }
    out.out.push('}');
    Ok(out.out)
}

/// The answer to `GET /v1beta/models/ALIAS`. Arguments as for [`list_models`].
pub fn get_model(
    alias: &str,
    aliases: &[&str],
    methods: &[Method],
) -> Result<String, GatewayError> {
    if !aliases.contains(&alias) {
        return Err(GatewayError::not_found("Model is not configured"));
    }
    let mut out = Writer::new(false);
    model_entry(alias, methods, &mut out);
    Ok(out.out)
}

fn model_entry(alias: &str, methods: &[Method], out: &mut Writer) {
    out.fixed(r#"{"name": "#);
    out.text(&format!("models/{alias}"));
    out.fixed(r#", "baseModelId": "#);
    out.text(alias);
    out.fixed(r#", "displayName": "#);
    out.text(alias);
    out.fixed(r#", "supportedGenerationMethods": ["#);
    for (i, method) in Method::ALL.into_iter().filter(|m| methods.contains(m)).enumerate() {
        out.fixed(if i > 0 { ", " } else { "" });
        out.text(method.name());
    }
    out.out.push_str("]}");
}

const EXPRESS_MODELS: [&str; 14] = [
    "gemini-2.5-flash",
    "gemini-2.5-flash-lite",
    "gemini-2.5-pro",
    "gemini-3-flash-preview",
    "gemini-3.1-flash-lite",
    "gemini-3.1-pro-preview",
    "gemini-3.1-pro-preview-customtools",
    "gemini-3.5-flash",
    "gemini-3.5-flash-lite",
    "gemini-3.6-flash",
    "gemini-3.7-flash",
    "gemini-3.8-flash",
    "gemini-3.8-flash-cyber",
    "gemini-robotics-er-2-preview",
];

/// Gemini models outside the common name pattern that the Chat translator knows.
const OTHER_GEMINI: [&str; 6] = [
    "gemini-flash-latest",
    "gemini-flash-lite-latest",
    "gemini-pro-latest",
    "gemini-gemma-2-27b-it",
    "gemini-gemma-2-9b-it",
    "gemini-robotics-er-2-preview",
];

/// Whether this bridge can serve an alias. `in_catalog` tells if the bundled catalog lists a
/// model as Chat for a family: a provider also has speech, embedding and search models.
pub fn supported(
    alias: &str,
    family: &str,
    model: &str,
    in_catalog: impl Fn(&str, &str) -> bool,
) -> bool {
    let segment = |part: &str| {
        let word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
        part.bytes().next().is_some_and(word)
            && part.bytes().all(|c| word(c) || matches!(c, b'.' | b':' | b'@' | b'-'))
    };
    if !alias.split('/').all(segment) {
        return false;
    }
    match family {
        "vertex_express" => EXPRESS_MODELS.contains(&model),
        "vertex" => in_catalog("gemini", model) && common_gemini(model),
        "openai" => in_catalog("openai", model) && openai_text(model),
        "gemini" => {
            in_catalog("gemini", model) && (common_gemini(model) || OTHER_GEMINI.contains(&model))
        }
        "anthropic" => in_catalog("anthropic", model),
        _ => false,
    }
}

/// `gemini-(2\.5|3(\.[0-9]+)?)-[a-zA-Z0-9][a-zA-Z0-9_.-]*`
fn common_gemini(model: &str) -> bool {
    let Some((version, name)) = model.strip_prefix("gemini-").and_then(|rest| rest.split_once('-'))
    else {
        return false;
    };
    let minor = |digits: &str| !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit());
    (version == "2.5" || version == "3" || version.strip_prefix("3.").is_some_and(minor))
        && name.bytes().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
}

/// OpenAI Chat models whose request builder can express these requests.
fn openai_text(model: &str) -> bool {
    let mut start = model.chars();
    let o_series = start.next() == Some('o') && start.next().is_some_and(char::is_numeric);
    matches!(model, "o3" | "o3-2025-04-16" | "o4-mini")
        || !(o_series
            || model.contains("search")
            || model.contains("audio")
            || matches!(model, "gpt-4" | "gpt-3.5-turbo-16k"))
}

pub(crate) fn new_call_id() -> String {
    let id: u128 = rand::random();
    format!("call_{:024x}", id >> 32)
}

/// Whether `key` is `name` or its snake case form.
fn spelled(key: &str, name: &str) -> bool {
    let snake = name.chars().flat_map(|c| {
        c.is_ascii_uppercase().then_some('_').into_iter().chain([c.to_ascii_lowercase()])
    });
    key == name || key.chars().eq(snake)
}

/// The members of an object under their camel case names. `None` if one is unknown or comes in
/// both spellings: the bridge would silently ignore it.
struct Fields<'n, 'a>(Vec<(&'static str, &'n Node<'a>)>);

impl<'n, 'a> Fields<'n, 'a> {
    fn new(node: &'n Node<'a>, names: &[&'static str]) -> Option<Self> {
        let mut found = Vec::new();
        for (key, value) in node.members()? {
            let key = key.text()?;
            let name = names.iter().find(|name| spelled(&key, name))?;
            if found.iter().any(|(other, _)| other == name) {
                return None;
            }
            found.push((*name, value));
        }
        Some(Self(found))
    }

    fn get(&self, name: &str) -> Option<&'n Node<'a>> {
        self.0.iter().find(|(key, _)| *key == name).map(|(_, value)| *value)
    }
}

fn check(valid: bool) -> Option<()> {
    valid.then_some(())
}

fn text_member<'a>(node: &Node<'a>, name: &str) -> Option<Raw<'a>> {
    node.at(name).raw()
}

/// The chosen signature of a part, if it is usable.
fn signature<'a>(part: &Node<'a>) -> Option<Raw<'a>> {
    let value = part.get("thoughtSignature").or_else(|| part.get("thought_signature"))?;
    value.raw().filter(|raw| !raw.inner.is_empty())
}

/// Appends Chat messages.
#[derive(Default)]
struct Messages {
    out: String,
    /// One that isn't a system message was written.
    any: bool,
    /// Calls of the current model turn that wait for a response: ID and name, oldest first.
    open: Vec<(String, String)>,
}

impl Messages {
    fn start(&mut self, role: &str) {
        self.any |= role != "system";
        // Every message ends with a brace, so a bracket is the start of the list.
        let first = self.out.ends_with('[');
        self.out.push_str(if first { "{\"role\":\"" } else { ",{\"role\":\"" });
        self.out.push_str(role);
        self.out.push('"');
    }

    /// Strings joined into one, byte for byte.
    fn joined(&mut self, parts: &[Raw<'_>], between: &str) {
        self.out.push('"');
        for (i, part) in parts.iter().enumerate() {
            self.out.push_str(if i > 0 { between } else { "" });
            self.out.push_str(part.inner);
        }
        self.out.push('"');
    }

    fn text(&mut self, text: &str) {
        self.out.push('"');
        escape(text, false, &mut self.out);
        self.out.push('"');
    }

    fn system(&mut self, instruction: &Node<'_>) -> Option<()> {
        let parts = match instruction {
            Node::Str(raw) => vec![*raw],
            _ => {
                let parts = instruction.at("parts").items()?.iter();
                parts.map(|part| text_member(part, "text")).collect::<Option<Vec<_>>>()?
            }
        };
        let parts: Vec<_> = parts.into_iter().filter(|part| !part.inner.is_empty()).collect();
        if !parts.is_empty() {
            self.start("system");
            self.out.push_str(",\"content\":");
            self.joined(&parts, "\\n");
            self.out.push('}');
        }
        Some(())
    }

    fn turn(&mut self, turn: &Node<'_>) -> Option<()> {
        let role = turn.at("role");
        let model = role.is("model");
        check(turn.members().is_some())?;
        check(model || role.is_null() || role.is("user") || role.is("function"))?;
        let parts = turn.at("parts").items().filter(|parts| !parts.is_empty())?;
        let allowed = if model {
            ["functionCall", "function_call"]
        } else {
            ["functionResponse", "function_response"]
        };
        let mut read = Vec::with_capacity(parts.len());
        for part in parts {
            let mut data = part.members()?.iter().filter(|(key, _)| {
                !(key.is("thought") || key.is("thoughtSignature") || key.is("thought_signature"))
            });
            let (Some((key, value)), None) = (data.next(), data.next()) else { return None };
            let content = match value {
                Node::Str(raw) if key.is("text") => Content::Text(*raw),
                _ => {
                    check(allowed.iter().any(|name| key.is(name)))?;
                    let name = text_member(value, "name")?.text()?;
                    check(!name.is_empty())?;
                    Content::Function(value, name)
                }
            };
            // Earlier thoughts are not part of the history that Chat accepts.
            if !part.at("thought").truthy() {
                read.push((content, signature(part)));
            }
        }
        if model { self.model(&read) } else { self.user(&read) }
    }

    fn model(&mut self, parts: &[(Content<'_, '_>, Option<Raw<'_>>)]) -> Option<()> {
        let (mut texts, mut calls, mut text_signature) = (Vec::new(), String::new(), None);
        for (content, signature) in parts {
            let (call, name) = match content {
                Content::Text(raw) => {
                    texts.push(*raw);
                    text_signature = signature.or(text_signature);
                    continue;
                }
                Content::Function(call, name) => (call, name),
            };
            let id = call.at("id");
            let id = if id.truthy() { python_str(id)? } else { new_call_id() };
            calls.push_str(if calls.is_empty() { "{\"id\":\"" } else { ",{\"id\":\"" });
            escape(&id, false, &mut calls);
            calls.push_str(r#"","type":"function","function":{"name":""#);
            escape(name, false, &mut calls);
            calls.push_str(r#"","arguments":""#);
            let args = call.at("args");
            let args = if args.truthy() { dumps(args)? } else { "{}".to_owned() };
            escape(&args, false, &mut calls);
            calls.push_str("\"}");
            if let Some(signature) = signature {
                calls.push_str(",\"provider_specific_fields\":{\"thought_signature\":\"");
                calls.push_str(signature.inner);
                calls.push_str("\"}");
            }
            calls.push('}');
            self.open.push((id, name.clone().into_owned()));
        }
        let silent = texts.iter().all(|text| text.inner.is_empty());
        if silent && calls.is_empty() {
            return Some(());
        }
        self.start("assistant");
        self.out.push_str(",\"content\":");
        if silent {
            self.out.push_str("null");
        } else {
            self.joined(&texts, "");
        }
        if !calls.is_empty() {
            self.out.push_str(",\"tool_calls\":[");
            self.out.push_str(&calls);
            self.out.push(']');
        }
        if let Some(signature) = text_signature {
            // The Gemini translator reads text signatures as a list.
            self.out.push_str(",\"provider_specific_fields\":{\"thought_signatures\":[");
            self.joined(&[signature], "");
            self.out.push_str("]}");
        }
        self.out.push('}');
        Some(())
    }

    fn user(&mut self, parts: &[(Content<'_, '_>, Option<Raw<'_>>)]) -> Option<()> {
        let mut texts: Vec<Cow<'_, str>> = Vec::new();
        for (content, _) in parts {
            let (reply, name) = match content {
                Content::Text(raw) => {
                    texts.push(raw.inner.into());
                    continue;
                }
                Content::Function(reply, name) => (reply, name),
            };
            let id = reply.at("id");
            let id = if id.truthy() { Some(python_str(id)?) } else { None };
            let response = reply.at("response");
            let body = match response.get("result") {
                Some(result) => dumps(result)?,
                None if response.is_null() => "{}".to_owned(),
                None => dumps(response)?,
            };
            let place = self.open.iter().position(|(call_id, call_name)| match &id {
                Some(id) => call_id == id,
                None => call_name == name,
            });
            let Some(place) = place else {
                // Nothing to pair with (a truncated history): a dangling tool message would be
                // refused by the provider, so keep the result as text.
                let mut text = String::new();
                escape(&format!("[result of {name}: {body}]"), false, &mut text);
                texts.push(text.into());
                continue;
            };
            let (id, _) = self.open.remove(place);
            self.start("tool");
            self.out.push_str(",\"tool_call_id\":");
            self.text(&id);
            self.out.push_str(",\"content\":");
            self.text(&body);
            self.out.push('}');
        }
        if !texts.is_empty() {
            self.start("user");
            self.out.push_str(",\"content\":");
            if let [only] = &*texts {
                self.out.push('"');
                self.out.push_str(only);
                self.out.push('"');
            } else {
                for (i, text) in texts.iter().enumerate() {
                    self.out.push_str(if i == 0 { "[" } else { "," });
                    self.out.push_str("{\"type\":\"text\",\"text\":\"");
                    self.out.push_str(text);
                    self.out.push_str("\"}");
                }
                self.out.push(']');
            }
            self.out.push('}');
        }
        self.open.clear(); // A turn that isn't the model's ends the round.
        Some(())
    }
}

enum Content<'n, 'a> {
    Text(Raw<'a>),
    /// A call or a response, with its name.
    Function(&'n Node<'a>, Cow<'a, str>),
}

/// Write any value, byte for byte.
fn copy(node: &Node<'_>, out: &mut String) {
    if let Node::Str(raw) = node {
        out.push('"');
        out.push_str(raw.inner);
        out.push('"');
    } else {
        out.push_str(source(node));
    }
}

/// Write a schema with `OBJECT` and `STRING` as `object` and `string`. Only a text `type` is
/// touched, so a property that is itself named `type` is left alone.
fn lower_types(schema: &Node<'_>, out: &mut String) {
    match schema {
        Node::Arr(items, _) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                out.push_str(if i > 0 { "," } else { "" });
                lower_types(item, out);
            }
            out.push(']');
        }
        Node::Obj(members, _) => {
            out.push('{');
            for (i, (key, value)) in members.iter().enumerate() {
                out.push_str(if i > 0 { ",\"" } else { "\"" });
                out.push_str(key.inner);
                out.push_str("\":");
                match value.raw().and_then(Raw::text) {
                    Some(text) if key.is("type") => {
                        out.push('"');
                        escape(&text.to_lowercase(), false, out);
                        out.push('"');
                    }
                    _ => lower_types(value, out),
                }
            }
            out.push('}');
        }
        _ => copy(schema, out),
    }
}

/// Append `tools` and `tool_choice`, each with a comma before it.
fn tools(body: &Node<'_>, choice: Option<&Node<'_>>, out: &mut String) -> Option<()> {
    let list = match body.get("tools") {
        None => &[],
        Some(tools) => tools.items()?,
    };
    let mut names = HashSet::new();
    for tool in list {
        let Some([(key, declarations)]) = tool.members() else { return None };
        check(key.is("functionDeclarations") || key.is("function_declarations"))?;
        for declaration in declarations.items().filter(|items| !items.is_empty())? {
            let known = ["name", "description", "parameters", "parametersJsonSchema"];
            let item = Fields::new(declaration, &known)?;
            let raw = item.get("name")?.raw().filter(|raw| !raw.inner.is_empty())?;
            out.push_str(if names.is_empty() { ",\"tools\":[" } else { "," });
            check(names.insert(raw.text()?))?;
            out.push_str("{\"type\":\"function\",\"function\":{\"name\":");
            copy(item.get("name")?, out);
            let description = item.get("description");
            check(description.is_none_or(|text| text.raw().is_some()))?;
            if let Some(description) = description.filter(|text| text.truthy()) {
                out.push_str(",\"description\":");
                copy(description, out);
            }
            out.push_str(",\"parameters\":");
            match (item.get("parametersJsonSchema"), item.get("parameters")) {
                (Some(schema @ Node::Obj(..)), None) => copy(schema, out),
                (None, Some(schema @ Node::Obj(..))) => lower_types(schema, out),
                (None, None) => out.push_str(r#"{"type":"object","properties":{}}"#),
                _ => return None,
            }
            out.push_str("}}");
        }
    }
    if !names.is_empty() {
        out.push(']');
    }
    let Some(choice) = choice.filter(|choice| !choice.is_null()) else { return Some(()) };
    let config = Fields::new(choice, &["functionCallingConfig"])?;
    let calling =
        Fields::new(config.get("functionCallingConfig")?, &["mode", "allowedFunctionNames"])?;
    let mode = calling.get("mode")?;
    check(!names.is_empty())?;
    out.push_str(",\"tool_choice\":");
    match calling.get("allowedFunctionNames") {
        None if mode.is("AUTO") => out.push_str("\"auto\""),
        None if mode.is("ANY") => out.push_str("\"required\""),
        None if mode.is("NONE") => out.push_str("\"none\""),
        // A named tool choice can express only one required function.
        Some(Node::Arr(allowed, _)) if mode.is("ANY") => {
            let [only] = &**allowed else { return None };
            check(names.contains(&only.raw()?.text()?))?;
            out.push_str(r#"{"type":"function","function":{"name":"#);
            copy(only, out);
            out.push_str("}}");
        }
        _ => return None,
    }
    Some(())
}

const GENERATION: [&str; 14] = [
    "temperature",
    "seed",
    "topP",
    "topK",
    "maxOutputTokens",
    "stopSequences",
    "presencePenalty",
    "frequencyPenalty",
    "candidateCount",
    "responseModalities",
    "responseMimeType",
    "responseSchema",
    "responseJsonSchema",
    "thinkingConfig",
];

fn positive(node: &Node<'_>) -> Option<()> {
    check(!node.int()?.starts_with(['-', '0']))
}

fn effort(config: &Node<'_>) -> Option<&'static str> {
    let thinking = Fields::new(config, &["thinkingLevel", "thinkingBudget", "includeThoughts"])?;
    check(matches!(thinking.get("includeThoughts"), None | Some(Node::Bool(true))))?;
    match (thinking.get("thinkingLevel"), thinking.get("thinkingBudget")) {
        (Some(level), None) => [("LOW", "low"), ("MEDIUM", "medium"), ("HIGH", "high")]
            .into_iter()
            .find_map(|(name, effort)| level.is(name).then_some(effort)),
        (None, Some(budget)) => {
            positive(budget)?;
            Some(match budget.count() {
                Some(..=1024) => "low",
                Some(..=8192) => "medium",
                _ => "high",
            })
        }
        _ => None,
    }
}

/// Append the generation options, each with a comma before it. Returns `topK`, which goes last.
fn generation<'n, 'a>(config: &'n Node<'a>, out: &mut String) -> Option<Option<&'n Node<'a>>> {
    let config = Fields::new(config, &GENERATION)?;
    let get = |name| config.get(name);
    for name in ["maxOutputTokens", "topK", "candidateCount"] {
        get(name).map_or(Some(()), positive)?;
    }
    check(get("candidateCount").is_none_or(|count| count.count() == Some(1)))?;
    check(get("seed").is_none_or(|seed| seed.int().is_some()))?;
    for (name, chat) in [
        ("maxOutputTokens", "max_tokens"),
        ("temperature", "temperature"),
        ("topP", "top_p"),
        ("seed", "seed"),
        ("presencePenalty", "presence_penalty"),
        ("frequencyPenalty", "frequency_penalty"),
    ] {
        if let Some(value) = get(name) {
            let Node::Num(text) = value else { return None };
            out.push_str(&format!(",\"{chat}\":{text}"));
        }
    }
    if let Some(stops) = get("stopSequences") {
        let stops_list = stops.items()?;
        check(stops_list.iter().all(|stop| stop.raw().is_some()))?;
        if !stops_list.is_empty() {
            out.push_str(",\"stop\":");
            copy(stops, out);
        }
    }
    let json = match get("responseMimeType") {
        None => false,
        Some(mime) => {
            check(mime.is("text/plain") || mime.is("application/json"))?;
            mime.is("application/json")
        }
    };
    let start =
        r#","response_format":{"type":"json_schema","json_schema":{"name":"response","schema":"#;
    match (get("responseSchema"), get("responseJsonSchema")) {
        (None, None) if json => out.push_str(",\"response_format\":{\"type\":\"json_object\"}"),
        (None, None) => {}
        (Some(schema @ Node::Obj(..)), None) if json => {
            out.push_str(start);
            lower_types(schema, out);
            out.push_str("}}");
        }
        (None, Some(schema @ Node::Obj(..))) if json => {
            out.push_str(start);
            copy(schema, out);
            out.push_str("}}");
        }
        _ => return None,
    }
    if let Some(modalities) = get("responseModalities") {
        check(matches!(modalities.items(), Some([only]) if only.is("TEXT")))?;
    }
    if let Some(thinking) = get("thinkingConfig") {
        out.push_str(&format!(",\"reasoning_effort\":\"{}\"", effort(thinking)?));
    }
    Some(get("topK"))
}

/// A field that has two spellings. `None` if the client sent both.
fn either<'n, 'a>(body: &'n Node<'a>, camel: &str, snake: &str) -> Option<Option<&'n Node<'a>>> {
    match (body.get(camel), body.get(snake)) {
        (Some(_), Some(_)) => None,
        (first, second) => Some(first.or(second)),
    }
}

/// `size` is the length of the request, a good guess for the result.
fn convert(body: &Node<'_>, method: Method, alias: &str, size: usize) -> Option<String> {
    let mut body = body;
    let inner;
    if method == Method::Count
        && let Some([(key, request)]) = body.members()
        && (key.is("generateContentRequest") || key.is("generate_content_request"))
    {
        let Node::Obj(members, text) = request else { return None };
        let model = request.get("model");
        check(model.is_none_or(|m| m.is(alias) || m.is(&format!("models/{alias}"))))?;
        let rest = members.iter().filter(|(key, _)| !key.is("model")).cloned().collect();
        inner = Node::Obj(rest, text);
        body = &inner;
    }
    let known = [
        "contents",
        "systemInstruction",
        "system_instruction",
        "tools",
        "toolConfig",
        "tool_config",
        "generationConfig",
        "generation_config",
    ];
    check(body.members()?.iter().all(|(key, _)| known.iter().any(|name| key.is(name))))?;
    let choice = either(body, "toolConfig", "tool_config")?;
    let config = either(body, "generationConfig", "generation_config")?;
    let instruction = either(body, "systemInstruction", "system_instruction")?;

    let mut messages = Messages::default();
    messages.out.reserve(size + size / 16 + 256);
    messages.out.push_str("{\"model\":\"");
    escape(alias, false, &mut messages.out);
    messages.out.push_str("\",\"messages\":[");
    if let Some(instruction) = instruction {
        messages.system(instruction)?;
    }
    for turn in body.at("contents").items().filter(|turns| !turns.is_empty())? {
        messages.turn(turn)?;
    }
    check(messages.any)?;

    let mut out = messages.out;
    let stream = method == Method::Stream;
    out.push_str(if stream { "],\"stream\":true" } else { "],\"stream\":false" });
    let top_k = config.map_or(Some(None), |config| generation(config, &mut out))?;
    tools(body, choice, &mut out)?;
    if let Some(Node::Num(top_k)) = top_k {
        out.push_str(&format!(",\"top_k\":{top_k}"));
    }
    out.push('}');
    Some(out)
}

/// The Chat request for a Google request. `alias` comes from the path, and so does `method`.
///
/// Every refusal has the same text, because Python's has. Show it with
/// [`gw_types::render`] and [`gw_types::Dialect::Google`].
pub fn google_to_chat(
    method: Method,
    alias: &str,
    query: Option<&str>,
    body: &JsonText,
) -> Result<ApiRequest, GatewayError> {
    if method == Method::Stream {
        let mut forms = query_values(query, "alt");
        if forms.next().is_some_and(|form| form != "sse") || forms.next().is_some() {
            return Err(GatewayError::request("Expected alt=sse"));
        }
    }
    let refused = || GatewayError::request("Invalid or unsupported Gemini request");
    let text = std::str::from_utf8(body.bytes()).map_err(|_| refused())?;
    let node = Node::parse(text, mode_of(body)).map_err(|_| refused())?;
    let chat = convert(&node, method, alias, text.len()).ok_or_else(refused)?;
    Ok(ApiRequest {
        op: Operation::Chat,
        alias: alias.into(),
        stream: method == Method::Stream,
        text: JsonText::client(chat.into()).map_err(|_| refused())?,
        upload: None,
        headers: Vec::new(),
    })
}

/// The estimate behind `countTokens`: tokens and the ceiling for the call that charges the
/// minute limit. `chat` is a converted request.
pub fn count_tokens(chat: &ApiRequest) -> Result<(u64, PromptBound), GatewayError> {
    // One pass over the text. Attachments and other rare shapes need the values.
    if let Ok(scanned) = gw_size::scan_request(chat.text.bytes(), gw_size::Api::Chat) {
        return Ok((scanned.sizes.prompt, PromptBound::from(&scanned.sizes.bound)));
    }
    let body = chat.text.value();
    let messages = body.get("messages").and_then(Value::as_array).unwrap_or_default();
    let sizes = gw_size::token_sizes(messages, &gw_size::Extra::from_body(&body), &[], false)
        .map_err(|_| GatewayError::request("Invalid or unsupported Gemini request"))?;
    Ok((sizes.prompt, PromptBound::from(&sizes.bound)))
}

/// The answer to `countTokens`.
pub fn count_reply(tokens: u64) -> String {
    format!("{{\"totalTokens\":{tokens}}}")
}
