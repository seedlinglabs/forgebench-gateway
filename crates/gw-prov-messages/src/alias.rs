//! Puts the client's name for the model into the first event of a stream.

use crate::json::{Kind, parse};
use memchr::{memchr_iter, memmem};

/// The most that is held back while the first event has not come.
const MAX_HELD: usize = 65536;

/// Works on events until `message_start` has passed. After that the stream needs no work.
#[derive(Debug)]
pub(crate) struct Alias {
    /// As JSON.
    name: Vec<u8>,
    held: Vec<u8>,
}

/// The end of the first blank line in `text`. `from` skips what was searched before.
fn event_end(text: &[u8], from: usize) -> Option<usize> {
    memchr_iter(b'\n', text.get(from..)?).map(|i| from + i).find_map(|i| {
        let before = text.get(..i)?;
        let before = before.strip_suffix(b"\r").unwrap_or(before);
        before.ends_with(b"\n").then_some(i + 1)
    })
}

impl Alias {
    pub fn new(name: Vec<u8>) -> Self {
        Self { name, held: Vec::new() }
    }

    /// Append what may go on. True if this stage has nothing left to do.
    pub fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> bool {
        // The line before a new line end can start in the last bytes that were held.
        let mut from = self.held.len().saturating_sub(3);
        self.held.extend_from_slice(chunk);
        let mut start = 0;
        let mut done = false;
        while let Some(end) = event_end(&self.held[start..], from) {
            let raw = &self.held[start..start + end];
            (start, from) = (start + end, 0);
            match rename(raw, &self.name) {
                Some(Rename::At(model, len)) => {
                    out.extend_from_slice(&raw[..model]);
                    out.extend_from_slice(&self.name);
                    out.extend_from_slice(&raw[model + len..]);
                    done = true;
                }
                Some(Rename::Same) => {
                    out.extend_from_slice(raw);
                    done = true;
                }
                None => out.extend_from_slice(raw),
            }
            if done {
                break;
            }
        }
        // Never hold a large or unframed reply.
        if done || self.held.len() - start > MAX_HELD {
            out.extend_from_slice(&self.held[start..]);
            self.held = Vec::new();
            return true;
        }
        self.held.drain(..start);
        false
    }

    /// The bytes that never became an event.
    pub fn finish(self) -> Vec<u8> {
        self.held
    }
}

enum Rename {
    /// Offset and length of the model's value.
    At(usize, usize),
    /// It is the first event, but it needs no change.
    Same,
}

/// `None` if this isn't the first event.
fn rename(raw: &[u8], name: &[u8]) -> Option<Rename> {
    if memmem::find(raw, b"message_start").is_none() && memmem::find(raw, b"\\u").is_none() {
        return None;
    }
    // Blank everything but the data, so that offsets in the JSON are offsets in the event. The
    // JSON may be folded over several lines.
    let mut data = raw.to_vec();
    let mut event: Option<&[u8]> = None;
    let mut start = 0;
    for end in memchr_iter(b'\n', raw).chain([raw.len()]) {
        let line = &raw[start..end];
        let blank = if line.starts_with(b"data:") { 5 } else { line.len() };
        data[start..start + blank].fill(b' ');
        if let Some(value) = line.strip_prefix(b"event:") {
            let value = value.strip_prefix(b" ").unwrap_or(value);
            event = Some(value.split(|c| *c == b'\r').next().unwrap_or_default());
        }
        start = end + 1;
    }
    if !matches!(event, None | Some(b"" | b"message" | b"message_start")) {
        return None;
    }
    let parsed = parse(&data).ok().filter(|p| !p.repeated)?;
    parsed.root.get("type").filter(|kind| kind.is("message_start"))?;
    let model = parsed.root.get("message").and_then(|message| message.get("model"));
    let named = model.filter(|m| matches!(m.kind, Kind::Text { .. }));
    // A name that only differs in its escapes is replaced by itself.
    Some(match named.filter(|m| m.raw != name) {
        Some(model) => Rename::At(model.at, model.raw.len()),
        None => Rename::Same,
    })
}
