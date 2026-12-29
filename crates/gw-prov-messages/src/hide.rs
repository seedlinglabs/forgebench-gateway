//! Keys in what the provider says about a failure.
//!
//! Python passes errors inside a 2xx on as they are. A provider or a proxy that quotes the
//! request in one would show the operator's key to the client, so both kinds are masked here.
//! Content is never changed.

use crate::json::{Node, Parsed, parse};
use gw_types::{GatewayError, PyStyle, Secret, Value, mask, py_dumps};
use memchr::memmem::Finder;
use std::sync::LazyLock;

/// As in `gw-wire`, for one line.
const MAX_LINE: usize = gw_wire::sse::MAX_PENDING;

struct Markers {
    error: Finder<'static>,
    /// An escaped ASCII letter, which could spell it.
    escaped: Finder<'static>,
}

static MARKERS: LazyLock<Markers> =
    LazyLock::new(|| Markers { error: Finder::new("error"), escaped: Finder::new("\\u00") });

fn marked(text: &[u8]) -> bool {
    MARKERS.error.find(text).is_some() || MARKERS.escaped.find(text).is_some()
}

/// How the types of the events begin that tell of no failure. Clients take an event by its type, so
/// an `error` beside one of these means nothing to them.
const ORDINARY: [&[u8]; 3] = [b"content_", b"message_", b"ping"];

/// Whether this line, or the start of one, is no part of an error whatever follows.
fn ordinary(line: &[u8]) -> bool {
    if let Some(name) = line.strip_prefix(b"event:") {
        let name = name.trim_ascii_start();
        return !name.starts_with(b"error") && !b"error".starts_with(name);
    }
    let data = line.strip_prefix(b"data:").map(<[u8]>::trim_ascii_start);
    let kind = data.and_then(|data| data.strip_prefix(b"{\"type\":"));
    let kind = kind.and_then(|kind| kind.trim_ascii_start().strip_prefix(b"\""));
    kind.is_some_and(|kind| ORDINARY.iter().any(|start| kind.starts_with(start)))
}

/// It reports a failure, whatever else it holds.
pub(crate) fn reports(root: &Node<'_>) -> bool {
    root.some("error").is_some() || root.get("type").is_some_and(|kind| kind.is("error"))
}

/// Mask every text in a value, names too. An edit of its JSON could break an escape.
fn hide(value: &mut Value, key: &str) {
    match value {
        Value::String(text) => *text = mask(text, [key]),
        Value::Array(items) => items.iter_mut().for_each(|item| hide(item, key)),
        Value::Object(members) => {
            for (name, member) in members {
                *name = mask(name, [key]);
                hide(member, key);
            }
        }
        _ => {}
    }
}

/// The value without keys, or `None` if it holds none. Of a message that also reports an error,
/// only the error is looked at.
pub(crate) fn hidden(node: &Node<'_>, key: &str) -> Option<Value> {
    let value = node.value(&|_, _| false);
    let mut masked = value.clone();
    match &mut masked {
        Value::Object(members) if node.get("type").is_some_and(|kind| kind.is("message")) => {
            members.iter_mut().filter(|(name, _)| name == "error").for_each(|(_, e)| hide(e, key));
        }
        all => hide(all, key),
    }
    (masked != value).then_some(masked)
}

/// A stream whose error events hold no key.
///
/// Works by lines, so the result doesn't depend on how the stream was cut. An unfinished line that
/// could still be part of an error waits for its end. No client reads it earlier either.
pub(crate) struct Errors {
    key: Secret,
    line: Vec<u8>,
    /// The start of the open line has gone on, and the rest may too.
    passed: bool,
    /// The open event is named `error`.
    failed: bool,
}

impl Errors {
    pub fn new(key: Secret) -> Self {
        Self { key, line: Vec::new(), passed: false, failed: false }
    }

    pub fn feed(&mut self, mut bytes: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.line.is_empty() && !self.failed && bytes.ends_with(b"\n") && !marked(bytes) {
            self.passed = false;
            out.extend_from_slice(bytes);
            return Ok(());
        }
        if self.passed {
            let end = memchr::memchr(b'\n', bytes).map(|i| i + 1);
            let (rest, next) = bytes.split_at(end.unwrap_or(bytes.len()));
            out.extend_from_slice(rest);
            self.passed = end.is_none();
            bytes = next;
        }
        while let Some(end) = memchr::memchr(b'\n', bytes) {
            let (line, rest) = bytes.split_at(end + 1);
            bytes = rest;
            if self.line.is_empty() {
                self.line(line, out);
            } else {
                let mut whole = std::mem::take(&mut self.line);
                whole.extend_from_slice(line);
                self.line(&whole, out);
            }
        }
        if self.line.len() + bytes.len() > MAX_LINE {
            return Err(GatewayError::reply_rejected(
                "provider SSE event exceeds the buffer limit",
            ));
        }
        self.line.extend_from_slice(bytes);
        if !self.failed && ordinary(&self.line) {
            out.append(&mut self.line);
            self.passed = true;
        }
        Ok(())
    }

    /// The stream ended by itself, perhaps without a line end.
    pub fn finish(&mut self, out: &mut Vec<u8>) {
        let tail = std::mem::take(&mut self.line);
        self.line(&tail, out);
    }

    fn line(&mut self, line: &[u8], out: &mut Vec<u8>) {
        if matches!(line, b"\n" | b"\r\n") {
            self.failed = false;
        } else if !self.failed && (ordinary(line) || !marked(line)) {
            out.extend_from_slice(line);
            return;
        }
        // Some clients end lines at a CR too.
        for part in line.split_inclusive(|b| *b == b'\r') {
            self.part(part, out);
        }
    }

    fn part(&mut self, part: &[u8], out: &mut Vec<u8>) {
        if let Some(name) = part.strip_prefix(b"event:") {
            self.failed = name.trim_ascii() == b"error";
        }
        let from = part.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(part.len());
        let text = part.get(from..).unwrap_or_default();
        // A reply that is no stream at all has no field name.
        let (field, data) = match text.strip_prefix(b"data:") {
            Some(data) => (&b"data: "[..], Some(data)),
            None => (&b""[..], Some(text).filter(|text| text.starts_with(b"{"))),
        };
        let end = part.len() - part.iter().rev().take_while(|b| matches!(b, b'\r' | b'\n')).count();
        if let Some(data) = data.map(<[u8]>::trim_ascii)
            && let Ok(Parsed { root, odd: false, .. }) = parse(data)
        {
            if !self.failed && !reports(&root) {
                return out.extend_from_slice(part);
            }
            if std::str::from_utf8(data).is_ok() {
                let Some(value) = hidden(&root, self.key.expose()) else {
                    return out.extend_from_slice(part);
                };
                // Depth and numbers were checked, so this can't fail.
                let text = py_dumps(&value, PyStyle::CompactUnicode).unwrap_or_default();
                out.extend_from_slice(part.get(..from).unwrap_or_default());
                out.extend_from_slice(field);
                out.extend_from_slice(text.as_bytes());
                return out.extend_from_slice(part.get(end..).unwrap_or_default());
            }
        }
        // Not JSON, or only a piece of it.
        let text = String::from_utf8_lossy(part);
        let shown = mask(&text, [self.key.expose()]);
        out.extend_from_slice(if shown == *text { part } else { shown.as_bytes() });
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    const KEY: &str = "private/key+1";

    fn run(text: &str, size: usize) -> String {
        let (mut stage, mut out) = (Errors::new(Secret::new(KEY)), Vec::new());
        text.as_bytes().chunks(size).for_each(|chunk| stage.feed(chunk, &mut out).unwrap());
        stage.finish(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn errors_lose_their_keys_and_nothing_else_changes() {
        for (text, want) in [
            (
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"bad private\\/key+1\"}}\n\n",
                "event: error\ndata: {\"type\":\"error\",\"error\":{\"message\":\"bad ***\"}}\n\n",
            ),
            (
                "data: {\"type\":\"\\u0065rror\",\"a\":[\"sk-0123456789\", 1.5]}\r\n\r\n",
                "data: {\"type\":\"error\",\"a\":[\"***\",1.5]}\r\n\r\n",
            ),
            ("{\"error\":\"private/key+1\"}\n", "{\"error\":\"***\"}\n"),
            ("event:error\rdata: private/key+1\r\r\n", "event:error\rdata: ***\r\r\n"),
            ("event: error\ndata: \"private/key+1", "event: error\ndata: \"***"),
            (
                "event: error\ndata: {\"message\":\ndata: \"private/key+1\"}\n\n",
                "event: error\ndata: {\"message\":\ndata: \"***\"}\n\n",
            ),
        ] {
            for size in [1, 7, text.len()] {
                assert_eq!(run(text, size), want, "{size}");
            }
        }
        let same = "{\"type\":\"message\",\"text\":\"\\u0001 private/key+1\"}\nevent: error\ndata: { \"type\" : \"error\" }\n\nevent: x\ndata: {\"text\":\"an error, private/key+1\"}\n\n: error\n\ndata: tail";
        for size in [1, 7, same.len()] {
            assert_eq!(run(same, size), same);
        }
    }
}
