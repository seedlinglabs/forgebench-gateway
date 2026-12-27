//! An Anthropic Messages request as a Chat request. Python's `messages_bridge.py`.
//!
//! Everything that Chat can't express is refused. Nothing is dropped silently.

use crate::tree::{Mode, Node, Raw, Writer, escape, is_int, mode_of, number};
use gw_types::{ApiRequest, Body, GatewayError, JsonText, Operation};
use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt;

type Res<T> = Result<T, GatewayError>;

/// Chat tool messages have no error flag, so the model reads it in the text.
pub const TOOL_ERROR_PREFIX: &str = "[tool_result is_error=true]\n";

/// A place in the request, such as `messages.1.content.0`. Only printed for a refusal.
#[derive(Clone, Copy)]
enum At<'a> {
    Name(&'a str),
    Field(&'a At<'a>, &'a str),
    Item(&'a At<'a>, usize),
}

impl fmt::Display for At<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => f.write_str(name),
            Self::Field(parent, name) => write!(f, "{parent}.{name}"),
            Self::Item(parent, index) => write!(f, "{parent}.{index}"),
        }
    }
}

impl At<'_> {
    fn refuse<T>(&self, why: &str) -> Res<T> {
        Err(GatewayError::unsupported(format!("Messages to Chat: {self}: {why}")))
    }
}

/// Values that ask for nothing beyond Chat's own behavior. SDK replies that are sent back as
/// they came carry the nulls. `None` for a name that isn't listed.
fn inert(name: &str, value: &Node<'_>) -> Option<bool> {
    let none = value.is_null();
    let empty = || matches!(value, Node::Arr(items, _) if items.is_empty());
    let members = value.members();
    Some(match name {
        "cache_control" | "container" | "inference_geo" | "parsed_output" | "thinking"
        | "toolset_name" => none,
        "allowed_callers" => none || matches!(value.items(), Some([only]) if only.is("direct")),
        "caller" => {
            none || matches!(members, Some([(key, kind)]) if key.is("type") && kind.is("direct"))
        }
        "citations" | "input_examples" | "stop_sequences" => none || empty(),
        "defer_loading" => none || matches!(value, Node::Bool(false)),
        "eager_input_streaming" => none || matches!(value, Node::Bool(true)),
        "metadata" => {
            none || match members {
                Some([]) => true,
                Some([(key, user)]) => key.is("user_id") && user.is_null(),
                _ => false,
            }
        }
        "output_config" => none || members.is_some_and(<[_]>::is_empty),
        // Named in the refusal, but never accepted.
        "api_key" | "base_url" | "betas" | "context_management" | "mcp_servers" | "top_k" => false,
        _ => return None,
    })
}

/// Check the members of an object. `required` is sorted.
fn fields(node: &Node<'_>, at: &At<'_>, required: &[&str], optional: &[&str]) -> Res<()> {
    let Some(members) = node.members() else { return at.refuse("expected an object") };
    let why = "unsupported field or value";
    for (key, value) in members {
        let key = key.text().unwrap_or_default();
        if required.contains(&&*key) || optional.contains(&&*key) {
            continue;
        }
        match inert(&key, value) {
            Some(true) => {}
            // A refusal can name a field of the protocol, never an arbitrary key.
            Some(false) => return At::Field(at, &key).refuse(why),
            None => return at.refuse(why),
        }
    }
    let missing: Vec<_> = required.iter().filter(|n| node.get(n).is_none()).copied().collect();
    if missing.is_empty() { Ok(()) } else { at.refuse(&format!("missing {}", missing.join(", "))) }
}

/// Message content: plain text is one text block.
enum Blocks<'n, 'a> {
    Text(Raw<'a>),
    List(&'n [Node<'a>]),
}

#[derive(Clone, Copy)]
enum Block<'n, 'a> {
    Text(Raw<'a>),
    Node(&'n Node<'a>),
}

impl<'n, 'a> Blocks<'n, 'a> {
    fn new(content: &'n Node<'a>, at: &At<'_>) -> Res<Self> {
        match content {
            Node::Str(raw) => Ok(Self::Text(*raw)),
            Node::Arr(items, _) if !items.is_empty() => Ok(Self::List(items)),
            _ => at.refuse("expected text or a nonempty list of blocks"),
        }
    }

    fn iter(&self) -> impl Iterator<Item = (usize, Block<'n, 'a>)> {
        let (text, list) = match self {
            Self::Text(raw) => (Some(Block::Text(*raw)), &[][..]),
            Self::List(items) => (None, *items),
        };
        text.into_iter().chain(list.iter().map(Block::Node)).enumerate()
    }
}

impl<'n, 'a> Block<'n, 'a> {
    /// The block if it has this type.
    fn of_type(self, kind: &str, at: &At<'_>) -> Res<Option<&'n Node<'a>>> {
        match self {
            Self::Text(_) => Ok(None),
            Self::Node(node @ Node::Obj(..)) => Ok(node.at("type").is(kind).then_some(node)),
            Self::Node(_) => at.refuse("expected an object"),
        }
    }

    fn text(self, at: &At<'_>) -> Res<Raw<'a>> {
        if let Self::Text(raw) = self {
            return Ok(raw);
        }
        let Some(node) = self.of_type("text", at)? else {
            return at.refuse("expected a text block");
        };
        fields(node, at, &["text", "type"], &[])?;
        node.at("text").raw().map_or_else(|| at.refuse("expected text"), Ok)
    }
}

fn texts<'a>(content: &Node<'a>, at: &At<'_>) -> Res<Vec<Raw<'a>>> {
    Blocks::new(content, at)?.iter().map(|(i, block)| block.text(&At::Item(at, i))).collect()
}

/// Append JSON strings, byte for byte.
fn quoted(raw: Raw<'_>, out: &mut String) {
    out.push('"');
    out.push_str(raw.inner);
    out.push('"');
}

/// Keep block boundaries when there are several.
fn chat_content(texts: &[Raw<'_>], out: &mut String) {
    if let [only] = texts {
        return quoted(*only, out);
    }
    for (i, text) in texts.iter().enumerate() {
        out.push_str(if i == 0 { "[" } else { "," });
        out.push_str(r#"{"type":"text","text":"#);
        quoted(*text, out);
        out.push('}');
    }
    out.push(']');
}

/// An ID that Anthropic clients and models accept.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        && !id.contains("__thought__")
}

/// Chat's limit. Messages allows longer names.
pub(crate) fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn checked<'a>(node: &Node<'a>, valid: fn(&str) -> bool) -> Option<Cow<'a, str>> {
    node.raw()?.text().filter(|text| valid(text))
}

fn tool_id<'a>(node: &Node<'a>, at: &At<'_>) -> Res<Cow<'a, str>> {
    checked(node, valid_id).map_or_else(|| at.refuse("invalid tool use ID"), Ok)
}

fn tool_name<'a>(node: &Node<'a>, at: &At<'_>) -> Res<Cow<'a, str>> {
    let why = "Chat tool names are 1 to 64 letters, digits, underscores or hyphens";
    checked(node, valid_name).map_or_else(|| at.refuse(why), Ok)
}

fn flag(node: Option<&Node<'_>>, at: &At<'_>) -> Res<bool> {
    match node {
        None => Ok(false),
        Some(Node::Bool(value)) => Ok(*value),
        Some(_) => at.refuse("expected a boolean"),
    }
}

/// What Python's provider encoder writes. It has two number formats, and which one applies
/// depends on the size of the whole value.
fn encode_arguments(input: &Node<'_>) -> String {
    #[derive(Default)]
    struct Shape {
        entries: usize,
        depth: usize,
        /// A number that the two formats may print differently.
        odd: bool,
    }
    fn measure(node: &Node<'_>, depth: usize, shape: &mut Shape) {
        match node {
            Node::Num(text) if is_int(text) => {
                // Python tests for more than 64 bits.
                shape.odd |= text.trim_start_matches('-').parse::<u64>().is_err();
            }
            Node::Num(text) => {
                let value = text.parse::<f64>().unwrap_or_default().abs();
                shape.odd |= value != 0.0 && !(1e-4..1e16).contains(&value);
            }
            Node::Arr(items, _) => {
                shape.entries += items.len();
                shape.depth = shape.depth.max(depth);
                items.iter().for_each(|item| measure(item, depth + 1, shape));
            }
            Node::Obj(members, _) => {
                shape.entries += members.len();
                shape.depth = shape.depth.max(depth);
                members.iter().for_each(|(_, item)| measure(item, depth + 1, shape));
            }
            _ => {}
        }
    }
    let mut shape = Shape::default();
    measure(input, 1, &mut shape);
    let mut writer = Writer::new(false);
    if shape.odd && shape.entries <= 4096 && shape.depth < 255 {
        short_exponents(input, &mut writer);
    } else {
        writer.node(input);
    }
    writer.out
}

/// Like [`Writer::node`], with `1e16` and `0.00001` where `repr` gives `1e+16` and `1e-05`.
fn short_exponents(node: &Node<'_>, writer: &mut Writer) {
    match node {
        Node::Num(text) => {
            let text = number(text).unwrap_or_default();
            let Some((digits, exponent)) = text.split_once('e') else {
                return writer.out.push_str(&text);
            };
            if exponent == "-05" {
                let (sign, digits) =
                    digits.strip_prefix('-').map_or(("", digits), |digits| ("-", digits));
                writer.out.push_str(sign);
                writer.out.push_str("0.0000");
                writer.out.extend(digits.split('.'));
                return;
            }
            writer.out.push_str(digits);
            writer.out.push_str(if exponent.starts_with('-') { "e-" } else { "e" });
            writer.out.push_str(exponent.trim_start_matches(['+', '-', '0']));
        }
        Node::Arr(items, _) => {
            writer.out.push('[');
            for (i, item) in items.iter().enumerate() {
                writer.out.push_str(if i > 0 { "," } else { "" });
                short_exponents(item, writer);
            }
            writer.out.push(']');
        }
        Node::Obj(members, _) => {
            writer.out.push('{');
            for (i, (key, item)) in members.iter().enumerate() {
                writer.out.push_str(if i > 0 { "," } else { "" });
                writer.joined([*key]);
                writer.out.push(':');
                short_exponents(item, writer);
            }
            writer.out.push('}');
        }
        _ => writer.node(node),
    }
}

/// The Chat messages so far, and the tool calls they hold.
#[derive(Default)]
struct History<'a> {
    out: String,
    seen: HashSet<Cow<'a, str>>,
    pending: HashSet<Cow<'a, str>>,
}

impl<'a> History<'a> {
    fn open(&mut self, role: &str) {
        // Every message ends with a brace, so a bracket is the start of the list.
        let first = self.out.ends_with('[');
        self.out.push_str(if first { "{\"role\":\"" } else { ",{\"role\":\"" });
        self.out.push_str(role);
        self.out.push('"');
    }

    fn assistant(&mut self, content: &Node<'a>, at: &At<'_>) -> Res<()> {
        let (mut texts, mut calls) = (Vec::new(), String::new());
        for (i, block) in Blocks::new(content, at)?.iter() {
            let at = &At::Item(at, i);
            let Some(node) = block.of_type("tool_use", at)? else {
                if !calls.is_empty() {
                    return at.refuse("Chat cannot place content after a tool_use block");
                }
                texts.push(block.text(at)?);
                continue;
            };
            fields(node, at, &["id", "input", "name", "type"], &[])?;
            let id = tool_id(node.at("id"), at)?;
            if self.seen.contains(&id) {
                return at.refuse("duplicate tool use ID");
            }
            let input = node.at("input");
            if input.members().is_none() {
                return at.refuse("expected an input object");
            }
            let name = tool_name(node.at("name"), at)?;
            calls.push_str(if calls.is_empty() { "{\"id\":\"" } else { ",{\"id\":\"" });
            calls.push_str(&id);
            calls.push_str(r#"","type":"function","function":{"name":""#);
            calls.push_str(&name);
            calls.push_str(r#"","arguments":""#);
            escape(&encode_arguments(input), false, &mut calls);
            calls.push_str("\"}}");
            self.seen.insert(id.clone());
            self.pending.insert(id);
        }
        self.open("assistant");
        if !texts.is_empty() {
            self.out.push_str(",\"content\":");
            chat_content(&texts, &mut self.out);
        }
        if !calls.is_empty() {
            self.out.push_str(",\"tool_calls\":[");
            self.out.push_str(&calls);
            self.out.push(']');
        }
        self.out.push('}');
        Ok(())
    }

    /// Tool results become tool messages. Any text after them becomes a user message.
    fn user(&mut self, content: &Node<'a>, at: &At<'_>) -> Res<()> {
        let mut texts_after = Vec::new();
        for (i, block) in Blocks::new(content, at)?.iter() {
            let at = &At::Item(at, i);
            let Some(node) = block.of_type("tool_result", at)? else {
                if !self.pending.is_empty() {
                    let why = "every tool_use needs its tool_result before other content";
                    return at.refuse(why);
                }
                texts_after.push(block.text(at)?);
                continue;
            };
            fields(node, at, &["tool_use_id", "type"], &["content", "is_error"])?;
            let id = tool_id(node.at("tool_use_id"), at)?;
            if !self.pending.remove(&id) {
                return at.refuse("tool_result does not answer a pending tool_use");
            }
            let lines = match node.get("content") {
                None => Vec::new(),
                Some(Node::Arr(items, _)) if items.is_empty() => Vec::new(),
                Some(content) => texts(content, &At::Field(at, "content"))?,
            };
            let failed = flag(node.get("is_error"), &At::Field(at, "is_error"))?;
            self.open("tool");
            self.out.push_str(",\"tool_call_id\":\"");
            self.out.push_str(&id);
            self.out.push_str("\",\"content\":\"");
            if failed {
                escape(TOOL_ERROR_PREFIX, false, &mut self.out);
            }
            // Chat takes one string on every model, so separate blocks become lines.
            for (i, line) in lines.iter().enumerate() {
                self.out.push_str(if i > 0 { "\\n" } else { "" });
                self.out.push_str(line.inner);
            }
            self.out.push_str("\"}");
        }
        if !texts_after.is_empty() {
            self.open("user");
            self.out.push_str(",\"content\":");
            chat_content(&texts_after, &mut self.out);
            self.out.push('}');
        }
        Ok(())
    }

    /// Append the messages to `out`, which ends with the bracket or the system message.
    fn read(messages: &Node<'a>, out: String) -> Res<String> {
        let root = &At::Name("messages");
        let Some(messages) = messages.items().filter(|items| !items.is_empty()) else {
            return root.refuse("expected a nonempty list");
        };
        let mut history = Self { out, ..Self::default() };
        let mut user_last = false;
        for (i, message) in messages.iter().enumerate() {
            let at = &At::Item(root, i);
            fields(message, at, &["content", "role"], &[])?;
            let (role, content) = (message.at("role"), message.at("content"));
            user_last = role.is("user");
            if user_last {
                history.user(content, &At::Field(at, "content"))?;
            } else if role.is("assistant") {
                if !history.pending.is_empty() {
                    return at.refuse("earlier tool_use blocks have no tool_result");
                }
                history.assistant(content, &At::Field(at, "content"))?;
            } else {
                return at.refuse("role must be user or assistant");
            }
        }
        if !user_last {
            return At::Item(root, messages.len() - 1)
                .refuse("Chat cannot continue a final assistant message");
        }
        if !history.pending.is_empty() {
            return root.refuse("every tool_use needs a tool_result");
        }
        Ok(history.out)
    }
}

/// Append one Chat tool and return its name.
fn tool<'a>(tool: &Node<'a>, at: &At<'_>, out: &mut String) -> Res<Cow<'a, str>> {
    let kind = tool.at("type");
    if tool.members().is_some() && !kind.is_null() && !kind.is("custom") {
        return at.refuse("only custom tools are supported");
    }
    fields(tool, at, &["input_schema", "name"], &["description", "strict", "type"])?;
    let schema = tool.at("input_schema");
    if !schema.at("type").is("object") {
        return at.refuse("input_schema must have type object");
    }
    let properties = schema.get("properties");
    if properties.is_some_and(|p| p.members().is_none()) {
        return at.refuse("input_schema.properties must be an object");
    }
    let name = tool_name(tool.at("name"), at)?;
    let description = tool.get("description");
    if description.is_some_and(|d| d.raw().is_none()) {
        return at.refuse("description must be text");
    }
    let strict = match tool.get("strict") {
        None => None,
        strict => Some(flag(strict, &At::Field(at, "strict"))?),
    };
    // OpenAI's strict mode has no optional properties. Nested rules are the provider's.
    if strict == Some(true) && !all_required(schema, properties) {
        let why =
            "strict Chat tools require additionalProperties false and every property required";
        return at.refuse(why);
    }

    out.push_str(r#"{"type":"function","function":{"name":""#);
    out.push_str(&name);
    // An omitted map means the same in JSON Schema, but OpenAI expects it.
    out.push_str(r#"","parameters":{"properties":"#);
    out.push_str(properties.map_or("{}", source));
    for (key, value) in schema.members().unwrap_or_default() {
        if !key.is("properties") {
            out.push(',');
            quoted(*key, out);
            out.push(':');
            out.push_str(source(value));
            if let Node::Str(raw) = value {
                quoted(*raw, out);
            }
        }
    }
    out.push('}');
    if let Some(raw) = description.and_then(Node::raw) {
        out.push_str(",\"description\":");
        quoted(raw, out);
    }
    if let Some(strict) = strict {
        out.push_str(if strict { ",\"strict\":true" } else { ",\"strict\":false" });
    }
    out.push_str("}}");
    Ok(name)
}

/// The source text of a value, except for strings, whose quotes are not kept.
pub(crate) fn source<'a>(node: &Node<'a>) -> &'a str {
    match node {
        Node::Null => "null",
        Node::Bool(true) => "true",
        Node::Bool(false) => "false",
        Node::Num(text) | Node::Arr(_, text) | Node::Obj(_, text) => text,
        Node::Str(_) => "",
    }
}

fn all_required(schema: &Node<'_>, properties: Option<&Node<'_>>) -> bool {
    let mut names = HashSet::new();
    match schema.get("required") {
        None => {}
        Some(Node::Arr(items, _)) => {
            for item in items {
                let Some(name) = item.raw().and_then(Raw::text) else { return false };
                names.insert(name);
            }
        }
        Some(_) => return false,
    }
    let properties = properties.and_then(Node::members).unwrap_or_default();
    matches!(schema.get("additionalProperties"), Some(Node::Bool(false)))
        && properties.iter().all(|(key, _)| key.text().is_some_and(|key| names.contains(&key)))
}

/// Append `tools`, `tool_choice` and `parallel_tool_calls`, each with a comma before it.
fn tools(body: &Node<'_>, out: &mut String) -> Res<()> {
    let root = &At::Name("tools");
    let list = match body.get("tools") {
        None => &[],
        Some(Node::Arr(items, _)) => &**items,
        Some(_) => return root.refuse("expected a list"),
    };
    let mut names = HashSet::new();
    let mut repeated = false;
    for (i, item) in list.iter().enumerate() {
        out.push_str(if i == 0 { ",\"tools\":[" } else { "," });
        repeated |= !names.insert(tool(item, &At::Item(root, i), out)?);
    }
    if repeated {
        return root.refuse("duplicate tool name");
    }
    if !list.is_empty() {
        out.push(']');
    }
    let Some(choice) = body.get("tool_choice") else { return Ok(()) };
    let at = &At::Name("tool_choice");
    if list.is_empty() {
        return at.refuse("requires tools");
    }
    if choice.members().is_none() {
        return at.refuse("expected an object");
    }
    let kind = choice.at("type").raw().and_then(Raw::text).unwrap_or_default();
    let parallel = &["disable_parallel_tool_use"][..];
    match &*kind {
        "auto" | "any" => fields(choice, at, &["type"], parallel)?,
        "none" => fields(choice, at, &["type"], &[])?,
        "tool" => fields(choice, at, &["name", "type"], parallel)?,
        _ => return at.refuse("unsupported type"),
    }
    match &*kind {
        "tool" => {
            let name = tool_name(choice.at("name"), at)?;
            if !names.contains(&name) {
                return at.refuse("names an undeclared tool");
            }
            out.push_str(r#","tool_choice":{"type":"function","function":{"name":""#);
            out.push_str(&name);
            out.push_str("\"}}");
        }
        "any" => out.push_str(",\"tool_choice\":\"required\""),
        "none" => out.push_str(",\"tool_choice\":\"none\""),
        // Auto is Chat's default. Some builders refuse it when explicit.
        _ => {}
    }
    if flag(choice.get("disable_parallel_tool_use"), at)? {
        out.push_str(",\"parallel_tool_calls\":false");
    }
    Ok(())
}

/// Python's `str.strip()` leaves nothing.
fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `size` is the length of the request, a good guess for the result.
fn convert(body: &Node<'_>, size: usize) -> Res<(String, bool)> {
    let sampling = ["temperature", "top_p"];
    fields(
        body,
        &At::Name("request"),
        &["max_tokens", "messages", "model"],
        &["system", "stream", "temperature", "top_p", "tools", "tool_choice"],
    )?;
    let Some(model) = body.at("model").raw().filter(|m| m.text().is_some_and(|m| !blank(&m)))
    else {
        return At::Name("model").refuse("expected a model");
    };
    let Some(limit) = body.at("max_tokens").int().filter(|n| !n.starts_with(['-', '0'])) else {
        return At::Name("max_tokens").refuse("expected a positive integer");
    };

    let mut out = String::with_capacity(size + size / 16 + 256);
    out.push_str("{\"model\":");
    quoted(model, &mut out);
    out.push_str(",\"messages\":[");
    let system = match body.get("system") {
        None => None,
        Some(Node::Arr(items, _)) if items.is_empty() => None,
        Some(system) => Some(texts(system, &At::Name("system"))),
    };
    if let Some(Ok(texts)) = &system {
        out.push_str(r#"{"role":"system","content":"#);
        chat_content(texts, &mut out);
        out.push('}');
    }
    // Python looks at the messages first, so their errors come before the system text's.
    let mut out = History::read(body.at("messages"), out)?;
    system.transpose()?;
    out.push_str("],\"max_completion_tokens\":");
    out.push_str(limit);
    let stream = flag(body.get("stream"), &At::Name("stream"))?;
    if stream {
        out.push_str(",\"stream\":true");
    }
    for name in sampling {
        let Some(value) = body.get(name) else { continue };
        match value {
            Node::Num(text) if text.parse().is_ok_and(|v: f64| (0.0..=1.0).contains(&v)) => {
                out.push_str(&format!(",\"{name}\":{text}"));
            }
            _ => return At::Name(name).refuse("expected a number from 0 to 1"),
        }
    }
    tools(body, &mut out)?;
    out.push('}');
    Ok((out, stream))
}

/// The Chat request for a Messages request. `model` stays the public alias.
///
/// Give the result to the Chat translator of the target, then compare what that one built with
/// [`require_preserved`]. Show errors with [`messages_error`](crate::messages_error).
pub fn messages_to_chat(request: &ApiRequest) -> Result<ApiRequest, GatewayError> {
    let text = std::str::from_utf8(request.text.bytes()).unwrap_or_default();
    // It passed the same rules before. A failure here would be a bug, not bad input.
    let body = Node::parse(text, mode_of(&request.text))
        .map_err(|_| GatewayError::request("Expected unambiguous Messages JSON"))?;
    let (chat, stream) = convert(&body, text.len())?;
    let text = JsonText::client(chat.into())
        .map_err(|_| GatewayError::request("Messages request could not be converted"))?;
    Ok(ApiRequest {
        op: Operation::Chat,
        alias: request.alias.clone(),
        stream,
        text,
        upload: None,
        headers: Vec::new(),
    })
}

/// Members that may differ: the model's name, and options that a gateway adds to streams.
fn may_differ(key: &str) -> bool {
    key == "model" || key == "stream_options"
}

/// Whether both have the same members with the same text. That is common, and cheap to see.
fn same_bytes(chat: &JsonText, sent: &JsonText) -> bool {
    let within = |a: &JsonText, b: &JsonText| {
        a.members().filter(|(key, _)| !may_differ(key)).all(|(key, span)| {
            b.member(key).is_some_and(|other| a.bytes().get(span) == b.bytes().get(other))
        })
    };
    !sent.ambiguous() && within(chat, sent) && within(sent, chat)
}

/// The body that goes out, without the large values of `chat` that are in it untouched.
///
/// A translator that splices sends slices of the text it was given. A value inside such a slice
/// is the value the client asked for, and nobody has to read it to know that.
struct Outline {
    text: String,
    /// Where a value was left out, and the place of its member in `chat`.
    kept: Vec<(usize, usize)>,
}

impl Outline {
    /// `None` if a part isn't UTF-8.
    fn new(chat: &JsonText, parts: &[&[u8]]) -> Option<Self> {
        /// Shorter values are read again.
        const LARGE: usize = 256;
        let source = chat.bytes();
        let start = source.as_ptr().addr();
        let mut spans: Vec<_> = chat.members().map(|(_, span)| span).enumerate().collect();
        spans.retain(|(_, span)| span.len() >= LARGE);
        let mut out = Self { text: String::new(), kept: Vec::new() };
        for part in parts {
            // Where the part lies in the client's text, if it does.
            let from = part.as_ptr().addr().checked_sub(start);
            let from = from
                .filter(|from| from.checked_add(part.len()).is_some_and(|end| end <= source.len()));
            let mut done = 0;
            for (member, span) in &spans {
                let inside = from.and_then(|from| {
                    Some(span.start.checked_sub(from)?..span.end.checked_sub(from)?)
                });
                let Some(inside) = inside.filter(|i| i.start >= done && i.end <= part.len()) else {
                    continue;
                };
                out.text.push_str(std::str::from_utf8(part.get(done..inside.start)?).ok()?);
                out.kept.push((out.text.len(), *member));
                out.text.push_str("\"\"");
                done = inside.end;
            }
            out.text.push_str(std::str::from_utf8(part.get(done..)?).ok()?);
        }
        Some(out)
    }

    /// The member of `chat` that `value`, a part of this text, stands for.
    fn member(&self, value: &Node<'_>) -> Option<usize> {
        let inside = value.raw()?.inner.as_ptr().addr();
        let at = inside.checked_sub(self.text.as_ptr().addr())?.checked_sub(1)?;
        self.kept.iter().find(|(place, _)| *place == at).map(|(_, member)| *member)
    }
}

/// Refuse if a Chat translator changed the converted request for its model.
///
/// Translators follow the reference client, which quietly drops options, moves system text into a
/// user turn and edits some tool schemas. Call this before anything is held.
///
/// `chat` must be the text the translator got, not a copy. For a spliced body the check is then
/// almost free.
pub fn require_preserved(chat: &JsonText, upstream: &Body) -> Result<(), GatewayError> {
    if let Body::Owned(sent) = upstream
        && let Ok(sent) = JsonText::provider(sent.clone())
        && same_bytes(chat, &sent)
    {
        return Ok(());
    }
    let outline = Outline::new(chat, &upstream.parts());
    let parse = |text| Node::parse(text, Mode::Python).ok();
    let Some((outline, sent)) = outline.as_ref().and_then(|o| Some((o, parse(&o.text)?))) else {
        return At::Name("request").refuse("the selected model needs a request that isn't JSON");
    };
    let members: Vec<_> = chat.members().collect();
    let mut keys: Vec<Cow<'_, str>> = members.iter().map(|(key, _)| (*key).into()).collect();
    keys.extend(sent.members().unwrap_or_default().iter().filter_map(|(key, _)| key.text()));
    keys.sort_unstable();
    keys.dedup();
    for key in keys {
        if may_differ(&key) {
            continue;
        }
        let place = members.iter().position(|(name, _)| *name == key);
        let asked = place.and_then(|i| chat.bytes().get(members.get(i)?.1.clone()));
        let asked = asked.unwrap_or(b"null");
        let sent = sent.at(&key);
        let same = match outline.member(sent) {
            // The same bytes, under the same name or another.
            Some(member) => Some(member) == place,
            // Most translators pass a value on as it was. Then there is nothing to parse.
            None => {
                matches!(sent, Node::Arr(_, text) | Node::Obj(_, text) if text.as_bytes() == asked)
            }
        };
        let equal = || parse(std::str::from_utf8(asked).ok()?).map(|asked| asked.equals(sent));
        if !same && (outline.member(sent).is_some() || equal() != Some(true)) {
            let safe = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-');
            let known = (1..=64).contains(&key.len()) && key.bytes().all(safe);
            return At::Name(if known { &key } else { "unrecognized" })
                .refuse("the selected model cannot honor this without changing it");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn arguments(text: &str) -> String {
        encode_arguments(&Node::parse(text, Mode::Strict).unwrap())
    }

    fn run(body: &str) -> Result<String, String> {
        let request = ApiRequest {
            op: Operation::Messages,
            alias: "a".into(),
            stream: false,
            text: JsonText::client(body.to_owned().into()).unwrap(),
            upload: None,
            headers: Vec::new(),
        };
        let chat = messages_to_chat(&request).map_err(|e| e.message)?;
        Ok(String::from_utf8(chat.text.bytes().to_vec()).unwrap())
    }

    #[test]
    fn a_whole_request() {
        let body = r#"{"model":"a","max_tokens":9,"system":"be\u0020kind","stream":true,"top_p":1e0,
            "messages":[{"role":"user","content":"hi"},
              {"role":"assistant","content":[{"type":"text","text":"ok"},
                {"type":"tool_use","id":"t1","name":"look","input":{"q":"\u00e9\/","n":1e16}}]},
              {"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,
                "content":[{"type":"text","text":"a"},{"type":"text","text":"b"}]},
                {"type":"text","text":"go"}]}],
            "tools":[{"name":"look","input_schema":{"type":"object"}}],
            "tool_choice":{"type":"any","disable_parallel_tool_use":true},"metadata":{}}"#;
        assert_eq!(
            run(body).unwrap(),
            concat!(
                r#"{"model":"a","messages":[{"role":"system","content":"be\u0020kind"},"#,
                r#"{"role":"user","content":"hi"},{"role":"assistant","content":"ok","#,
                r#""tool_calls":[{"id":"t1","type":"function","function":{"name":"look","#,
                r#""arguments":"{\"q\":\"é/\",\"n\":1e16}"}}]},"#,
                r#"{"role":"tool","tool_call_id":"t1","#,
                r#""content":"[tool_result is_error=true]\na\nb"},{"role":"user","content":"go"}],"#,
                r#""max_completion_tokens":9,"stream":true,"top_p":1e0,"tools":[{"type":"function","#,
                r#""function":{"name":"look","parameters":{"properties":{},"type":"object"}}}],"#,
                r#""tool_choice":"required","parallel_tool_calls":false}"#,
            )
        );
    }

    #[test]
    fn a_refusal_never_repeats_an_unknown_key() {
        let body = |field: &str| {
            format!(
                r#"{{"model":"a","max_tokens":1,"messages":[{{"role":"user","content":"x"}}],{field}}}"#
            )
        };
        for (field, message) in [
            (r#""sk-secret":1"#, "request: unsupported field or value"),
            (r#""top_k":1"#, "request.top_k: unsupported field or value"),
            (r#""stop_sequences":["x"]"#, "request.stop_sequences: unsupported field or value"),
        ] {
            assert_eq!(run(&body(field)).unwrap_err(), format!("Messages to Chat: {message}"));
        }
    }

    #[test]
    fn numbers_print_like_the_provider_encoder() {
        let text = r#"{"a":[1e16,-1e-5,9.9e-5,1.5e-7,1e22,0.1,-0,1e2]}"#;
        assert_eq!(arguments(text), r#"{"a":[1e16,-0.00001,0.000099,1.5e-7,1e22,0.1,0,100.0]}"#);
        let long = format!(r#"{{"a":[{}1e16]}}"#, "0,".repeat(4095));
        assert!(arguments(&long).ends_with(",1e+16]}"));
        let long = format!(r#"{{"a":[{}1e16]}}"#, "0,".repeat(4094));
        assert!(arguments(&long).ends_with(",1e16]}"));
    }

    #[test]
    fn a_changed_option_is_refused_by_name() {
        let chat = JsonText::client(r#"{"model":"a","top_p":1,"x":null}"#.into()).unwrap();
        let sent = |text: &'static str| Body::Owned(text.into());
        assert!(require_preserved(&chat, &sent(r#"{"top_p":1.0,"stream_options":{}}"#)).is_ok());
        for (body, name) in
            [(r#"{"model":"b"}"#, "top_p"), (r#"{"top_p":1,"é":1}"#, "unrecognized")]
        {
            let error = require_preserved(&chat, &sent(body)).unwrap_err();
            assert!(error.message.starts_with(&format!("Messages to Chat: {name}: ")));
        }
    }

    /// Every way a spliced body can differ, with a value that is large enough to be left out.
    #[test]
    fn a_spliced_body_is_judged_like_a_copy_of_it() {
        let long = r#"a \"b\" "#.repeat(60);
        let text = format!(
            r#"{{"model":"a","messages":[{{"role":"user","content":"{long}"}}],"user":"{long}","x":""}}"#
        );
        let chat = JsonText::client(text.clone().into()).unwrap();
        let at = |part: &str| text.find(part).unwrap();
        let end = text.len() - 1;
        let key =
            |name: &str| at(&format!("\"{name}\":"))..at(&format!("\"{name}\":")) + name.len() + 2;
        let content = at("\"content\"") + 12;
        type Edit<'a> = (std::ops::Range<usize>, &'a str);
        let cases: [(&[Edit<'_>], bool); 9] = [
            (&[(chat.member("model").unwrap(), "\"b\"")], true),
            (&[(end..end, ",\"stream_options\":{\"include_usage\":true}")], true),
            (&[(end..end, ",\"y\":1")], false),
            (&[(end..end, ",\"messages\":[]")], false),
            (&[(content..content + 1, "")], false),
            (&[(chat.member("user").unwrap(), "\"\"")], false),
            // The values stay, but their names are exchanged.
            (&[(key("messages"), "\"user\""), (key("user"), "\"messages\"")], false),
            (&[(key("user"), "\"x\""), (key("x"), "\"user\"")], false),
            (&[(content..content + 1, "a"), (content + 9..content + 9, " ")], false),
        ];
        for (edits, fine) in cases {
            let mut splice = gw_types::Splice::new(chat.bytes().clone());
            for (span, with) in edits {
                splice.replace(span.clone(), bytes::Bytes::from(with.to_string()));
            }
            let copy = Body::Owned(splice.to_bytes());
            let spliced = require_preserved(&chat, &Body::Spliced(splice)).map_err(|e| e.message);
            assert_eq!(spliced.is_ok(), fine, "{edits:?}");
            assert_eq!(spliced, require_preserved(&chat, &copy).map_err(|e| e.message));
        }
    }
}
