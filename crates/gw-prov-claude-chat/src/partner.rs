//! Vertex partner models that speak Chat themselves. From `providers/foundry_chat.py` and
//! `providers/azure_chat.py`, as `providers/vertex_chat.py` uses them.

use crate::json::{self, Kind, Node, comma, quote};
use crate::reply::{Context, NOT_ENCODABLE};
use crate::request::{named_choice, positive};
use crate::text::is_name;
use crate::usage;
use bytes::Bytes;
use gw_types::{
    BufferedReply, ErrorKind, GatewayError, Outcome, Proof, ReplyHead, ReplyReader, State,
    StreamStage, mask,
};
use gw_wire::regex::{self, Bad};
use gw_wire::sse::{SseEvents, SseFrame};
use std::collections::HashSet;

const FIELDS: [&str; 9] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "max_tokens",
    "temperature",
    "top_p",
    "tools",
    "tool_choice",
];
/// Schema keywords whose value maps names to schemas, holds a list of schemas, or is one.
const SCHEMA_MAPS: [&str; 5] =
    ["properties", "patternProperties", "dependentSchemas", "definitions", "$defs"];
const SCHEMA_LISTS: [&str; 5] = ["items", "prefixItems", "allOf", "anyOf", "oneOf"];
const SCHEMA_SINGLE: [&str; 11] = [
    "items",
    "additionalItems",
    "additionalProperties",
    "contains",
    "if",
    "then",
    "else",
    "not",
    "propertyNames",
    "unevaluatedItems",
    "unevaluatedProperties",
];
/// Keywords that the pinned reference rewrites at the top of a schema. Such tools are refused.
const COMBINATORS: [&str; 6] = ["oneOf", "anyOf", "allOf", "enum", "const", "not"];
const MAX_SCHEMA_DEPTH: usize = 128;

/// What one model takes.
pub(crate) struct Rules<'a> {
    /// The name in the body.
    pub model: &'a str,
    pub tools: bool,
    /// The provider takes `stream_options`.
    pub request_usage: bool,
}

/// Build the body for a partner model.
pub(crate) fn translate(
    mut body: Node<'_>,
    rules: &Rules<'_>,
    stream: bool,
    size: usize,
) -> Result<Vec<u8>, GatewayError> {
    let refuse = |what: &str| GatewayError::unsupported(what);
    let has = |body: &Node<'_>, name: &str| body.get(name).is_some();
    if !body.has_within(&FIELDS) {
        return Err(refuse("Unsupported Vertex partner request"));
    }
    let text = || refuse("Invalid or unsupported text chat request");
    let options = body.get("stream_options").is_none_or(|options| {
        stream
            && options.has_within(&["include_usage"])
            && options.get("include_usage").is_none_or(|flag| flag.bool().is_some())
    });
    let ranged = |name: &str, high: f64| {
        body.get(name).is_none_or(|v| v.number().is_some_and(|n| (0.0..=high).contains(&n)))
    };
    let sampling = options && ranged("temperature", 2.0) && ranged("top_p", 1.0);
    let limited = body.get("max_tokens").is_none_or(|limit| positive(limit).is_some());
    if has(&body, "tools") || has(&body, "tool_choice") {
        let tools = || refuse("Unsupported Vertex partner function request");
        if !rules.tools || !body.get("tools").is_some_and(Node::truthy) {
            return Err(tools());
        }
        if !sampling {
            return Err(text());
        }
        if !limited || !with_tools(&mut body).unwrap_or(false) {
            return Err(tools());
        }
    } else {
        let messages = body.get("messages").and_then(Node::array).unwrap_or_default();
        if !sampling || !limited || !messages.iter().all(is_plain) {
            return Err(text());
        }
    }

    let mut out = Vec::with_capacity(size + rules.model.len() + 64);
    out.push(b'{');
    let tools = has(&body, "tools");
    let mut wrote_options = !stream || !rules.request_usage;
    for (name, value) in body.object().unwrap_or_default() {
        let options = name.is("stream_options");
        // With tools, Python moves the options to the end.
        if options && (tools || wrote_options) {
            continue;
        }
        comma(out.len() - 1, &mut out);
        name.write(&mut out);
        out.push(b':');
        if name.is("model") {
            quote(rules.model, &mut out);
        } else if options {
            out.extend_from_slice(b"{\"include_usage\":true}");
            wrote_options = true;
        } else {
            value.write(&mut out);
        }
    }
    if !has(&body, "stream") {
        out.extend_from_slice(b",\"stream\":false");
    }
    if !wrote_options {
        // Usage is always asked for, because the gateway needs it.
        out.extend_from_slice(b",\"stream_options\":{\"include_usage\":true}");
    }
    out.push(b'}');
    Ok(out)
}

/// A message with a role and a text, nothing else.
fn is_plain(message: &Node<'_>) -> bool {
    let role = message.get("role");
    message.has_only(&["role", "content"])
        && ["system", "user", "assistant"].iter().any(|name| role.is_some_and(|r| r.is(name)))
        && message.get("content").is_some_and(|c| c.str().is_some())
}

/// Check a request with tools and clean its schemas. `None` or false if it must be refused.
fn with_tools(body: &mut Node<'_>) -> Option<bool> {
    let messages = body.get_mut("messages")?;
    let changed = messages.each_item(|_, message| -> Result<bool, ()> {
        check_message(message).ok_or(())?;
        // A reply that only calls tools goes without its empty content.
        Ok(message.retain(|name, value| !(name.is("content") && value.is_null())))
    });
    let mut edited = changed.ok()?;

    let mut names = HashSet::new();
    let tools = body.get_mut("tools")?;
    tools.array()?;
    let cleaned = tools.each_item(|_, tool| {
        let (name, changed) = clean_tool(tool).ok_or(())?;
        if names.insert(name) { Ok(changed) } else { Err(()) }
    });
    edited |= cleaned.ok()?;
    if edited {
        body.edited();
    }
    Some(body.get("tool_choice").is_none_or(|choice| {
        ["auto", "none", "required"].iter().any(|word| choice.is(word))
            || named_choice(choice).is_some_and(|name| names.contains(&*name.text()))
    }))
}

fn check_message(message: &Node<'_>) -> Option<()> {
    let role = message.get("role")?;
    let content = message.get("content");
    let calls = message.get("tool_calls");
    let text = content.is_some_and(|c| c.str().is_some());
    let filled =
        |value: Option<&Node<'_>>| value.and_then(Node::str).is_some_and(|text| !text.blank());
    let good = if role.is("assistant") {
        let calls_only = content.is_none_or(Node::is_null) && calls.is_some();
        message.has_within(&["role", "content", "tool_calls"]) && (text || calls_only)
    } else if role.is("tool") {
        message.has_only(&["role", "content", "tool_call_id"])
            && text
            && filled(message.get("tool_call_id"))
    } else {
        (role.is("user") || role.is("system")) && message.has_only(&["role", "content"]) && text
    };
    if !good {
        return None;
    }
    let Some(calls) = calls else { return Some(()) };
    let good = |call: &Node<'_>| {
        let Some(function) = call.get("function") else { return false };
        call.has_only(&["id", "type", "function"])
            && call.get("type").is_some_and(|t| t.is("function"))
            && filled(call.get("id"))
            && function.has_only(&["name", "arguments"])
            && filled(function.get("name"))
            && function.get("arguments").is_some_and(|a| a.str().is_some())
    };
    calls.array().filter(|calls| !calls.is_empty() && calls.iter().all(good)).map(drop)
}

/// The name of a tool, and whether its schema changed.
fn clean_tool(tool: &mut Node<'_>) -> Option<(String, bool)> {
    if !tool.has_only(&["type", "function"]) || !tool.get("type")?.is("function") {
        return None;
    }
    let function = tool.get_mut("function")?;
    let name = function.get("name")?.str()?.text().into_owned();
    if !function.has_within(&["name", "description", "parameters"])
        || !is_name(&name)
        || function.get("description").is_some_and(|d| d.str().is_none())
    {
        return None;
    }
    let Some(parameters) = function.get_mut("parameters") else { return Some((name, false)) };
    parameters.object()?;
    if COMBINATORS.iter().any(|word| parameters.get(word).is_some()) {
        return None;
    }
    let changed = clean_schema(parameters, 0).ok()? | strip_cache_control(parameters);
    if changed {
        function.edited();
        tool.edited();
    }
    Some((name, changed))
}

/// False for a pattern that Python can't compile. An error where it gives up altogether.
fn is_pattern(text: &str) -> Result<bool, ()> {
    match regex::check(text).result {
        Ok(()) => Ok(true),
        Err(Bad::Pattern) => Ok(false),
        Err(Bad::Other) => Err(()),
    }
}

/// Python's `_clean_schema`: leave out patterns that aren't valid regular expressions.
fn clean_schema(schema: &mut Node<'_>, depth: usize) -> Result<bool, ()> {
    if schema.object().is_none() {
        return Ok(false);
    }
    if depth > MAX_SCHEMA_DEPTH {
        return Err(());
    }
    let mut bad = false;
    if let Some(pattern) = schema.get("pattern").and_then(Node::str) {
        bad = !is_pattern(&pattern.text())? && schema.retain(|name, _| !name.is("pattern"));
    }
    let below = schema.each_member(|name, value| {
        let any = |words: &[&str]| words.iter().any(|word| name.is(word));
        if any(&SCHEMA_MAPS) && value.object().is_some() {
            let mut dropped = false;
            if name.is("patternProperties") {
                let mut failed = false;
                dropped = value.retain(|name, _| {
                    is_pattern(&name.text()).unwrap_or_else(|()| {
                        failed = true;
                        true
                    })
                });
                if failed {
                    return Err(());
                }
            }
            Ok(value.each_member(|_, child| clean_schema(child, depth + 1))? | dropped)
        } else if any(&SCHEMA_LISTS) && value.array().is_some() {
            value.each_item(|_, child| clean_schema(child, depth + 1))
        } else if any(&SCHEMA_SINGLE) {
            clean_schema(value, depth + 1)
        } else {
            Ok(false)
        }
    })?;
    Ok(bad | below)
}

/// Remove every member with this name at any depth.
fn strip_cache_control(value: &mut Node<'_>) -> bool {
    let removed = value.retain(|name, _| !name.is("cache_control"));
    let mut changed = false;
    match &mut value.kind {
        Kind::Object(members) => {
            members.iter_mut().for_each(|(_, child)| changed |= strip_cache_control(child));
        }
        Kind::Array(items) => {
            items.iter_mut().for_each(|child| changed |= strip_cache_control(child));
        }
        _ => {}
    }
    if changed {
        value.edited();
    }
    removed | changed
}

/// Reads a reply that is already in Chat form.
pub(crate) struct PartnerReply {
    cx: Context,
    /// A stream must end with a usage event of its own.
    final_usage: bool,
}

const INVALID: &str = "Invalid Azure chat response";

impl PartnerReply {
    pub fn new(cx: Context, final_usage: bool) -> Self {
        Self { cx, final_usage }
    }
}

impl ReplyReader for PartnerReply {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let doc = json::parse_bytes(&body)
            .ok_or_else(|| GatewayError::reply_rejected("Invalid chat response"))?;
        let strange = doc.odd || doc.lone;
        let mut event = doc.root;
        check_event(&mut event, &self.cx, false)?;
        let mut proof = Proof::Unknown;
        if let Some(usage) = event.get("usage").filter(|usage| usage.object().is_some()) {
            let mut text = Vec::new();
            usage.write(&mut text);
            proof = usage::proof(self.cx.family, &text);
        }
        if strange && !is_encodable(&event) {
            return Err(GatewayError { proof, ..GatewayError::reply_rejected(NOT_ENCODABLE) });
        }
        let mut out = Vec::with_capacity(body.len() + 64);
        write_event(&event, &self.cx.alias, &mut out);
        Ok(BufferedReply {
            status: 200,
            mime: "application/json",
            body: out.into(),
            outcome: Outcome { state: State::Complete, status: Some(head.status), proof },
        })
    }

    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(PartnerStream {
            reply: *self,
            status: head.status,
            events: SseEvents::new(),
            saw_usage: false,
            started: false,
            ended: false,
            reported: false,
            refused: false,
        })
    }
}

/// Check a reply or an event, and copy `reasoning` to the name clients know.
fn check_event(event: &mut Node<'_>, cx: &Context, stream: bool) -> Result<(), GatewayError> {
    let invalid = || GatewayError::reply_rejected(INVALID);
    event.object().ok_or_else(invalid)?;
    if let Some(error) = event.get("error") {
        return Err(reported(error, cx));
    }
    let choices = event.get_mut("choices").filter(|c| c.array().is_some()).ok_or_else(invalid)?;
    if !stream && !choices.truthy() {
        return Err(invalid());
    }
    let part = if stream { "delta" } else { "message" };
    let changed = choices.each_item(|_, choice| {
        choice.object().ok_or_else(invalid)?;
        let Some(part) = choice.get_mut(part).filter(|part| !stream || !part.is_null()) else {
            // Filter results can come without a delta.
            return if stream { Ok(false) } else { Err(invalid()) };
        };
        part.object().ok_or_else(invalid)?;
        let added = with_reasoning_content(part);
        if added {
            choice.edited();
        }
        Ok(added)
    })?;
    if changed {
        event.edited();
    }
    Ok(())
}

fn with_reasoning_content(part: &mut Node<'_>) -> bool {
    let Some(reasoning) = part.get("reasoning").filter(|r| r.str().is_some()).cloned() else {
        return false;
    };
    if part.get("reasoning_content").is_some() {
        return false;
    }
    let Kind::Object(members) = &mut part.kind else { return false };
    let Some(name) = json::parse("\"reasoning_content\"").and_then(|d| d.root.str().copied())
    else {
        return false;
    };
    members.push((name, reasoning));
    part.edited();
    true
}

/// The provider's own error inside a 2xx reply.
fn reported(error: &Node<'_>, cx: &Context) -> GatewayError {
    let mut status = 502;
    let mut message = None;
    if error.object().is_some() {
        let code = error.get("code").and_then(Node::int).and_then(|code| code.parse().ok());
        status = code.filter(|code| (400..=599).contains(code)).unwrap_or(502);
        message = error.get("message").filter(|message| message.truthy());
    }
    let message = message.unwrap_or(error).python_str();
    GatewayError::provider(status, mask(&message, [cx.key.expose()]))
}

/// Whether everything but the provider's name for the model, which goes no further, is JSON.
fn is_encodable(event: &Node<'_>) -> bool {
    event
        .object()
        .unwrap_or_default()
        .iter()
        .all(|(name, value)| name.is("model") || !name.lone && value.encodable())
}

/// Write an event with the client's name for the model, and without an empty usage.
fn write_event(event: &Node<'_>, alias: &str, out: &mut Vec<u8>) {
    out.push(b'{');
    let start = out.len();
    let mut named = false;
    for (name, value) in event.object().unwrap_or_default() {
        comma(out.len() - start, out);
        name.write(out);
        out.push(b':');
        if name.is("model") {
            quote(alias, out);
            named = true;
        } else {
            value.write(out);
        }
    }
    if !named {
        comma(out.len() - start, out);
        out.extend_from_slice(b"\"model\":");
        quote(alias, out);
    }
    out.push(b'}');
}

/// An error in Chat form. The client gets no `[DONE]` after it.
fn error_event(message: &str, code: u16, out: &mut Vec<u8>) {
    out.extend_from_slice(b"data: {\"error\":{\"message\":");
    quote(message, out);
    out.extend_from_slice(
        format!(",\"type\":null,\"param\":null,\"code\":\"{code}\"}}}}\n\n").as_bytes(),
    );
}

struct PartnerStream {
    reply: PartnerReply,
    status: u16,
    events: SseEvents,
    saw_usage: bool,
    started: bool,
    /// `[DONE]` or an error was written. Nothing follows.
    ended: bool,
    /// An error was written.
    reported: bool,
    /// The stream already failed here, so a cut connection has to say it.
    refused: bool,
}

impl PartnerStream {
    fn event(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.ended {
            return Ok(());
        }
        let Some(data) = frame.data() else { return Ok(()) };
        if *data == *b"[DONE]" {
            if self.saw_usage {
                self.ended = true;
                out.extend_from_slice(b"data: [DONE]\n\n");
                return Ok(());
            }
            return self.report(GatewayError::reply_rejected("Missing Azure stream usage"), out);
        }
        let text = String::from_utf8_lossy(&data);
        let Some(doc) = json::parse(&text) else {
            return self.report(GatewayError::reply_rejected(INVALID), out);
        };
        let strange = doc.odd || doc.lone;
        let mut event = doc.root;
        if let Err(error) = check_event(&mut event, &self.reply.cx, true) {
            return self.report(error, out);
        }
        // Only the last data event can give the final usage of the global location.
        if self.reply.final_usage {
            self.saw_usage = false;
        }
        if event.get("usage").is_none_or(Node::is_null) {
            event.retain(|name, _| !name.is("usage"));
        } else if event.get("usage").is_some_and(is_valid_usage) {
            let alone = event.get("choices").is_some_and(|choices| !choices.truthy());
            self.saw_usage = !self.reply.final_usage || alone;
        } else {
            return self.report(GatewayError::reply_rejected("Invalid Azure stream usage"), out);
        }
        if strange && !is_encodable(&event) {
            return Err(GatewayError::reply_rejected("Invalid Azure stream"));
        }
        out.extend_from_slice(b"data: ");
        write_event(&event, &self.reply.cx.alias, out);
        out.extend_from_slice(b"\n\n");
        self.started = true;
        Ok(())
    }

    /// Once a stream has begun, the client learns about an error from an event.
    fn report(&mut self, error: GatewayError, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if !self.started {
            return Err(error);
        }
        self.ended = true;
        self.reported = true;
        error_event(&error.message, error.http_status(), out);
        Ok(())
    }
}

/// Three counts that add up.
fn is_valid_usage(usage: &Node<'_>) -> bool {
    let count = |name| usage.get(name).and_then(Node::int)?.parse::<u64>().ok();
    let sum = || count("prompt_tokens")?.checked_add(count("completion_tokens")?);
    sum().is_some_and(|sum| count("total_tokens") == Some(sum))
}

impl StreamStage for PartnerStream {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let mut events = std::mem::take(&mut self.events);
        let mut result = Ok(());
        let framed = events.feed(chunk, |frame| {
            if result.is_ok() {
                result = self.event(frame, out);
            }
        });
        self.events = events;
        let result = framed.and(result);
        self.refused |= result.is_err();
        result
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let before = out.len();
        let mut result = match self.events.finish() {
            Some(tail) => self.event(SseFrame { raw: &tail }, out),
            None => Ok(()),
        };
        if result.is_ok() && !self.ended {
            result = Err(GatewayError::reply_rejected("Incomplete Azure stream"));
        }
        if let Err(error) = result {
            self.refused = true;
            out.truncate(before);
            return Err(error);
        }
        // Python doesn't take a partner's counters as proof, so the hold stays.
        let state = if self.reported { State::Failed } else { State::Complete };
        Ok(Outcome { state, status: Some(self.status), proof: Proof::Unknown })
    }

    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        if self.refused || !matches!(error.kind, ErrorKind::Transport | ErrorKind::ReplyRejected) {
            return;
        }
        let cx = &self.reply.cx;
        let message = format!("provider stream for {} broke: {}", cx.alias, error.message);
        error_event(&mask(&message, [cx.key.expose()]), 500, out);
    }
}
