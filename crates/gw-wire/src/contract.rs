//! Rejects tool calls in a reply to a request that declared no tools.
//!
//! Empty content, unusual finish reasons and refusals are all valid. A stream is held back
//! only until its first meaningful delta, because the first event may just name the speaker.
//! Until then nothing was sent, so the caller can still answer with an error or try another
//! provider. This is Python's enforce mode; `off` and `observe` were dropped (D8).

use crate::markers::{MARKERS, found};
use crate::scan::{Want, project, truthy};
use crate::strip;
use gw_types::{GatewayError, Value};

/// `code` of the error and of the metric.
pub const UNREQUESTED_TOOL_CALLS: &str = "unrequested_tool_calls";
/// A stream that sends nothing meaningful for this many events is released unjudged.
const PEEK_MAX_EVENTS: u64 = 16;
/// The same in bytes.
const PEEK_MAX_BYTES: u64 = 32 * 1024;
/// How much further a rejected stream is read to learn its cost.
const DRAIN_MAX_EVENTS: u64 = 64;
/// The most of one unfinished line that is kept.
const MAX_PENDING_LINE: usize = 256 * 1024;

const USAGE_AND_CHOICES: Want = Want::Of(&[
    ("usage", Want::All),
    (
        "choices",
        Want::Each(&Want::Of(&[
            (
                "delta",
                Want::Of(&[
                    ("tool_calls", Want::Stub),
                    ("function_call", Want::Stub),
                    ("content", Want::Stub),
                    ("reasoning_content", Want::Stub),
                    ("reasoning", Want::Stub),
                ]),
            ),
            ("finish_reason", Want::Stub),
        ])),
    ),
]);

/// True if the request offered the model any tool, or a legacy function.
pub fn declares_tools(request: &Value) -> bool {
    truthy(request.get("tools")) || truthy(request.get("functions"))
}

/// True if a buffered Chat reply calls a tool although the request declared none.
pub fn completion_violates(tools_declared: bool, body: &Value) -> bool {
    let choices = body.get("choices").and_then(Value::as_array).unwrap_or_default();
    !tools_declared
        && choices.iter().filter_map(|choice| choice.get("message")).any(|message| {
            truthy(message.get("tool_calls")) || truthy(message.get("function_call"))
        })
}

/// The 502 for a broken contract. It says nothing about the health of the provider, and it
/// never quotes the reply: a tool name can echo private input.
pub fn violation_error() -> GatewayError {
    GatewayError {
        code: Some("upstream_contract_violation".into()),
        ..GatewayError::reply_rejected(format!(
            "upstream reply broke the request contract ({UNREQUESTED_TOOL_CALLS}): \
             the reply calls a tool but the request declared no tools"
        ))
    }
}

/// What to do after a chunk.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// Nothing may be sent yet. The chunk is kept.
    Hold,
    /// `out` holds what may be sent now.
    Forward,
    /// The same, and a forbidden tool call was found too late to stop it. Reported once.
    /// Count it as `mid_stream`.
    ForwardViolation,
    /// Send nothing. Read on with [`drain`](ReplyContract::drain), then fail with
    /// [`violation_error`].
    Reject,
}

/// Checks one Chat stream.
///
/// A whole chunk is judged before any of it is sent. A tool call that shares a chunk with the
/// first content is therefore still rejected, as in Python.
#[derive(Debug)]
pub struct ReplyContract {
    tools: bool,
    held: Vec<u8>,
    line: Vec<u8>,
    events: u64,
    bytes: u64,
    released: bool,
    reported: bool,
    rejected: bool,
    usage: Option<Value>,
    /// Usage known when the violation was found.
    first_usage: Option<Value>,
    drain_until: u64,
}

impl ReplyContract {
    /// For one request.
    pub fn new(tools_declared: bool) -> Self {
        Self {
            tools: tools_declared,
            held: Vec::new(),
            line: Vec::new(),
            events: 0,
            bytes: 0,
            released: false,
            reported: false,
            rejected: false,
            usage: None,
            first_usage: None,
            drain_until: 0,
        }
    }

    /// Check a chunk, cut anywhere, and append to `out` what may be sent.
    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Verdict {
        if self.rejected {
            return Verdict::Reject;
        }
        let was_released = self.released;
        // With declared tools nothing found later could matter.
        let found = !(self.tools && was_released) && self.scan(chunk);
        if was_released {
            out.extend_from_slice(chunk);
            return if found { Verdict::ForwardViolation } else { Verdict::Forward };
        }
        if found {
            self.rejected = true;
            self.held = Vec::new();
            self.drain_until = self.events.saturating_add(DRAIN_MAX_EVENTS);
            return Verdict::Reject;
        }
        if !self.released {
            self.held.extend_from_slice(chunk);
            return Verdict::Hold;
        }
        out.append(&mut self.held);
        out.extend_from_slice(chunk);
        Verdict::Forward
    }

    /// The provider's stream ended by itself. A stream without any meaningful delta is valid.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        out.append(&mut self.held);
    }

    /// After a rejection, read one more chunk for its usage. False once that is enough.
    /// Stop after five seconds in any case, and when the stream ends or fails.
    pub fn drain(&mut self, chunk: &[u8]) -> bool {
        self.scan(chunk);
        self.events < self.drain_until && self.usage.is_none()
    }

    /// What the rejected reply reported as its usage, for metering. Not verified.
    pub fn rejected_usage(&self) -> Option<&Value> {
        self.usage.as_ref().filter(|u| truthy(Some(u))).or(self.first_usage.as_ref())
    }

    /// True once bytes may flow.
    pub fn released(&self) -> bool {
        self.released
    }

    /// Returns whether a new violation was found.
    fn scan(&mut self, chunk: &[u8]) -> bool {
        if self.released && self.line.is_empty() && chunk.ends_with(b"\n") && !matters(chunk) {
            return false;
        }
        self.bytes = self.bytes.saturating_add(chunk.len() as u64);
        let mut violation = false;
        let mut rest = chunk;
        while let Some(end) = memchr::memchr(b'\n', rest) {
            let (line, tail) = rest.split_at(end);
            rest = tail.get(1..).unwrap_or_default();
            if self.line.is_empty() {
                violation |= self.read(line);
            } else {
                let mut whole = std::mem::take(&mut self.line);
                whole.extend_from_slice(line);
                violation |= self.read(&whole);
            }
        }
        self.line.extend_from_slice(rest);
        if self.line.len() > MAX_PENDING_LINE {
            self.line = Vec::new();
        }
        self.released |= self.events >= PEEK_MAX_EVENTS || self.bytes >= PEEK_MAX_BYTES;
        violation
    }

    fn read(&mut self, line: &[u8]) -> bool {
        let Some(data) = strip(line).strip_prefix(b"data:").map(strip) else { return false };
        if data.is_empty() {
            return false;
        }
        self.events = self.events.saturating_add(1);
        if data == b"[DONE]" {
            self.released = true;
            return false;
        }
        if self.released && !matters(data) {
            return false;
        }
        // Python decodes these bytes strictly, unlike the usage observer.
        let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
        let Some(event) = decodes(data).then(|| project(data, &USAGE_AND_CHOICES)).flatten() else {
            return false;
        };
        if let Some(usage) = event.get("usage").filter(|u| u.as_object().is_some()) {
            self.usage = Some(usage.clone());
        }
        let mut violation = false;
        for choice in event.get("choices").and_then(Value::as_array).unwrap_or_default() {
            let delta = choice.get("delta");
            if choice.as_object().is_none()
                || (truthy(delta) && delta.is_some_and(|d| d.as_object().is_none()))
            {
                continue;
            }
            let has = |name| truthy(delta.and_then(|d| d.get(name)));
            let calls = has("tool_calls") || has("function_call");
            if calls && !self.tools && !self.reported {
                violation = true;
                self.reported = true;
                self.first_usage.clone_from(&self.usage);
            }
            self.released |= calls
                || has("content")
                || has("reasoning_content")
                || has("reasoning")
                || truthy(choice.get("finish_reason"));
        }
        violation
    }
}

/// Once released, only these can matter.
fn matters(text: &[u8]) -> bool {
    let m = &*MARKERS;
    found(&m.tool_calls, text)
        || found(&m.function_call, text)
        // Python reads every event that names `usage`, so it also sees an escaped tool call there.
        || m.reports_usage(text)
        || (found(&m.escape, text) && found(&m.usage, text))
}

/// UTF-8 as Python's `surrogatepass` accepts it: encoded surrogates are allowed.
fn decodes(mut text: &[u8]) -> bool {
    while let Err(error) = std::str::from_utf8(text) {
        match text.get(error.valid_up_to()..) {
            Some([0xed, 0xa0..=0xbf, 0x80..=0xbf, rest @ ..]) => text = rest,
            _ => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROLE: &[u8] =
        b"data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\"}}]}\n\n";
    const TEXT: &[u8] = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\n";
    const CALL: &[u8] = b"data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0}]}}]}\n\n";
    const USAGE: &[u8] = b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3}}\n\n";

    #[test]
    fn holds_only_until_the_first_meaningful_delta() {
        let (mut contract, mut out) = (ReplyContract::new(false), Vec::new());
        assert_eq!(contract.feed(ROLE, &mut out), Verdict::Hold);
        assert!(out.is_empty());
        assert_eq!(contract.feed(TEXT, &mut out), Verdict::Forward);
        assert_eq!(out, [ROLE, TEXT].concat());
        assert_eq!(contract.feed(CALL, &mut out), Verdict::ForwardViolation);
        assert_eq!(contract.feed(CALL, &mut out), Verdict::Forward);
    }

    #[test]
    fn rejects_before_a_byte_is_sent_and_learns_the_cost() {
        let (mut contract, mut out) = (ReplyContract::new(false), Vec::new());
        contract.feed(ROLE, &mut out);
        assert_eq!(contract.feed(CALL, &mut out), Verdict::Reject);
        assert!(contract.drain(TEXT));
        assert!(!contract.drain(USAGE));
        assert!(out.is_empty());
        assert_eq!(
            contract.rejected_usage().unwrap().get("prompt_tokens").unwrap().as_u64(),
            Some(3)
        );
        assert_eq!(contract.feed(TEXT, &mut out), Verdict::Reject);
    }

    #[test]
    fn a_silent_stream_is_released_at_the_bounds_or_at_its_end() {
        let (mut contract, mut out) = (ReplyContract::new(false), Vec::new());
        assert_eq!(
            (0..20).take_while(|_| contract.feed(ROLE, &mut out) == Verdict::Hold).count(),
            15
        );
        assert_eq!(out, ROLE.repeat(16));
        let (mut contract, mut out) = (ReplyContract::new(false), Vec::new());
        assert_eq!(contract.feed(b": ping", &mut out), Verdict::Hold);
        contract.finish(&mut out);
        assert_eq!(out, b": ping");
    }

    #[test]
    fn declared_tools_may_be_called() {
        let (mut contract, mut out) = (ReplyContract::new(true), Vec::new());
        assert_eq!(contract.feed(CALL, &mut out), Verdict::Forward);
    }

    #[test]
    fn surrogates_decode_and_other_bad_bytes_do_not() {
        assert!(decodes(b"a\xed\xa0\x80b\xc3\xa9"));
        for bad in [&b"\xff"[..], b"\xed\xa0", b"\xc3("] {
            assert!(!decodes(bad));
        }
    }
}
