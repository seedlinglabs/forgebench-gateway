//! HTTP/1.1 messages: writing a request head, reading a response head, and body framing.

use crate::errors::{Fail, Kind};
use bytes::{Buf, Bytes, BytesMut};
use gw_types::ReplyHead;
use std::ops::Range;

/// Longest response head.
pub(crate) const MAX_HEAD: usize = 64 * 1024;
const MAX_HEADERS: usize = 256;

pub(crate) fn invalid(detail: &'static str) -> Fail {
    Fail::new(Kind::RemoteProtocolError, detail)
}

pub(crate) fn is_token(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// No control characters, and no space at either end.
pub(crate) fn is_header_value(value: &str) -> bool {
    value.bytes().all(|b| b == b'\t' || (b >= b' ' && b != 0x7f))
        && value.trim_matches([' ', '\t']) == value
}

/// A parsed response head.
#[derive(Debug)]
pub(crate) struct Head {
    pub reply: ReplyHead,
    pub reason: String,
    pub framing: Framing,
    /// The connection may be used again once the body has ended.
    pub keep: bool,
}

impl Head {
    /// All values of one header, joined as Python joins them.
    pub fn joined(&self, name: &str) -> String {
        let values = self.reply.headers.iter().filter(|(n, _)| n == name);
        values.map(|(_, v)| &**v).collect::<Vec<_>>().join(", ")
    }

    /// Take a complete head from the front of `buf`. `None` if more bytes are needed.
    /// `seen` remembers how much was searched, so that slow heads stay cheap.
    pub fn take(buf: &mut BytesMut, seen: &mut usize) -> Result<Option<Self>, Fail> {
        let start = b"HTTP/1.";
        if buf.iter().zip(start).any(|(a, b)| a != b) {
            return Err(invalid("Invalid response head"));
        }
        let from = seen.saturating_sub(3);
        let ended = buf[from..].windows(2).any(|w| w == b"\n\n" || w == b"\n\r");
        *seen = buf.len();
        if !ended {
            return if buf.len() > MAX_HEAD {
                Err(invalid("Response head too large"))
            } else {
                Ok(None)
            };
        }
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut parsed = httparse::Response::new(&mut headers);
        let len = match parsed.parse(buf) {
            Ok(httparse::Status::Complete(len)) if len <= MAX_HEAD => len,
            Ok(httparse::Status::Partial) if buf.len() <= MAX_HEAD => return Ok(None),
            Ok(_) => return Err(invalid("Response head too large")),
            Err(_) => return Err(invalid("Invalid response head")),
        };
        let status = parsed.code.unwrap_or(0);
        if !(100..1000).contains(&status) || status == 101 {
            return Err(invalid("Unexpected response status"));
        }
        let framing = Framing::of(status, parsed.headers)
            .ok_or_else(|| invalid("Ambiguous response length"))?;
        let has = |name: &str| parsed.headers.iter().any(|h| h.name.eq_ignore_ascii_case(name));
        let close = parsed.headers.iter().any(|h| {
            h.name.eq_ignore_ascii_case("connection")
                && h.value
                    .split(|b| *b == b',')
                    .any(|v| v.trim_ascii().eq_ignore_ascii_case(b"close"))
        });
        // A peer that sends both lengths can disagree with us about where the body ends.
        let doubtful = has("transfer-encoding") && has("content-length");
        let endless = matches!(framing, Framing::Close);
        let keep = parsed.version == Some(1) && !(close || endless || doubtful);
        // As httpx: one encoding for all headers of a response.
        let utf8 = parsed.headers.iter().all(|h| std::str::from_utf8(h.value).is_ok());
        let text = |value: &[u8]| {
            if utf8 {
                String::from_utf8_lossy(value).into_owned()
            } else {
                value.iter().map(|b| char::from(*b)).collect()
            }
        };
        let headers =
            parsed.headers.iter().map(|h| (h.name.to_ascii_lowercase(), text(h.value))).collect();
        let reason: String =
            parsed.reason.unwrap_or("").chars().filter(|c| matches!(c, ' '..='~')).collect();
        // Never cut it: masking can't find a part of a credential.
        let reason = if reason.len() > 100 { String::new() } else { reason };
        buf.advance(len);
        *seen = 0;
        Ok(Some(Self { reply: ReplyHead { status, headers }, reason, framing, keep }))
    }
}

/// Where the body ends.
#[derive(Debug)]
pub(crate) enum Framing {
    Length(u64),
    Chunked(Chunked),
    /// At the end of the connection.
    Close,
    Done,
}

impl Framing {
    fn of(status: u16, headers: &[httparse::Header]) -> Option<Self> {
        let (mut length, mut chunked) = (None, false);
        for h in headers {
            if h.name.eq_ignore_ascii_case("content-length") {
                for value in h.value.split(|b| *b == b',').map(<[u8]>::trim_ascii) {
                    if value.is_empty() || value.len() > 18 || !value.iter().all(u8::is_ascii_digit)
                    {
                        return None;
                    }
                    let n = value.iter().fold(0u64, |n, d| n * 10 + u64::from(d - b'0'));
                    if length.replace(n).is_some_and(|old| old != n) {
                        return None;
                    }
                }
            } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
                if chunked || !h.value.trim_ascii().eq_ignore_ascii_case(b"chunked") {
                    return None;
                }
                chunked = true;
            }
        }
        Some(match (status, chunked, length) {
            (100..=199 | 204 | 304, ..) | (_, false, Some(0)) => Self::Done,
            (_, true, _) => Self::Chunked(Chunked::default()),
            (_, false, Some(n)) => Self::Length(n),
            (_, false, None) => Self::Close,
        })
    }

    pub fn done(&self) -> bool {
        matches!(self, Self::Done)
    }

    /// Take the body bytes at the front of `buf`. Bytes after the end stay. If the framing is
    /// broken, the valid part before that is still returned.
    pub fn take(&mut self, buf: &mut BytesMut) -> (Bytes, Result<(), Fail>) {
        match self {
            Self::Done => (Bytes::new(), Ok(())),
            Self::Close => (buf.split().freeze(), Ok(())),
            Self::Length(left) => {
                let n = usize::try_from(*left).unwrap_or(usize::MAX).min(buf.len());
                *left -= n as u64;
                if *left == 0 {
                    *self = Self::Done;
                }
                (buf.split_to(n).freeze(), Ok(()))
            }
            Self::Chunked(chunked) => {
                let mut data = Vec::new();
                let (used, result) = chunked.scan(buf, &mut data);
                let taken = buf.split_to(used).freeze();
                let ended = matches!(chunked.state, State::Done);
                let out = match &data[..] {
                    [] => Bytes::new(),
                    [one] => taken.slice(one.clone()),
                    many => many.iter().flat_map(|r| &taken[r.clone()]).copied().collect(),
                };
                if ended {
                    *self = Self::Done;
                }
                (out, result.map_err(|()| invalid("Invalid chunked encoding")))
            }
        }
    }
}

#[derive(Clone, Copy, Default, Debug)]
enum State {
    #[default]
    Size,
    Extension,
    SizeEnd,
    Data,
    DataCr,
    DataEnd,
    Trailer,
    TrailerEnd,
    Done,
}

#[derive(Default, Debug)]
pub(crate) struct Chunked {
    state: State,
    size: u64,
    digits: u32,
    /// Bytes in the current trailer line.
    line: u32,
    /// Bytes in the extension of this chunk, or in all trailers.
    extra: u32,
}

impl Chunked {
    /// Find the data in `input`. Returns the bytes used.
    fn scan(&mut self, input: &[u8], data: &mut Vec<Range<usize>>) -> (usize, Result<(), ()>) {
        let mut at = 0;
        while let Some(&c) = input.get(at) {
            if let State::Data = self.state {
                let n = usize::try_from(self.size).unwrap_or(usize::MAX).min(input.len() - at);
                data.push(at..at + n);
                at += n;
                self.size -= n as u64;
                if self.size == 0 {
                    self.state = State::DataCr;
                }
                continue;
            }
            at += 1;
            self.state = match (self.state, c) {
                (State::Size, _) if c.is_ascii_hexdigit() && self.digits < 15 => {
                    self.digits += 1;
                    self.size = self.size << 4 | u64::from(char::from(c).to_digit(16).unwrap_or(0));
                    State::Size
                }
                (State::Size, b'\r') if self.digits > 0 => State::SizeEnd,
                (State::Size, b';' | b' ' | b'\t') if self.digits > 0 => State::Extension,
                (State::Extension, b'\r') => State::SizeEnd,
                (State::Extension, _) if c != b'\n' => {
                    self.extra += 1;
                    State::Extension
                }
                (State::SizeEnd, b'\n') => {
                    self.digits = 0;
                    self.line = 0;
                    self.extra = 0; // A long stream may have an extension on every chunk.
                    if self.size == 0 { State::Trailer } else { State::Data }
                }
                (State::DataCr, b'\r') => State::DataEnd,
                (State::DataEnd, b'\n') => State::Size,
                (State::Trailer, b'\r') => State::TrailerEnd,
                (State::Trailer, _) if c != b'\n' => {
                    self.line += 1;
                    self.extra += 1;
                    State::Trailer
                }
                (State::TrailerEnd, b'\n') if self.line == 0 => {
                    self.state = State::Done;
                    return (at, Ok(()));
                }
                (State::TrailerEnd, b'\n') => {
                    self.line = 0;
                    State::Trailer
                }
                _ => return (at, Err(())),
            };
            if self.extra > 16 << 10 {
                return (at, Err(()));
            }
        }
        (at, Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(text: &[u8]) -> Result<Option<Head>, Fail> {
        Head::take(&mut BytesMut::from(text), &mut 0)
    }

    #[test]
    fn heads_at_every_split() {
        let wire = b"HTTP/1.1 200 OK\r\nX-A: 1\r\nx-a: 2\r\ncontent-length: 3\r\n\r\nabc";
        for cut in 0..wire.len() {
            let (mut buf, mut seen) = (BytesMut::from(&wire[..cut]), 0);
            let mut found = Head::take(&mut buf, &mut seen).unwrap();
            assert_eq!(found.is_some(), cut >= wire.len() - 3);
            buf.extend_from_slice(&wire[cut..]);
            if found.is_none() {
                found = Head::take(&mut buf, &mut seen).unwrap();
            }
            let head = found.unwrap();
            assert_eq!((&buf[..], head.reply.status, head.keep), (&b"abc"[..], 200, true));
            assert_eq!(head.joined("x-a"), "1, 2");
        }
    }

    #[test]
    fn framing_rules() {
        let framing =
            |h: &str| head(format!("HTTP/1.1 200 X\r\n{h}\r\n").as_bytes()).map(|h| h.unwrap());
        assert!(matches!(framing("content-length: 5, 5\r\n").unwrap().framing, Framing::Length(5)));
        assert!(matches!(framing("").unwrap(), Head { framing: Framing::Close, keep: false, .. }));
        assert!(!framing("connection: x, Close\r\ncontent-length: 1\r\n").unwrap().keep);
        let both = framing("transfer-encoding: chunked\r\ncontent-length: 5\r\n").unwrap();
        assert!(matches!(both.framing, Framing::Chunked(_)) && !both.keep);
        for bad in [
            "content-length: 5\r\ncontent-length: 6\r\n",
            "content-length: +5\r\n",
            "content-length: \r\n",
            "content-length: 9999999999999999999\r\n",
            "transfer-encoding: gzip, chunked\r\n",
            "transfer-encoding: chunked\r\ntransfer-encoding: chunked\r\n",
        ] {
            assert!(framing(bad).is_err(), "{bad}");
        }
        for bad in [
            "HTTP/2 200 OK\r\n\r\n",
            "nonsense",
            "HTTP/1.1 101 X\r\n\r\n",
            "HTTP/1.1 099 X\r\n\r\n",
        ] {
            assert!(head(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(head(&[b"HTTP/1.1 200 OK\r\na: ", &vec![b'a'; MAX_HEAD][..]].concat()).is_err());
        assert!(matches!(
            head(b"HTTP/1.1 204 X\r\ncontent-length: 5\r\n\r\n").unwrap().unwrap().framing,
            Framing::Done
        ));
        let latin =
            head(b"HTTP/1.0 200 X\r\na: caf\xe9\r\ncontent-length: 1\r\n\r\n").unwrap().unwrap();
        assert_eq!((latin.joined("a"), latin.keep), ("café".into(), false));
    }

    #[test]
    fn chunked_at_every_split() {
        let wire = b"5;x=1\r\nhello\r\n0a\r\n0123456789\r\n0\r\nA: b\r\n\r\nNEXT";
        for cut in 0..wire.len() {
            let (mut framing, mut buf, mut all) =
                (Framing::Chunked(Chunked::default()), BytesMut::new(), vec![]);
            for piece in [&wire[..cut], &wire[cut..]] {
                buf.extend_from_slice(piece);
                let (data, result) = framing.take(&mut buf);
                result.unwrap();
                all.extend_from_slice(&data);
            }
            assert!(framing.done());
            assert_eq!((&all[..], &buf[..]), (&b"hello0123456789"[..], &b"NEXT"[..]), "{cut}");
        }
        for bad in [
            "\r\n",
            "x\r\n",
            "5\nhello\r\n",
            "2\r\nabc\r\n",
            "0\r\n\n",
            "-1\r\n",
            "ffffffffffffffff\r\n",
        ] {
            let result = Framing::Chunked(Chunked::default()).take(&mut BytesMut::from(bad)).1;
            assert!(result.is_err(), "{bad:?}");
        }
        let (data, result) =
            Framing::Chunked(Chunked::default()).take(&mut BytesMut::from("2\r\nabX"));
        assert!(&data[..] == b"ab" && result.is_err());
    }
}
