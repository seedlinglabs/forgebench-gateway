//! `streamGenerateContent?alt=sse` to Chat completion events.

use super::usage::{Meta, grounded};
use super::{
    BLOCKED, Message, Reply, among, completion_id, finish_reason, has_block_reason, list, now,
    status_of,
};
use crate::json::{Bad, J, R, obj, parse, s};
use gw_types::{GatewayError, Outcome, Proof, State, StreamStage, mask};
use gw_wire::sse::{SseEvents, SseFrame};
use memchr::memchr_iter;
use std::collections::{BTreeMap, BTreeSet};

/// One stream. Only a clean end after every candidate finished gives `[DONE]`.
pub(super) struct Stream {
    reply: Reply,
    status: u16,
    events: SseEvents,
    created: u64,
    /// The start of every event of ours, once the first event of the provider was read.
    prefix: String,
    /// Tool calls sent so far for each candidate that was seen.
    calls: BTreeMap<u128, u64>,
    ended: BTreeSet<u128>,
    meta: Meta,
    grounded: bool,
    /// Nothing but well-formed events arrived, in an order that leaves no doubt.
    clean: bool,
    /// `[DONE]` arrived, which Gemini doesn't send.
    done: bool,
    /// The last report of usage came with or after the last content and is complete.
    conclusive: bool,
    closed: bool,
}

/// How reading one event can fail.
// One for each stream, never moved around in numbers.
#[allow(clippy::large_enum_variant)]
enum Fault {
    /// Python raised while it took the event apart.
    Malformed,
    Known(GatewayError),
}

impl From<Bad> for Fault {
    fn from(_: Bad) -> Self {
        Self::Malformed
    }
}

fn rejected(message: &str) -> Fault {
    Fault::Known(GatewayError::reply_rejected(message))
}

/// Lines a server-sent event may have. A lone carriage return would end a line for others.
fn proper(raw: &[u8]) -> bool {
    let mut from = 0;
    memchr_iter(b'\n', raw).chain([raw.len()]).all(|end| {
        let line = &raw[from..end];
        from = end + 1;
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let names: [&[u8]; 5] = [b":", b"data:", b"event:", b"id:", b"retry:"];
        (line.is_empty() || names.iter().any(|name| line.starts_with(name)))
            && memchr::memchr(b'\r', line).is_none()
    })
}

impl Stream {
    pub(super) fn new(reply: Reply, status: u16) -> Self {
        Self {
            reply,
            status,
            events: SseEvents::new(),
            created: now(),
            prefix: String::new(),
            calls: BTreeMap::new(),
            ended: BTreeSet::new(),
            meta: Meta::default(),
            grounded: false,
            clean: true,
            done: false,
            conclusive: false,
            closed: false,
        }
    }

    /// Every candidate that was seen has finished.
    fn over(&self) -> bool {
        !self.ended.is_empty() && self.ended.len() == self.calls.len()
    }

    fn read(&mut self, raw: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        self.event(raw, out).map_err(|fault| {
            self.closed = true;
            match fault {
                Fault::Malformed => GatewayError::reply_rejected("malformed Gemini stream event"),
                Fault::Known(error) => error,
            }
        })
    }

    fn event(&mut self, raw: &[u8], out: &mut Vec<u8>) -> Result<(), Fault> {
        // Translation tolerates stray lines and broken text. The proof doesn't.
        self.clean &= proper(raw) && simdutf8::basic::from_utf8(raw).is_ok();
        let Some(data) = (SseFrame { raw }).data() else { return Ok(()) };
        self.clean &= !self.done && !data.is_empty();
        if data.is_empty() {
            return Ok(());
        }
        if *data == *b"[DONE]" {
            self.done = true;
            return Ok(());
        }
        let text = String::from_utf8_lossy(&data);
        let body = match parse(&text) {
            Ok(body @ J::Obj(_)) => body,
            _ => return Err(rejected("invalid Gemini SSE payload")),
        };
        self.observe(&body)?;
        self.translate(&body, out)
    }

    /// Whether this event leaves the usage in doubt.
    fn observe(&mut self, body: &J<'_>) -> R<()> {
        let feedback = matches!(body.get("promptFeedback")?, Some(J::Obj(_)));
        if body.full("candidates")?.is_some() || feedback && has_block_reason(body)? {
            self.clean &= !self.over();
            self.conclusive = false;
        }
        if let Some(meta) = body.get("usageMetadata")? {
            // A second final report must not replace the first, even if it adds up.
            self.clean &= !(self.conclusive && self.over());
            self.conclusive = Meta::read(meta).is_some_and(|meta| meta.conclusive(&self.meta));
        }
        Ok(())
    }

    fn translate(&mut self, body: &J<'_>, out: &mut Vec<u8>) -> Result<(), Fault> {
        if let Some(error) = body.get("error")? {
            return Err(Fault::Known(self.error(error)));
        }
        if self.prefix.is_empty() {
            self.prefix.push_str("data: {\"object\":\"chat.completion.chunk\",\"id\":");
            match body.full("responseId")? {
                Some(id) => id.write_ascii(&mut self.prefix)?,
                None => self.prefix.push_str(&format!("\"{}\"", completion_id())),
            }
            if let Some(version) = body.full("modelVersion")? {
                // The alias replaces it, but Python splits it first.
                version.str()?;
            }
            let (created, alias) = (self.created, &self.reply.alias);
            self.prefix
                .push_str(&format!(",\"created\":{created},\"model\":{alias},\"choices\":["));
        }
        if let Some(meta) = body.full("usageMetadata")? {
            self.meta.update(&Meta::read(meta).ok_or(Bad)?);
        }
        // Search evidence can come before the final counters.
        self.grounded = self.grounded || grounded(body)?;
        let blocked;
        let candidates = if has_block_reason(body)? {
            blocked = [obj([("finishReason", s("SAFETY"))])];
            &blocked[..]
        } else {
            list(body, "candidates")?
        };
        let mut text = String::new();
        for (position, candidate) in (0..).zip(candidates) {
            self.choice(candidate, position, &mut text)?;
        }
        if !text.is_empty() {
            out.extend_from_slice(self.prefix.as_bytes());
            out.extend_from_slice(text.as_bytes());
            out.extend_from_slice(b"]}\n\n");
        }
        Ok(())
    }

    fn error(&self, error: &J<'_>) -> GatewayError {
        let detail = match error {
            J::Obj(_) => error.full("message").ok().flatten(),
            other => Some(other).filter(|other| other.truthy()),
        };
        let detail = detail.map_or_else(
            || "Gemini stream error".to_owned(),
            |detail| detail.display().decode().into_owned(),
        );
        let status = if let J::Obj(_) = error { status_of(error) } else { 502 };
        GatewayError::provider(status, mask(&detail, [self.reply.key.expose()]))
    }

    fn choice(&mut self, candidate: &J<'_>, position: u128, out: &mut String) -> Result<(), Fault> {
        let index = match candidate.get("index")? {
            None => position,
            Some(index) => match index.int() {
                Some("-0") => 0,
                digits => digits
                    .and_then(|digits| digits.parse().ok())
                    .ok_or_else(|| rejected("invalid Gemini candidate index"))?,
            },
        };
        let given = candidate.get("finishReason")?;
        let native = given.filter(|reason| reason.truthy());
        let parts = match candidate.full("content")? {
            Some(content) => content.full("parts")?,
            None => None,
        };
        if parts.is_none() && native.is_none() {
            return Ok(());
        }
        if self.ended.contains(&index) {
            return Err(rejected("Gemini candidate continued after finish"));
        }
        // The text of a blocked candidate is never read.
        let hidden = among(given, &[&BLOCKED])?;
        let parts = parts.filter(|_| !hidden).map_or(Ok(&[][..]), J::arr)?;
        let message = Message::read(parts)?;
        let seen = self.calls.get(&index).copied();
        let offset = seen.unwrap_or(0);
        let total = offset + message.calls.len() as u64;
        self.calls.insert(index, total);
        let mut reason = None;
        if let Some(native) = native {
            let text = if let J::Str(text) = native { text.decode() } else { "".into() };
            if text.trim().is_empty() || text == "FINISH_REASON_UNSPECIFIED" {
                self.clean = false;
            }
            self.ended.insert(index);
            let tools = total > 0 && !hidden;
            reason = Some(finish_reason(Some(native), tools)?);
        }
        if !out.is_empty() {
            out.push(',');
        }
        out.push_str(&format!("{{\"index\":{index},\"delta\":{{"));
        message.write(out, seen.is_none(), offset, false)?;
        out.push_str("},\"finish_reason\":");
        reason.map_or(J::Null, s).write(out)?;
        out.push('}');
        Ok(())
    }
}

impl Stream {
    fn end(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let status = Some(self.status);
        if self.closed {
            return Ok(Outcome { state: State::Interrupted, status, proof: Proof::Unknown });
        }
        self.closed = true;
        if let Some(tail) = self.events.finish() {
            self.clean = false;
            self.read(&tail, out)?;
        }
        if !self.over() {
            return Err(GatewayError::reply_rejected("Gemini stream ended before finishReason"));
        }
        let usage = self
            .meta
            .usage(self.grounded)
            .map_err(|_| GatewayError::reply_rejected("malformed Gemini stream event"))?;
        let mut proof = Proof::Unknown;
        if let Some(usage) = usage {
            let mut text = String::new();
            usage.write(&mut text);
            out.extend_from_slice(self.prefix.as_bytes());
            out.extend_from_slice(b"],\"usage\":");
            out.extend_from_slice(text.as_bytes());
            out.extend_from_slice(b"}\n\n");
            if self.clean && self.conclusive {
                proof = usage.proof();
            }
        }
        out.extend_from_slice(b"data: [DONE]\n\n");
        Ok(Outcome { state: State::Complete, status, proof })
    }
}

impl StreamStage for Stream {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.closed {
            return Ok(());
        }
        let mut events = std::mem::take(&mut self.events);
        let mut result = Ok(());
        let fed = events.feed(chunk, |frame| {
            // What came before a broken event still goes out. Nothing after it does.
            if result.is_ok() {
                result = self.read(frame.raw, out);
            }
        });
        self.events = events;
        self.closed |= fed.is_err();
        fed.and(result)
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let start = out.len();
        let result = self.end(out);
        if result.is_err() {
            // An event without its blank line never goes out alone.
            out.truncate(start);
        }
        result
    }

    /// Python breaks off the connection without another byte.
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {
        self.closed = true;
    }
}
