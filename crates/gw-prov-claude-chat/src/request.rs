//! Chat requests as Messages requests.
//!
//! Every function returns `None` where Python refuses. The caller has one message for all of
//! them, so nothing here can leak a prompt.

use crate::json::{self, Kind, Node, Str, comma, quote};
use crate::text::{base64_start, is_call_id, is_name, is_public_url};
use std::collections::HashSet;

const FIELDS: [&str; 12] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "n",
    "temperature",
    "top_p",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "tools",
    "tool_choice",
];
const PARALLEL: &str = "parallel_tool_calls";
const FORMAT: &str = "response_format";
const MAX_ATTACHMENT: usize = 10 * 1024 * 1024;

/// Where a request goes decides what it may hold.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Host<'a> {
    /// Anthropic's own API: also images, PDFs, strict tools and output schemas.
    Anthropic {
        /// The model takes schemas.
        schemas: bool,
        model: &'a str,
    },
    /// Text and plain tools.
    Vertex,
}

/// The parts of a request that are in place once its messages have been read.
#[derive(Default)]
struct History {
    /// Elements of `messages`, the last one still open.
    messages: Vec<u8>,
    role: Option<&'static str>,
    /// Elements of `system`.
    system: Vec<u8>,
    /// Calls without a result, as ID and name.
    pending: Vec<(String, String)>,
}

/// A translated request.
pub(crate) struct Translated {
    pub body: Vec<u8>,
    /// It holds an output schema, which needs a beta header.
    pub schema: bool,
}

/// Build the body of a Messages request. `limit` is used if the client gave none.
pub(crate) fn translate(
    body: &Node<'_>,
    host: Host<'_>,
    limit: u64,
    size: usize,
) -> Option<Translated> {
    let direct = host != Host::Vertex;
    let known = |name: &Str<'_>| {
        FIELDS.iter().any(|field| name.is(field)) || name.is(PARALLEL) || direct && name.is(FORMAT)
    };
    if !body.object()?.iter().all(|(name, _)| known(name)) || body.get("model")?.str()?.blank() {
        return None;
    }
    if body.get("n").is_some_and(|n| n.int() != Some("1")) {
        return None;
    }
    let stream = body.get("stream").map_or(Some(false), Node::bool)?;
    if let Some(options) = body.get("stream_options") {
        let usage = options.get("include_usage").map_or(Some(true), Node::bool);
        if !stream || !options.has_within(&["include_usage"]) || usage.is_none() {
            return None;
        }
    }

    let mut out = Vec::with_capacity(size + size / 8 + 512);
    out.push(b'{');
    if let Host::Anthropic { model, .. } = host {
        out.extend_from_slice(b"\"model\":");
        quote(model, &mut out);
        out.push(b',');
    }
    let mut history = History { messages: out, ..History::default() };
    history.messages.extend_from_slice(b"\"messages\":[");
    for message in body.get("messages")?.array()? {
        history.message(message, direct)?;
    }
    if history.role.is_none() || !history.pending.is_empty() {
        return None;
    }
    let History { messages: mut out, system, .. } = history;
    out.extend_from_slice(b"]}],\"max_tokens\":");
    match (body.get("max_tokens"), body.get("max_completion_tokens")) {
        (Some(_), Some(_)) => return None,
        (None, None) => out.extend_from_slice(limit.to_string().as_bytes()),
        (Some(limit), None) | (None, Some(limit)) => {
            out.extend_from_slice(positive(limit)?.as_bytes());
        }
    }
    if stream {
        out.extend_from_slice(b",\"stream\":true");
    }
    // The transform for Vertex moves the system text to the end.
    let write_system = |out: &mut Vec<u8>| {
        if !system.is_empty() {
            out.extend_from_slice(b",\"system\":[");
            out.extend_from_slice(&system);
            out.push(b']');
        }
    };
    if direct {
        write_system(&mut out);
    }
    if ["tools", "tool_choice", PARALLEL].iter().any(|name| body.get(name).is_some()) {
        tools(body, host, &mut out)?;
    }
    for field in ["temperature", "top_p"] {
        if let Some(value) = body.get(field) {
            if !value.number().is_some_and(|n| (0.0..=1.0).contains(&n)) {
                return None;
            }
            out.extend_from_slice(format!(",\"{field}\":").as_bytes());
            value.write(&mut out);
        }
    }
    if let Some(stop) = body.get("stop") {
        stop_sequences(stop, &mut out)?;
    }
    let mut schema = false;
    if let Some(format) = body.get(FORMAT) {
        schema = output_format(format, host, &mut out)?;
    }
    if !direct {
        write_system(&mut out);
        out.extend_from_slice(b",\"anthropic_version\":\"vertex-2023-10-16\"");
    }
    out.push(b'}');
    Some(Translated { body: out, schema })
}

/// Digits of an integer above zero.
pub(crate) fn positive<'a>(value: &Node<'a>) -> Option<&'a str> {
    value.int().filter(|n| *n != "0" && !n.starts_with('-'))
}

fn stop_sequences(stop: &Node<'_>, out: &mut Vec<u8>) -> Option<()> {
    let one = std::slice::from_ref(stop);
    let stops = if stop.str().is_some() { one } else { stop.array()? };
    let usable = |s: &Node<'_>| s.str().is_some_and(|s| !s.blank());
    if stops.is_empty() || stops.len() > 4 || !stops.iter().all(usable) {
        return None;
    }
    out.extend_from_slice(b",\"stop_sequences\":[");
    for (i, stop) in stops.iter().enumerate() {
        comma(i, out);
        stop.write(out);
    }
    out.push(b']');
    Some(())
}

/// Writes `output_config` for a strict JSON schema. False for plain text, which needs nothing.
fn output_format(format: &Node<'_>, host: Host<'_>, out: &mut Vec<u8>) -> Option<bool> {
    let kind = format.get("type")?;
    if format.has_only(&["type"]) && kind.is("text") {
        return Some(false);
    }
    let spec = format.get("json_schema")?;
    let schema = spec.get("schema")?;
    let good = host.takes_schemas()
        && format.has_only(&["type", "json_schema"])
        && kind.is("json_schema")
        && spec.has_only(&["name", "strict", "schema"])
        && spec.get("strict")?.bool() == Some(true)
        && is_name(&spec.get("name")?.str()?.text())
        && is_closed(schema);
    if !good {
        return None;
    }
    out.extend_from_slice(b",\"output_config\":{\"format\":{\"type\":\"json_schema\",\"schema\":");
    schema.write(out);
    out.extend_from_slice(b"}}");
    Some(true)
}

fn is_closed(schema: &Node<'_>) -> bool {
    schema.get("type").is_some_and(|t| t.is("object"))
        && schema.get("additionalProperties").and_then(Node::bool) == Some(false)
}

impl Host<'_> {
    fn takes_schemas(self) -> bool {
        matches!(self, Host::Anthropic { schemas: true, .. })
    }
}

fn tools(body: &Node<'_>, host: Host<'_>, out: &mut Vec<u8>) -> Option<()> {
    let tools = body.get("tools")?.array().filter(|tools| !tools.is_empty())?;
    let mut names = HashSet::new();
    out.extend_from_slice(b",\"tools\":[");
    for (i, tool) in tools.iter().enumerate() {
        comma(i, out);
        names.insert(tool_spec(tool, host, out)?).then_some(())?;
    }
    out.push(b']');

    let (choice, parallel) = (body.get("tool_choice"), body.get(PARALLEL));
    if choice.is_none() && parallel.is_none() {
        return Some(());
    }
    // Two spellings of "required" that only the direct route takes.
    let required = |c: &Node<'_>| {
        host != Host::Vertex
            && c.has_only(&["type"])
            && c.get("type").is_some_and(|t| t.is("required") || t.is("any"))
    };
    let mut none = false;
    out.extend_from_slice(b",\"tool_choice\":{\"type\":");
    match choice {
        None => quote("auto", out),
        Some(c) if c.is("auto") => quote("auto", out),
        Some(c) if c.is("none") => {
            none = true;
            quote("none", out);
        }
        Some(c) if c.is("required") || required(c) => quote("any", out),
        Some(c) => {
            let name = named_choice(c)?;
            if !names.contains(&*name.text()) {
                return None;
            }
            out.extend_from_slice(b"\"tool\",\"name\":");
            name.write(out);
        }
    }
    if let Some(parallel) = parallel {
        let parallel = parallel.bool()?;
        if !none {
            out.extend_from_slice(b",\"disable_parallel_tool_use\":");
            out.extend_from_slice(if parallel { b"false" } else { b"true" });
        }
    }
    out.push(b'}');
    Some(())
}

/// The name in `{"type": "function", "function": {"name": ...}}`.
pub(crate) fn named_choice<'n, 'a>(choice: &'n Node<'a>) -> Option<&'n Str<'a>> {
    let function = choice.get("function")?;
    (choice.has_only(&["type", "function"])
        && choice.get("type")?.is("function")
        && function.has_only(&["name"]))
    .then(|| function.get("name")?.str())?
}

/// Writes one tool and returns its name.
fn tool_spec(tool: &Node<'_>, host: Host<'_>, out: &mut Vec<u8>) -> Option<String> {
    let function = tool.get("function")?;
    let strict = function.get("strict");
    if !tool.has_only(&["type", "function"])
        || !tool.get("type")?.is("function")
        || !function.has_within(&["name", "parameters", "description", "strict"])
        || host == Host::Vertex && strict.is_some()
    {
        return None;
    }
    let source = function.get("name")?.str()?;
    let name = source.text();
    if !is_name(&name) {
        return None;
    }
    out.extend_from_slice(b"{\"type\":\"custom\",\"name\":");
    source.write(out);
    out.extend_from_slice(b",\"input_schema\":");
    let schema = function.get("parameters");
    match schema {
        None => out.extend_from_slice(b"{\"type\":\"object\",\"properties\":{}}"),
        Some(schema) => {
            let properties = schema.get("properties");
            if !schema.get("type")?.is("object") || properties.is_some_and(|p| p.object().is_none())
            {
                return None;
            }
            schema.write(out);
        }
    }
    if let Some(description) = function.get("description") {
        out.extend_from_slice(b",\"description\":");
        description.str()?.write(out);
    }
    if strict.is_some_and(|s| !s.is_null()) && strict?.bool()? {
        if !host.takes_schemas() || !schema.is_some_and(is_closed) {
            return None;
        }
        out.extend_from_slice(b",\"strict\":true");
    }
    out.push(b'}');
    Some(name.into_owned())
}

impl History {
    fn message(&mut self, message: &Node<'_>, direct: bool) -> Option<()> {
        let role = message.get("role")?.str()?.text();
        if role == "tool" {
            return self.tool_result(message, direct);
        }
        if !self.pending.is_empty() {
            return None;
        }
        let content = message.get("content");
        let role = match &*role {
            "system" | "developer" => {
                if self.role.is_some() || !message.has_only(&["role", "content"]) {
                    return None;
                }
                return self.system_text(content?, direct);
            }
            "user" => "user",
            // A conversation can't begin with a reply.
            "assistant" if self.role.is_some() => "assistant",
            _ => return None,
        };
        let Some(calls) = message.get("tool_calls") else {
            if !message.has_only(&["role", "content"]) {
                return None;
            }
            return self.content(role, content?, direct && role == "user");
        };
        if role != "assistant" || !message.has_within(&["role", "content", "tool_calls"]) {
            return None;
        }
        if let Some(content) = content.filter(|c| !c.is_null() && !c.is("")) {
            self.content(role, content, false)?;
        }
        for call in calls.array().filter(|calls| !calls.is_empty())? {
            self.block(role);
            self.tool_use(call)?;
        }
        Some(())
    }

    /// Get ready for one more content block: in the open message if it has the same role.
    fn block(&mut self, role: &'static str) {
        let out = &mut self.messages;
        if self.role == Some(role) {
            out.push(b',');
            return;
        }
        if self.role.is_some() {
            out.extend_from_slice(b"]},");
        }
        out.extend_from_slice(b"{\"role\":\"");
        out.extend_from_slice(role.as_bytes());
        out.extend_from_slice(b"\",\"content\":[");
        self.role = Some(role);
    }

    fn content(&mut self, role: &'static str, content: &Node<'_>, media: bool) -> Option<()> {
        for part in parts(content)? {
            self.block(role);
            content_block(part, media, media, &mut self.messages)?;
        }
        Some(())
    }

    fn system_text(&mut self, content: &Node<'_>, direct: bool) -> Option<()> {
        for part in parts(content)? {
            let before = self.system.len();
            comma(before, &mut self.system);
            let text = content_block(part, false, false, &mut self.system)?;
            // A billing marker of Claude Code, which Vertex must not see.
            if !direct && text.is_some_and(|t| t.starts_with("x-anthropic-billing-header:")) {
                self.system.truncate(before);
            }
        }
        Some(())
    }

    fn tool_result(&mut self, message: &Node<'_>, direct: bool) -> Option<()> {
        let source = message.get("tool_call_id")?.str()?;
        let id = source.text();
        let at = self.pending.iter().position(|(pending, _)| *pending == *id)?;
        let (_, name) = self.pending.remove(at);
        let named = message.get("name");
        let only: &[&str] = &["role", "content", "tool_call_id", "name"];
        let only = only.get(..only.len() - usize::from(named.is_none()))?;
        if !message.has_only(only) || named.is_some_and(|n| !direct || !n.is(&name)) {
            return None;
        }
        self.block("user");
        let out = &mut self.messages;
        out.extend_from_slice(b"{\"type\":\"tool_result\",\"tool_use_id\":");
        source.write(out);
        out.extend_from_slice(b",\"content\":");
        let content = message.get("content")?;
        if let Some(text) = content.str() {
            text.write(out);
        } else {
            // The transform for Vertex takes only plain text results.
            let items = parts(content).filter(|_| direct)?;
            out.push(b'[');
            for (i, part) in items.iter().enumerate() {
                comma(i, out);
                content_block(part, true, false, out)?;
            }
            out.push(b']');
        }
        out.push(b'}');
        Some(())
    }

    fn tool_use(&mut self, call: &Node<'_>) -> Option<()> {
        let function = call.get("function")?;
        if !call.has_only(&["type", "id", "function"])
            || !call.get("type")?.is("function")
            || !function.has_only(&["name", "arguments"])
        {
            return None;
        }
        let (id, name) = (call.get("id")?.str()?, function.get("name")?.str()?);
        let (id_text, name_text) = (id.text(), name.text());
        let known = self.pending.iter().any(|(pending, _)| *pending == *id_text);
        if !is_call_id(&id_text) || known || !is_name(&name_text) {
            return None;
        }
        let out = &mut self.messages;
        out.extend_from_slice(b"{\"type\":\"tool_use\",\"id\":");
        id.write(out);
        out.extend_from_slice(b",\"name\":");
        name.write(out);
        out.extend_from_slice(b",\"input\":");
        let arguments = function.get("arguments")?.str()?.text();
        let arguments = json::parse(&arguments)?;
        if arguments.root.object().is_none() || !arguments.encodable() {
            return None;
        }
        arguments.root.write(out);
        out.push(b'}');
        self.pending.push((id_text.into_owned(), name_text.into_owned()));
        Some(())
    }
}

/// The parts of a content value. A string is its own only part.
fn parts<'n, 'a>(content: &'n Node<'a>) -> Option<&'n [Node<'a>]> {
    match &content.kind {
        Kind::Str(_) => Some(std::slice::from_ref(content)),
        Kind::Array(items) if !items.is_empty() && items.iter().all(|i| i.str().is_none()) => {
            Some(items)
        }
        _ => None,
    }
}

/// Writes one part as a content block. Returns the text of a text block.
fn content_block<'n, 'a>(
    part: &'n Node<'a>,
    images: bool,
    documents: bool,
    out: &mut Vec<u8>,
) -> Option<Option<&'n Str<'a>>> {
    if let Some(text) = part.str() {
        if text.blank() {
            return None;
        }
        out.extend_from_slice(b"{\"type\":\"text\",\"text\":");
        text.write(out);
        out.push(b'}');
        return Some(Some(text));
    }
    let kind = part.get("type")?;
    if images && kind.is("image_url") {
        return image(part, out).map(|()| None);
    }
    if documents && kind.is("file") {
        return pdf(part, out).map(|()| None);
    }
    let text = part.get("text")?.str()?;
    if !part.has_only(&["type", "text"]) || !kind.is("text") || text.blank() {
        return None;
    }
    part.write(out);
    Some(Some(text))
}

fn source(kind: &str, media_type: &str, data: &str, out: &mut Vec<u8>) {
    out.extend_from_slice(b"{\"type\":\"");
    out.extend_from_slice(kind.as_bytes());
    out.extend_from_slice(b"\",\"source\":{\"type\":\"base64\",\"media_type\":\"");
    out.extend_from_slice(media_type.as_bytes());
    // The base64 alphabet needs no escapes.
    out.extend_from_slice(b"\",\"data\":\"");
    out.extend_from_slice(data.as_bytes());
    out.extend_from_slice(b"\"}}");
}

/// An inline document of the user. Its file name goes no further.
fn pdf(part: &Node<'_>, out: &mut Vec<u8>) -> Option<()> {
    let file = part.get("file")?;
    if !part.has_only(&["type", "file"]) || !file.has_within(&["filename", "file_data"]) {
        return None;
    }
    if let Some(name) = file.get("filename")
        && name.str()?.blank()
    {
        return None;
    }
    let url = file.get("file_data")?.str()?.text();
    let data = url.strip_prefix("data:application/pdf;base64,")?;
    if data.len() > MAX_ATTACHMENT || !base64_start(data)?.starts_with(b"%PDF-") {
        return None;
    }
    source("document", "application/pdf", data, out);
    Some(())
}

/// An image. Anthropic fetches HTTPS URLs, never the gateway.
fn image(part: &Node<'_>, out: &mut Vec<u8>) -> Option<()> {
    let image = part.get("image_url")?;
    let detail = image.get("detail");
    if !part.has_only(&["type", "image_url"])
        || !image.has_within(&["url", "detail"])
        || detail.is_some_and(|d| !d.is("auto"))
    {
        return None;
    }
    let url = image.get("url")?.str()?;
    let text = url.text();
    if let Some(inline) = text.strip_prefix("data:") {
        let (header, data) = inline.split_once(',')?;
        let media_type = header.strip_suffix(";base64")?;
        let known = ["image/jpeg", "image/png", "image/gif", "image/webp"].contains(&media_type);
        if !known || data.is_empty() || data.len() > MAX_ATTACHMENT {
            return None;
        }
        base64_start(data)?;
        source("image", media_type, data, out);
        return Some(());
    }
    if !is_public_url(&text) {
        return None;
    }
    out.extend_from_slice(b"{\"type\":\"image\",\"source\":{\"type\":\"url\",\"url\":");
    url.write(out);
    out.extend_from_slice(b"}}");
    Some(())
}

/// Options that SDKs send as null when they mean "not set".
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

/// Drop unset options and what SDKs add to the replies they send back. True if anything changed.
pub(crate) fn normalize(body: &mut Node<'_>) -> bool {
    let unset = body.retain(|name, value| !value.is_null() || !NULLABLE.iter().any(|n| name.is(n)));
    let replayed = body.get_mut("messages").is_some_and(|messages| {
        let changed: Result<bool, ()> = messages.each_item(|_, message| Ok(replay(message)));
        changed.unwrap_or_default()
    });
    if replayed {
        body.edited();
    }
    unset || replayed
}

/// Python's `replay_message`.
fn replay(message: &mut Node<'_>) -> bool {
    if !message.get("role").is_some_and(|role| role.is("assistant")) {
        return false;
    }
    let nulls = ["refusal", "annotations", "audio", "function_call", "tool_calls"];
    let mut changed = message.retain(|name, value| {
        !(name.is("parsed")
            || value.is_null() && nulls.iter().any(|n| name.is(n))
            || name.is("annotations") && value.array().is_some_and(<[_]>::is_empty))
    });
    let calls = message.get_mut("tool_calls").map(|calls| {
        calls.each_item(|position, call| -> Result<bool, ()> {
            // Only a redundant stream index is metadata.
            let position = position.to_string();
            let mut changed =
                call.retain(|name, value| !(name.is("index") && value.int() == Some(&*position)));
            if let Some(function) = call.get_mut("function")
                && function.retain(|name, _| !name.is("parsed_arguments"))
            {
                call.edited();
                changed = true;
            }
            Ok(changed)
        })
    });
    if calls == Some(Ok(true)) {
        message.edited();
        changed = true;
    }
    changed
}
