//! Messages replies in Chat form.

use crate::json::{self, Node, comma, quote};
use crate::text::{is_call_id, is_name};
use crate::usage::{self, Merged};
use bytes::Bytes;
use gw_types::{
    BufferedReply, Family, GatewayError, Outcome, Proof, ReplyHead, ReplyReader, Secret, State,
    StreamStage, mask,
};
use gw_wire::sse::{SseEvents, SseFrame};

/// The reply is fine, but it holds text that JSON can't carry. Python notices after settlement.
pub(crate) const NOT_ENCODABLE: &str = "Upstream response could not be encoded as JSON";

/// What both forms of a reply need to know about the request.
pub(crate) struct Context {
    pub family: Family,
    pub alias: std::sync::Arc<str>,
    pub key: Secret,
    /// Unix seconds for `created`.
    pub now: i64,
    /// The client didn't turn the usage event off.
    pub include_usage: bool,
    /// Accept thinking blocks and leave them out. Otherwise they are an error.
    pub hide_thinking: bool,
}

/// Reads a reply of the Messages API.
pub(crate) struct ClaudeReply(pub Context);

impl ReplyReader for ClaudeReply {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let cx = self.0;
        let invalid = || GatewayError::reply_rejected("Invalid Anthropic response");
        let doc = json::parse_bytes(&body).ok_or_else(invalid)?;
        let root = &doc.root;
        if root.get("error").is_some_and(Node::truthy)
            || root.get("type").is_some_and(|t| t.is("error"))
        {
            return Err(GatewayError::provider(502, "Invalid Anthropic response"));
        }
        let chat = chat_reply(root, &cx).ok_or_else(invalid)?;
        let proof = usage::proof(cx.family, chat.usage.as_bytes());
        if chat.lone {
            return Err(GatewayError { proof, ..GatewayError::reply_rejected(NOT_ENCODABLE) });
        }
        Ok(BufferedReply {
            status: 200,
            mime: "application/json",
            body: chat.body.into(),
            outcome: Outcome { state: State::Complete, status: Some(head.status), proof },
        })
    }

    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(ClaudeStream::new(self.0, head.status))
    }
}

struct ChatReply {
    body: Vec<u8>,
    usage: String,
    /// Some text that goes to the client holds an unpaired surrogate.
    lone: bool,
}

fn chat_reply(data: &Node<'_>, cx: &Context) -> Option<ChatReply> {
    let id = data.get("id")?.str().filter(|id| !id.raw.is_empty())?;
    let mut lone = id.lone;
    // Text blocks that are all empty still make an empty text, not null.
    let (mut text, mut calls, mut count) = (None::<Vec<u8>>, Vec::new(), 0);
    for block in data.get("content")?.array()? {
        let kind = block.get("type")?;
        if kind.is("text") {
            let part = block.get("text")?.str()?;
            lone |= part.lone;
            text.get_or_insert_default().extend_from_slice(part.raw.as_bytes());
        } else if cx.hide_thinking && is_thinking(kind) {
            check_thinking(block, false)?;
        } else {
            let input = block.get("input").filter(|_| kind.is("tool_use"))?;
            if input.object().is_none() || !is_finite(input) {
                return None;
            }
            let mut arguments = String::new();
            input.dumps(&mut arguments);
            comma(count, &mut calls);
            call(block, None, &arguments, &mut calls)?;
            count += 1;
        }
    }
    let reason = finish_reason(data.get("stop_reason")?)?;
    if reason == "tool_calls" && count == 0 {
        return None;
    }
    let usage = usage::chat_usage(data.get("usage")?)?;

    let mut body =
        Vec::with_capacity(text.as_ref().map_or(0, Vec::len) + calls.len() + usage.len() + 256);
    body.extend_from_slice(b"{\"id\":");
    id.write(&mut body);
    body.extend_from_slice(b",\"object\":\"chat.completion\",\"created\":");
    body.extend_from_slice(cx.now.to_string().as_bytes());
    body.extend_from_slice(b",\"model\":");
    quote(&cx.alias, &mut body);
    body.extend_from_slice(
        b",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":",
    );
    if let Some(text) = text {
        body.push(b'"');
        body.extend_from_slice(&text);
        body.push(b'"');
    } else {
        body.extend_from_slice(b"null");
    }
    if count > 0 {
        body.extend_from_slice(b",\"tool_calls\":[");
        body.extend_from_slice(&calls);
        body.push(b']');
    }
    body.extend_from_slice(b"},\"finish_reason\":\"");
    body.extend_from_slice(reason.as_bytes());
    body.extend_from_slice(b"\"}],\"usage\":");
    body.extend_from_slice(usage.as_bytes());
    body.push(b'}');
    Some(ChatReply { body, usage, lone })
}

fn finish_reason(reason: &Node<'_>) -> Option<&'static str> {
    Some(match &*reason.str()?.text() {
        "end_turn" | "stop_sequence" => "stop",
        "max_tokens" | "model_context_window_exceeded" => "length",
        "tool_use" => "tool_calls",
        "refusal" => "content_filter",
        _ => return None,
    })
}

fn is_thinking(kind: &Node<'_>) -> bool {
    kind.is("thinking") || kind.is("redacted_thinking")
}

/// Private reasoning is checked and never shown.
fn check_thinking(block: &Node<'_>, streaming: bool) -> Option<()> {
    if block.get("type")?.is("redacted_thinking") {
        return block.get("data")?.str().map(drop);
    }
    block.get("thinking")?.str()?;
    match block.get("signature") {
        // In a stream it can arrive in an event of its own.
        None if streaming => Some(()),
        signature => signature?.str().map(drop),
    }
}

/// `json.dumps` refuses NaN and infinities.
fn is_finite(value: &Node<'_>) -> bool {
    match (value.array(), value.object()) {
        (Some(items), _) => items.iter().all(is_finite),
        (_, Some(members)) => members.iter().all(|(_, value)| is_finite(value)),
        _ => value.int().is_some() || value.number().is_none_or(f64::is_finite),
    }
}

/// A Chat tool call. Only streams number them.
fn call(block: &Node<'_>, index: Option<usize>, arguments: &str, out: &mut Vec<u8>) -> Option<()> {
    let id = block.get("id")?.str().filter(|id| is_call_id(&id.text()))?;
    let name = block.get("name")?.str().filter(|name| is_name(&name.text()))?;
    out.push(b'{');
    if let Some(index) = index {
        out.extend_from_slice(format!("\"index\":{index},").as_bytes());
    }
    out.extend_from_slice(b"\"id\":");
    id.write(out);
    out.extend_from_slice(b",\"type\":\"function\",\"function\":{\"name\":");
    name.write(out);
    out.extend_from_slice(b",\"arguments\":");
    quote(arguments, out);
    out.extend_from_slice(b"}}");
    Some(())
}

/// The content block that is open.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    None,
    Text,
    /// `args` once the provider sent a part of the arguments.
    Tool {
        args: bool,
    },
    Thinking,
    /// The signature is the last part of a thinking block.
    Signed,
    Redacted,
}

/// Why an event can't be translated.
enum Bad {
    Invalid,
    Reported(GatewayError),
}

/// Refuse when Python would raise.
fn need<T>(value: Option<T>) -> Result<T, Bad> {
    value.ok_or(Bad::Invalid)
}

fn ensure(fine: bool) -> Result<(), Bad> {
    if fine { Ok(()) } else { Err(Bad::Invalid) }
}

struct ClaudeStream {
    cx: Context,
    status: u16,
    events: SseEvents,
    /// `{"object":...,"id":"...",` once the message has begun.
    head: Vec<u8>,
    started: bool,
    usage: Merged,
    index: usize,
    calls: usize,
    block: Block,
    reason: Option<&'static str>,
    stopped: bool,
    /// Every counter so far was consistent.
    clean: bool,
}

impl ClaudeStream {
    fn new(cx: Context, status: u16) -> Self {
        let mut head = b"data: {\"object\":\"chat.completion.chunk\",\"created\":".to_vec();
        head.extend_from_slice(cx.now.to_string().as_bytes());
        head.extend_from_slice(b",\"model\":");
        quote(&cx.alias, &mut head);
        Self {
            cx,
            status,
            events: SseEvents::new(),
            head,
            started: false,
            usage: Merged::default(),
            index: 0,
            calls: 0,
            block: Block::None,
            reason: None,
            stopped: false,
            clean: true,
        }
    }

    /// One chunk whose delta is written by `delta`.
    fn delta(
        &self,
        out: &mut Vec<u8>,
        delta: impl FnOnce(&mut Vec<u8>) -> Option<()>,
    ) -> Option<()> {
        out.extend_from_slice(&self.head);
        out.extend_from_slice(b",\"choices\":[{\"index\":0,\"delta\":{");
        delta(out)?;
        out.extend_from_slice(b"},\"finish_reason\":");
        match self.reason {
            Some(reason) => quote(reason, out),
            None => out.extend_from_slice(b"null"),
        }
        out.extend_from_slice(b"}]}\n\n");
        Some(())
    }

    fn string(
        &self,
        out: &mut Vec<u8>,
        before: &str,
        text: &json::Str<'_>,
        after: &str,
    ) -> Result<(), Bad> {
        ensure(!text.lone)?;
        need(self.delta(out, |out| {
            out.extend_from_slice(before.as_bytes());
            text.write(out);
            out.extend_from_slice(after.as_bytes());
            Some(())
        }))
    }

    fn arguments_head(&self) -> String {
        format!(
            "\"tool_calls\":[{{\"index\":{},\"function\":{{\"arguments\":",
            self.calls.saturating_sub(1)
        )
    }

    /// Translate one event. After an error, `out` is as it was.
    fn event(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let before = out.len();
        self.translate(frame, out).map_err(|bad| {
            out.truncate(before);
            match bad {
                Bad::Invalid => GatewayError::reply_rejected("Invalid Anthropic stream"),
                Bad::Reported(error) => error,
            }
        })
    }

    fn translate(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), Bad> {
        let blank = |c: &u8| matches!(c, b' ' | 9..=13);
        if self.stopped && !frame.raw.iter().all(blank) {
            self.clean = false;
        }
        let Some(data) = frame.data().filter(|data| !data.is_empty()) else { return Ok(()) };
        let text = String::from_utf8_lossy(&data);
        let doc = need(json::parse(&text))?;
        let event = &doc.root;
        let kind = need(event.get("type"))?;
        let is_delta = kind.is("message_delta");
        self.clean &= event.get("error").is_none() && (is_delta || event.get("usage").is_none());
        if kind.is("error") {
            return Err(Bad::Reported(self.reported(need(event.get("error"))?)?));
        }
        if kind.is("ping") {
            return Ok(());
        }
        ensure(!self.stopped)?;
        if kind.is("message_start") {
            return self.start(need(event.get("message"))?, out);
        }
        ensure(self.started)?;
        if kind.is("message_stop") {
            ensure(self.reason.is_some())?;
            self.stopped = true;
            return Ok(());
        }
        ensure(self.reason.is_none())?;
        if is_delta {
            return self.close(event, out);
        }
        let index = need(event.get("index").and_then(Node::int))?;
        ensure(index.parse() == Ok(self.index))?;
        if kind.is("content_block_start") {
            ensure(self.block == Block::None)?;
            return self.open(need(event.get("content_block"))?, out);
        }
        ensure(self.block != Block::None)?;
        if kind.is("content_block_stop") {
            let empty = self.block == Block::Tool { args: false };
            self.block = Block::None;
            self.index += 1;
            if empty {
                let before = self.arguments_head();
                let text = need(json::parse(r#""{}""#))?;
                return self.string(out, &before, need(text.root.str())?, "}}]");
            }
            return Ok(());
        }
        ensure(kind.is("content_block_delta"))?;
        self.part(need(event.get("delta"))?, out)
    }

    /// The provider's own error event.
    fn reported(&self, error: &Node<'_>) -> Result<GatewayError, Bad> {
        need(error.object())?;
        let kind = error.get("type");
        // Python can't look up a list or an object.
        ensure(!kind.is_some_and(|k| k.array().is_some() || k.object().is_some()))?;
        let kind = kind.and_then(Node::str).map(json::Str::text);
        let status = match kind.as_deref() {
            Some("overloaded_error") => 529,
            Some("rate_limit_error") => 429,
            Some("invalid_request_error") => 400,
            Some("authentication_error") => 401,
            Some("permission_error") => 403,
            _ => 502,
        };
        let message = error
            .get("message")
            .filter(|m| m.truthy())
            .map_or_else(|| "Anthropic stream error".to_owned(), Node::python_str);
        Ok(GatewayError::provider(status, mask(&message, [self.cx.key.expose()])))
    }

    fn start(&mut self, message: &Node<'_>, out: &mut Vec<u8>) -> Result<(), Bad> {
        ensure(!self.started)?;
        let id = need(message.get("id").and_then(Node::str).filter(|id| !id.raw.is_empty()))?;
        let usage = need(message.get("usage").filter(|u| u.object().is_some()))?;
        ensure(!id.lone)?;
        self.started = true;
        self.head.extend_from_slice(b",\"id\":");
        id.write(&mut self.head);
        self.usage.update(usage);
        self.clean &= usage::is_opening(usage);
        need(self.delta(out, |out| {
            out.extend_from_slice(b"\"role\":\"assistant\"");
            Some(())
        }))
    }

    /// `message_delta`: the reason and the final counters.
    fn close(&mut self, event: &Node<'_>, out: &mut Vec<u8>) -> Result<(), Bad> {
        let usage = event.get("usage");
        ensure(self.block == Block::None && usage.is_none_or(|u| u.object().is_some()))?;
        if self.clean {
            let old = self.usage.text();
            let old = need(json::parse(&old))?;
            self.clean = match usage {
                Some(usage) => need(usage::follows(&old.root, usage))?,
                None => false,
            };
        }
        if let Some(usage) = usage {
            self.usage.update(usage);
        }
        let reason = event.get("delta").and_then(|d| d.get("stop_reason"));
        self.reason = Some(need(reason.and_then(finish_reason))?);
        ensure(self.reason != Some("tool_calls") || self.calls > 0)?;
        need(self.delta(out, |_| Some(())))
    }

    fn open(&mut self, block: &Node<'_>, out: &mut Vec<u8>) -> Result<(), Bad> {
        let kind = need(block.get("type"))?;
        if kind.is("text") {
            self.block = Block::Text;
            let text = need(block.get("text").and_then(Node::str))?;
            if text.raw.is_empty() {
                return Ok(());
            }
            return self.string(out, "\"content\":", text, "");
        }
        if self.cx.hide_thinking && is_thinking(kind) {
            need(check_thinking(block, true))?;
            self.block = if kind.is("thinking") { Block::Thinking } else { Block::Redacted };
            return Ok(());
        }
        let input = block.get("input");
        let empty = input.is_none_or(|i| i.object().is_some_and(<[_]>::is_empty));
        ensure(kind.is("tool_use") && empty)?;
        self.block = Block::Tool { args: false };
        self.calls += 1;
        need(self.delta(out, |out| {
            out.extend_from_slice(b"\"tool_calls\":[");
            call(block, Some(self.calls - 1), "", out)?;
            out.push(b']');
            Some(())
        }))
    }

    fn part(&mut self, delta: &Node<'_>, out: &mut Vec<u8>) -> Result<(), Bad> {
        let kind = need(delta.get("type"))?;
        let text = |name: &str| need(delta.get(name).and_then(Node::str));
        match self.block {
            Block::Text => {
                ensure(kind.is("text_delta"))?;
                self.string(out, "\"content\":", text("text")?, "")
            }
            Block::Thinking if kind.is("signature_delta") => {
                text("signature")?;
                self.block = Block::Signed;
                Ok(())
            }
            Block::Thinking => {
                ensure(kind.is("thinking_delta"))?;
                text("thinking").map(drop)
            }
            Block::Tool { args } => {
                ensure(kind.is("input_json_delta"))?;
                let part = text("partial_json")?;
                self.block = Block::Tool { args: args || !part.raw.is_empty() };
                self.string(out, &self.arguments_head(), part, "}}]")
            }
            Block::None | Block::Signed | Block::Redacted => Err(Bad::Invalid),
        }
    }

    /// The end of the stream, for `finish`.
    fn end(&mut self, out: &mut Vec<u8>) -> Result<Proof, GatewayError> {
        let invalid = || GatewayError::reply_rejected("Invalid or incomplete Anthropic stream");
        // An event that the provider didn't terminate is read but never trusted.
        let complete = self.stopped;
        if let Some(tail) = self.events.finish() {
            self.translate(SseFrame { raw: &tail }, out).map_err(|bad| match bad {
                Bad::Invalid => invalid(),
                Bad::Reported(error) => error,
            })?;
        }
        let trusted = complete && self.clean;
        if !self.stopped {
            return Err(invalid());
        }
        let mut proof = Proof::Unknown;
        if self.cx.include_usage || trusted {
            let merged = self.usage.text();
            let usage = json::parse(&merged).and_then(|doc| usage::chat_usage(&doc.root));
            let usage = usage.ok_or_else(invalid)?;
            if self.cx.include_usage {
                out.extend_from_slice(&self.head);
                out.extend_from_slice(b",\"choices\":[],\"usage\":");
                out.extend_from_slice(usage.as_bytes());
                out.extend_from_slice(b"}\n\n");
            }
            if trusted {
                proof = usage::proof(self.cx.family, usage.as_bytes());
            }
        }
        out.extend_from_slice(b"data: [DONE]\n\n");
        Ok(proof)
    }
}

impl StreamStage for ClaudeStream {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        // Lend the buffer out, so the events can change the rest of `self`.
        let mut events = std::mem::take(&mut self.events);
        let mut result = Ok(());
        let framed = events.feed(chunk, |frame| {
            if result.is_ok() {
                result = self.event(frame, out);
            }
        });
        self.events = events;
        framed.and(result)
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let before = out.len();
        let proof = self.end(out).inspect_err(|_| out.truncate(before))?;
        Ok(Outcome { state: State::Complete, status: Some(self.status), proof })
    }

    /// Nothing: the gateway cuts the connection, so the client can't take the reply for whole.
    fn failure(&mut self, _error: &GatewayError, _out: &mut Vec<u8>) {}
}
