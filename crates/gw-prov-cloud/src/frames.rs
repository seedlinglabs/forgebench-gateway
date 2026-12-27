//! AWS binary event stream messages, with both checksums verified.
//!
//! `gw_wire::aws` decodes the same format, but hides the `:content-type` header and turns
//! exceptions into errors that don't fit Converse. Until it hands out whole messages, this is a
//! second decoder. See INTERFACE_NOTES.md.

use crc32fast::hash;

const PRELUDE: usize = 12;
/// Prelude and message checksum.
const OVERHEAD: usize = PRELUDE + 4;
// botocore's limits.
const MAX_HEADERS: usize = 128 * 1024;
const MAX_PAYLOAD: usize = 24 * 1024 * 1024;

/// A stream that doesn't decode. Nothing after this point can be trusted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Damaged;

/// A header that is there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Header<'a> {
    Text(&'a str),
    /// Any other type.
    Other,
}

#[derive(Debug)]
pub(crate) struct Message<'a> {
    headers: Vec<(&'a str, Header<'a>)>,
    pub payload: &'a [u8],
}

impl<'a> Message<'a> {
    pub fn header(&self, name: &str) -> Option<Header<'a>> {
        self.headers.iter().find(|(n, _)| *n == name).map(|(_, value)| *value)
    }
}

#[derive(Default)]
pub(crate) struct Frames {
    pending: Vec<u8>,
    damaged: bool,
}

impl Frames {
    /// Hand every message that `chunk` completes to `each`, in order. `each` returns false to
    /// stop, and the rest of the stream is then ignored.
    pub fn feed(
        &mut self,
        chunk: &[u8],
        mut each: impl FnMut(Message<'_>) -> bool,
    ) -> Result<(), Damaged> {
        if self.damaged {
            return Err(Damaged);
        }
        // Decode from the chunk itself unless a message started earlier.
        let mut buffer = std::mem::take(&mut self.pending);
        let data = if buffer.is_empty() {
            chunk
        } else {
            buffer.extend_from_slice(chunk);
            &buffer
        };
        let mut rest = data;
        let result = loop {
            match split(rest) {
                Ok(Some((message, after))) => {
                    rest = after;
                    if !each(message) {
                        rest = &[];
                        break Ok(());
                    }
                }
                Ok(None) => break Ok(()),
                Err(error) => break Err(error),
            }
        };
        self.damaged = result.is_err();
        let used = data.len() - rest.len();
        if buffer.is_empty() {
            buffer.extend_from_slice(chunk.get(used..).unwrap_or_default());
        } else {
            buffer.drain(..used);
        }
        self.pending = buffer;
        result
    }

    /// True if no unfinished message is left.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

fn be32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..)?.first_chunk().map(|bytes| u32::from_be_bytes(*bytes))
}

/// The first message and the bytes after it, or `None` if it isn't complete.
///
/// The prelude has its own checksum, so a damaged length is found before anyone waits for it.
fn split(data: &[u8]) -> Result<Option<(Message<'_>, &[u8])>, Damaged> {
    let (Some(total), Some(headers), Some(crc)) = (be32(data, 0), be32(data, 4), be32(data, 8))
    else {
        return Ok(None);
    };
    let (total, headers) = (total as usize, headers as usize);
    let payload = total.checked_sub(OVERHEAD).and_then(|n| n.checked_sub(headers));
    let sound = headers <= MAX_HEADERS
        && payload.is_some_and(|n| n <= MAX_PAYLOAD)
        && data.get(..8).is_some_and(|start| hash(start) == crc);
    if !sound {
        return Err(Damaged);
    }
    let Some((message, after)) = data.split_at_checked(total) else { return Ok(None) };
    let (body, crc) = message.split_last_chunk().ok_or(Damaged)?;
    if hash(body) != u32::from_be_bytes(*crc) {
        return Err(Damaged);
    }
    let (_, content) = body.split_at_checked(PRELUDE).ok_or(Damaged)?;
    let (mut head, payload) = content.split_at_checked(headers).ok_or(Damaged)?;
    let mut found: Vec<(&str, Header<'_>)> = Vec::with_capacity(4);
    while !head.is_empty() {
        let (name, value) = header(&mut head).ok_or(Damaged)?;
        if found.iter().any(|(n, _)| *n == name) {
            return Err(Damaged);
        }
        found.push((name, value));
    }
    Ok(Some((Message { headers: found, payload }, after)))
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, tail) = data.split_at_checked(len)?;
    *data = tail;
    Some(head)
}

fn header<'a>(data: &mut &'a [u8]) -> Option<(&'a str, Header<'a>)> {
    let len = *take(data, 1)?.first()?;
    let name = std::str::from_utf8(take(data, len.into())?).ok()?;
    let kind = *take(data, 1)?.first()?;
    let len = match kind {
        0 | 1 => 0, // true, false
        2 => 1,
        3 => 2,
        4 => 4,
        5 | 8 => 8, // long, timestamp
        6 | 7 => u16::from_be_bytes(*take(data, 2)?.first_chunk()?).into(),
        9 => 16, // UUID
        _ => return None,
    };
    let value = take(data, len)?;
    let value =
        if kind == 7 { Header::Text(std::str::from_utf8(value).ok()?) } else { Header::Other };
    Some((name, value))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub fn message(headers: &[(&str, &str)], payload: &str) -> Vec<u8> {
        let mut head = Vec::new();
        for (name, value) in headers {
            head.push(name.len() as u8);
            head.extend(name.bytes());
            head.push(7);
            head.extend((value.len() as u16).to_be_bytes());
            head.extend(value.bytes());
        }
        let total = (OVERHEAD + head.len() + payload.len()) as u32;
        let mut out = [total.to_be_bytes(), (head.len() as u32).to_be_bytes()].concat();
        out.extend(hash(&out).to_be_bytes());
        out.extend(head);
        out.extend(payload.bytes());
        out.extend(hash(&out).to_be_bytes());
        out
    }

    #[test]
    fn any_damaged_byte_is_refused() {
        let good = message(&[(":message-type", "event"), ("x", "é")], "{\"a\":1}");
        for at in 0..good.len() {
            for flip in 1..=255u8 {
                let mut bad = good.clone();
                bad[at] ^= flip;
                let mut frames = Frames::default();
                let fed = frames.feed(&bad, |_| panic!("damaged message at {at}"));
                assert_eq!(fed, Err(Damaged), "{at}");
                assert_eq!(frames.feed(&good, |_| panic!()), Err(Damaged));
            }
        }
    }

    #[test]
    fn every_split_gives_the_same_messages() {
        let stream = [message(&[("a", "b")], "one"), message(&[], ""), message(&[], "3")].concat();
        for i in 0..=stream.len() {
            for j in i..=stream.len() {
                let (mut frames, mut seen) = (Frames::default(), Vec::new());
                for part in [&stream[..i], &stream[i..j], &stream[j..]] {
                    let each = |m: Message<'_>| {
                        seen.push((m.header("a"), m.payload.to_vec()).1);
                        true
                    };
                    frames.feed(part, each).unwrap();
                }
                assert!(frames.is_empty());
                assert_eq!(seen, [b"one".to_vec(), b"".to_vec(), b"3".to_vec()]);
            }
        }
    }
}
