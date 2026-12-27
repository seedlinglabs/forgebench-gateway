//! Chat replies as Messages replies. Python's `messages_reply.py`.

use crate::errors::NOT_CONVERTED;
use crate::messages::{valid_id, valid_name};
use crate::stage::{Broken, Convert, frames};
use crate::tree::{Mode, Node, Raw, Writer};
use gw_types::{GatewayError, TOOL_RESPONSE_BLOCKED};
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

/// A stream holds only its tool arguments. These bound them across the whole reply.
const MAX_CALLS: usize = 128;
/// In characters.
const MAX_ARGUMENTS: usize = 4 * 1024 * 1024;

/// Names a reply may call. `None` without a tool allowlist.
pub type Offered = Option<Arc<BTreeSet<String>>>;

/// The reply can't be expressed in Messages.
#[derive(Debug)]
struct Invalid;

type Res<T> = Result<T, Invalid>;

fn require(valid: bool) -> Res<()> {
    if valid { Ok(()) } else { Err(Invalid) }
}

/// Text that may be missing.
fn text<'a>(node: &Node<'a>) -> Res<Raw<'a>> {
    match node {
        Node::Null => Ok(Raw { inner: "", escaped: false }),
        Node::Str(raw) if raw.text().is_some() => Ok(*raw),
        _ => Err(Invalid),
    }
}

fn string(node: &Node<'_>) -> Res<String> {
    node.raw().and_then(Raw::text).map(Into::into).ok_or(Invalid)
}

/// The only choice's message or delta, and its finish reason.
fn choice<'n, 'a>(choices: &'n Node<'a>, part: &str) -> Res<(&'n Node<'a>, &'n Node<'a>)> {
    let Some([only]) = choices.items() else { return Err(Invalid) };
    require(only.get("index").is_none_or(|index| index.count() == Some(0)))?;
    let content = only.get(part).filter(|content| content.members().is_some()).ok_or(Invalid)?;
    let role = content.at("role");
    require(role.is_null() || role.is("assistant"))?;
    // Messages has no equivalent for these, so do not drop them silently.
    require(content.at("function_call").is_null() && content.at("audio").is_null())?;
    require(!content.at("annotations").truthy())?;
    require(content.at("tool_calls").is_null() || content.at("tool_calls").items().is_some())?;
    Ok((content, only.at("finish_reason")))
}

/// ID and name of a call. They must be ones the client can send back.
fn call_names(call: &Node<'_>, seen: &mut HashSet<String>) -> Res<(String, String)> {
    let (id, name) = (string(call.at("id"))?, string(call.at("function").at("name"))?);
    require(call.at("type").is("function") && valid_id(&id) && valid_name(&name))?;
    require(seen.insert(id.clone()))?;
    Ok((id, name))
}

/// The decoded arguments, or `None` unless they are one complete JSON object.
fn tool_input(arguments: &str) -> Option<Node<'_>> {
    let value = Node::parse(arguments, Mode::Strict).ok()?;
    // Python's check for lone surrogates gives up at this depth, and then refuses the value.
    let unchecked = arguments.contains("\\ud") || arguments.contains("\\uD");
    (value.members().is_some() && !(unchecked && value.depth() >= 255)).then_some(value)
}

/// Tool calls may be unfinished after these.
fn cut_off(finish: &Node<'_>) -> bool {
    finish.is("length") || finish.is("content_filter")
}

fn stop_reason(finish: &Node<'_>, called: bool, refused: bool) -> Res<&'static str> {
    if finish.is("length") {
        return Ok("max_tokens");
    }
    if finish.is("content_filter") {
        return Ok("refusal");
    }
    require(finish.is("stop") || finish.is("tool_calls") && called)?;
    // OpenAI finishes with "stop" when tool_choice named the function.
    Ok(if refused {
        "refusal"
    } else if called {
        "tool_use"
    } else {
        "end_turn"
    })
}

#[derive(Debug)]
struct Usage {
    input: u128,
    cached: u128,
    output: u128,
    reasoning: u128,
}

impl Usage {
    /// Chat counts cached tokens in the prompt. Messages counts them apart.
    fn read(raw: &Node<'_>) -> Res<Self> {
        let count = |node: &Node<'_>| node.count().ok_or(Invalid);
        let detail = |group: &str, key: &str| match raw.at(group) {
            Node::Null => Ok(0),
            details @ Node::Obj(..) if details.at(key).is_null() => Ok(0),
            details @ Node::Obj(..) => count(details.at(key)),
            _ => Err(Invalid),
        };
        let (prompt, output) =
            (count(raw.at("prompt_tokens"))?, count(raw.at("completion_tokens"))?);
        require(prompt.checked_add(output) == Some(count(raw.at("total_tokens"))?))?;
        let cached = detail("prompt_tokens_details", "cached_tokens")?;
        let reasoning = detail("completion_tokens_details", "reasoning_tokens")?;
        require(cached <= prompt && reasoning <= output)?;
        Ok(Self { input: prompt - cached, cached, output, reasoning })
    }

    fn write(&self, out: &mut Writer) {
        out.fixed(r#"{"input_tokens": "#);
        out.count(self.input);
        out.fixed(r#", "cache_read_input_tokens": "#);
        out.count(self.cached);
        out.fixed(r#", "cache_creation_input_tokens": 0, "output_tokens": "#);
        out.count(self.output);
        out.fixed(r#", "output_tokens_details": {"thinking_tokens": "#);
        out.count(self.reasoning);
        out.out.push_str("}}");
    }
}

/// The start of a message, up to its content blocks.
fn message_head(id: &Node<'_>, alias: &str, out: &mut Writer) -> Res<()> {
    let id = text(id)?;
    require(!id.inner.is_empty())?;
    out.fixed(r#"{"id": "#);
    out.joined([id]);
    out.fixed(r#", "type": "message", "role": "assistant", "model": "#);
    out.text(alias);
    out.fixed(r#", "content": ["#);
    Ok(())
}

fn tool_head(id: &str, name: &str, out: &mut Writer) {
    out.fixed(r#"{"type": "tool_use", "id": "#);
    out.text(id);
    out.fixed(r#", "name": "#);
    out.text(name);
    out.fixed(r#", "input": "#);
}

fn from_chat(body: &Node<'_>, alias: &str) -> Res<(String, Vec<String>)> {
    require(body.members().is_some() && body.at("error").is_null())?;
    let (message, finish) = choice(body.at("choices"), "message")?;
    let refusal = text(message.at("refusal"))?;
    let mut out = Writer::new(false);
    message_head(body.at("id"), alias, &mut out)?;
    let mut blocks = 0;
    let mut separate = |out: &mut Writer| {
        out.fixed(if blocks > 0 { ", " } else { "" });
        blocks += 1;
    };
    for part in [text(message.at("content"))?, refusal] {
        if !part.inner.is_empty() {
            separate(&mut out);
            out.fixed(r#"{"type": "text", "text": "#);
            out.joined([part]);
            out.out.push('}');
        }
    }
    let calls = message.at("tool_calls").items().unwrap_or_default();
    require(calls.len() <= MAX_CALLS)?;
    let (mut seen, mut names) = (HashSet::new(), Vec::new());
    for call in calls {
        let (id, name) = call_names(call, &mut seen)?;
        let arguments = string(call.at("function").at("arguments"))?;
        if let Some(input) = tool_input(&arguments) {
            separate(&mut out);
            tool_head(&id, &name, &mut out);
            out.node(&input);
            out.out.push('}');
        } else {
            // Never offer half a call as something to run. The stop reason says it was cut off.
            require(cut_off(finish))?;
        }
        names.push(name);
    }
    let reason = stop_reason(finish, !calls.is_empty(), !refusal.inner.is_empty())?;
    out.fixed(r#"], "stop_reason": "#);
    out.text(reason);
    out.fixed(r#", "stop_sequence": null, "usage": "#);
    Usage::read(body.at("usage"))?.write(&mut out);
    out.out.push('}');
    if out.failed { Err(Invalid) } else { Ok((out.out, names)) }
}

/// The Messages body for a complete Chat reply.
///
/// The provider already answered, so an error here must not lead to another send. `offered`
/// repeats the caller's own tool check: a call outside it never leaves this function.
pub fn chat_to_message(
    body: &[u8],
    alias: &str,
    offered: Option<&BTreeSet<String>>,
) -> Result<String, GatewayError> {
    let invalid = || GatewayError::reply_rejected(NOT_CONVERTED);
    let text = std::str::from_utf8(body).map_err(|_| invalid())?;
    let body = Node::parse(text, Mode::Python).map_err(|_| invalid())?;
    let (message, names) = from_chat(&body, alias).map_err(|Invalid| invalid())?;
    if offered.is_some_and(|offered| names.iter().any(|name| !offered.contains(name))) {
        let mut error = GatewayError::reply_rejected("Tool response not permitted");
        error.code = Some(TOOL_RESPONSE_BLOCKED.to_owned());
        return Err(error);
    }
    Ok(message)
}

/// One streamed tool call. Its arguments are kept to check that they are complete.
#[derive(Debug)]
struct Call {
    id: String,
    name: String,
    arguments: String,
}

impl Call {
    fn complete(&self) -> bool {
        tool_input(&self.arguments).is_some()
    }
}

/// What the open content block carries.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Open {
    Nothing,
    Content,
    Refusal,
    Call(usize),
}

/// Turns a Chat event stream into Messages events.
///
/// Messages finishes one content block before it starts the next, while Chat may interleave tool
/// calls. Text and the live call are passed on as they arrive. A later call waits until the live
/// one is a complete JSON object, or until the reply finishes.
#[derive(Debug)]
pub struct MessagesStream {
    frames: gw_wire::sse::SseEvents,
    alias: String,
    offered: Offered,
    started: bool,
    done: bool,
    refused: bool,
    /// Blocks started so far.
    blocks: usize,
    open: Open,
    calls: Vec<Call>,
    ids: HashSet<String>,
    /// Position in `calls`. Earlier calls are closed.
    live: usize,
    held: usize,
    over_limit: bool,
    stop_reason: Option<&'static str>,
    usage: Option<Usage>,
}

impl MessagesStream {
    /// `alias` is the model name the client used. `offered` limits the calls of a reply.
    pub fn new(alias: &str, offered: Offered) -> Self {
        Self {
            frames: gw_wire::sse::SseEvents::new(),
            alias: alias.to_owned(),
            offered,
            started: false,
            done: false,
            refused: false,
            blocks: 0,
            open: Open::Nothing,
            calls: Vec::new(),
            ids: HashSet::new(),
            live: 0,
            held: 0,
            over_limit: false,
            stop_reason: None,
            usage: None,
        }
    }

    fn event(&mut self, data: &[u8], out: &mut Writer) -> Result<(), Broken> {
        if data == b"[DONE]" {
            if self.done {
                return Err(Broken::Now);
            }
            self.done = true;
            return Ok(());
        }
        let text = std::str::from_utf8(data).map_err(|_| Broken::Now)?;
        let chunk = Node::parse(text, Mode::Strict).map_err(|_| Broken::Now)?;
        if chunk.members().is_none() || chunk.get("error").is_some() {
            return Err(Broken::Now);
        }
        let result = self.chunk(&chunk, out);
        // A reply over a limit ends at once, without waiting for the usage.
        let broken = if self.over_limit { Broken::Now } else { Broken::ReadTail };
        result.map_err(|Invalid| broken)
    }

    fn chunk(&mut self, chunk: &Node<'_>, out: &mut Writer) -> Res<()> {
        require(!self.done)?;
        if !self.started {
            self.started = true;
            let mark = out.out.len();
            out.out.push_str("event: message_start\ndata: ");
            out.fixed(r#"{"type": "message_start", "message": "#);
            if message_head(chunk.at("id"), &self.alias, out).is_err() {
                out.out.truncate(mark);
                return Err(Invalid);
            }
            // Chat reports usage last. The final message_delta replaces these zeros.
            out.fixed(concat!(
                r#"], "stop_reason": null, "stop_sequence": null, "#,
                r#""usage": {"input_tokens": 0, "output_tokens": 0}}}"#
            ));
            out.out.push_str("\n\n");
        }
        if !chunk.at("usage").is_null() {
            require(self.usage.is_none())?;
            self.usage = Some(Usage::read(chunk.at("usage"))?);
        }
        if chunk.at("choices").items().is_some_and(<[_]>::is_empty) {
            return Ok(());
        }
        let (delta, finish) = choice(chunk.at("choices"), "delta")?;
        require(self.stop_reason.is_none())?;
        for (field, open) in [("content", Open::Content), ("refusal", Open::Refusal)] {
            let part = text(delta.at(field))?;
            if part.inner.is_empty() {
                continue;
            }
            // Chat puts text first, and the request bridge can't replay any other order.
            require(self.calls.is_empty())?;
            self.refused |= open == Open::Refusal;
            if self.open != open {
                self.start(open, out);
                out.fixed(r#"{"type": "text", "text": ""}}"#);
                out.out.push_str("\n\n");
            }
            self.delta(r#"{"type": "text_delta", "text": "#, part, out);
        }
        for part in delta.at("tool_calls").items().unwrap_or_default() {
            self.tool(part, out)?;
        }
        if !finish.is_null() {
            self.finish_reply(finish, out)?;
        }
        Ok(())
    }

    /// Close the open block and begin the next. The caller writes the block and the end.
    fn start(&mut self, source: Open, out: &mut Writer) {
        self.stop(out);
        self.open = source;
        out.out.push_str("event: content_block_start\ndata: ");
        out.fixed(r#"{"type": "content_block_start", "index": "#);
        out.count(self.blocks as u128);
        out.fixed(r#", "content_block": "#);
        self.blocks += 1;
    }

    fn start_call(&mut self, position: usize, out: &mut Writer) {
        self.start(Open::Call(position), out);
        if let Some(call) = self.calls.get(position) {
            tool_head(&call.id, &call.name, out);
        }
        out.out.push_str("{}}}\n\n");
    }

    fn delta_head(&self, head: &'static str, out: &mut Writer) {
        out.out.push_str("event: content_block_delta\ndata: ");
        out.fixed(r#"{"type": "content_block_delta", "index": "#);
        out.count(self.blocks.saturating_sub(1) as u128);
        out.fixed(r#", "delta": "#);
        out.fixed(head);
    }

    fn delta(&self, head: &'static str, text: Raw<'_>, out: &mut Writer) {
        self.delta_head(head, out);
        out.joined([text]);
        out.out.push_str("}}\n\n");
    }

    fn arguments(&self, text: &str, out: &mut Writer) {
        self.delta_head(r#"{"type": "input_json_delta", "partial_json": "#, out);
        out.text(text);
        out.out.push_str("}}\n\n");
    }

    fn stop(&mut self, out: &mut Writer) {
        if self.open != Open::Nothing {
            self.open = Open::Nothing;
            out.out.push_str("event: content_block_stop\ndata: ");
            out.fixed(r#"{"type": "content_block_stop", "index": "#);
            out.count(self.blocks.saturating_sub(1) as u128);
            out.out.push_str("}\n\n");
        }
    }

    fn tool(&mut self, part: &Node<'_>, out: &mut Writer) -> Res<()> {
        let function = part.at("function");
        require(part.members().is_some() && (function.members().is_some() || !function.truthy()))?;
        let position = part.at("index").count().ok_or(Invalid)?;
        let position = usize::try_from(position).map_err(|_| Invalid)?;
        require(position <= self.calls.len())?;
        if position == self.calls.len() {
            self.over_limit = position >= MAX_CALLS;
            require(!self.over_limit)?;
            let (id, name) = call_names(part, &mut self.ids)?;
            let allowed = self.offered.as_ref().is_none_or(|offered| offered.contains(&name));
            self.calls.push(Call { id, name, arguments: String::new() });
            require(allowed)?;
            if position == self.live + 1 && self.calls.get(self.live).is_some_and(Call::complete) {
                self.live = position;
            }
            if position == self.live {
                self.start_call(position, out);
            }
        }
        let Some(call) = self.calls.get_mut(position) else { return Err(Invalid) };
        // Only the first fragment names the call. A repeat must agree with it.
        let agrees = |node: &Node<'_>, known: &str| node.is_null() || node.is(known);
        require(agrees(part.at("id"), &call.id) && agrees(function.at("name"), &call.name))?;
        let arguments = text(function.at("arguments"))?.text().ok_or(Invalid)?;
        let mut arguments = &*arguments;
        if call.arguments.is_empty() {
            // The Messages SDK parses each fragment. A whitespace-only prefix is valid JSON
            // framing but has no object for it to parse yet.
            arguments = arguments.trim_start_matches([' ', '\t', '\r', '\n']);
        }
        if arguments.is_empty() {
            return Ok(());
        }
        require(position >= self.live)?;
        self.held = self.held.saturating_add(arguments.chars().count());
        self.over_limit = self.held > MAX_ARGUMENTS;
        require(!self.over_limit)?;
        call.arguments.push_str(arguments);
        if position == self.live {
            self.arguments(arguments, out);
        }
        Ok(())
    }

    fn finish_reply(&mut self, finish: &Node<'_>, out: &mut Writer) -> Res<()> {
        self.stop_reason = Some(stop_reason(finish, !self.calls.is_empty(), self.refused)?);
        for position in self.live..self.calls.len() {
            let open = self.open == Open::Call(position);
            if !self.calls.get(position).is_some_and(Call::complete) {
                require(cut_off(finish))?;
                if !open {
                    continue; // Unsent, so leave it out as the buffered reply does.
                }
            }
            if !open {
                self.start_call(position, out);
                if let Some(call) = self.calls.get(position) {
                    self.arguments(&call.arguments, out);
                }
            }
        }
        self.stop(out);
        Ok(())
    }
}

impl Convert for MessagesStream {
    fn feed(&mut self, chunk: &[u8], out: &mut String) -> Result<(), Broken> {
        let mut writer = Writer::new(true);
        writer.out = std::mem::take(out);
        let mut events = std::mem::take(&mut self.frames);
        let result = frames(&mut events, chunk, |data| self.event(data, &mut writer));
        self.frames = events;
        *out = writer.out;
        result
    }

    fn finish(&mut self, out: &mut String) -> Result<(), Broken> {
        let (true, None, Some(reason), Some(usage)) =
            (self.done, self.frames.finish(), self.stop_reason, &self.usage)
        else {
            return Err(Broken::Now);
        };
        let mut writer = Writer::new(true);
        writer.out = std::mem::take(out);
        writer.out.push_str("event: message_delta\ndata: ");
        writer.fixed(r#"{"type": "message_delta", "delta": {"stop_reason": "#);
        writer.text(reason);
        writer.fixed(r#", "stop_sequence": null}, "usage": "#);
        usage.write(&mut writer);
        writer.out.push_str("}\n\nevent: message_stop\ndata: {\"type\": \"message_stop\"}\n\n");
        *out = writer.out;
        Ok(())
    }

    fn failure(&mut self, out: &mut String) {
        // The status is already sent. Provider diagnostics stay out of the client's stream.
        out.push_str(concat!(
            "event: error\ndata: ",
            r#"{"type": "error", "error": {"type": "api_error", "message": "Upstream stream failed"}}"#,
            "\n\n"
        ));
    }

    fn buffered(&self, body: &[u8]) -> Result<String, GatewayError> {
        chat_to_message(body, &self.alias, self.offered.as_deref())
    }
}
