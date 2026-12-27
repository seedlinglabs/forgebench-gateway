//! HTTP/1.1 framing shared by both sides.
use tokio::io::{AsyncRead, AsyncReadExt};

pub const MAX_HEAD: usize = 64 << 10;

pub enum Framing {
    Len(u64),
    Chunked(Chunked),
    Close,
    Done,
}

/// Read Content-Length and Transfer-Encoding. None means the framing is ambiguous or unsupported.
pub fn framing(headers: &[httparse::Header]) -> Option<Option<Framing>> {
    let (mut length, mut chunked) = (None, false);
    for h in headers {
        if h.name.eq_ignore_ascii_case("content-length") {
            if h.value.is_empty() || h.value.len() > 18 || !h.value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            let n = h.value.iter().fold(0u64, |n, d| n * 10 + (d - b'0') as u64);
            if length.replace(n).is_some_and(|old| old != n) {
                return None;
            }
        } else if h.name.eq_ignore_ascii_case("transfer-encoding") {
            if chunked || !h.value.eq_ignore_ascii_case(b"chunked") {
                return None;
            }
            chunked = true;
        }
    }
    match (length, chunked) {
        (Some(_), true) => None,
        (Some(0), _) => Some(Some(Framing::Done)),
        (Some(n), _) => Some(Some(Framing::Len(n))),
        (None, true) => Some(Some(Framing::Chunked(Chunked::default()))),
        (None, false) => Some(None),
    }
}

impl Framing {
    /// Move body bytes from `input` to `out`. Returns the bytes used.
    pub fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<usize, ()> {
        match self {
            Framing::Len(left) => {
                let n = (*left).min(input.len() as u64) as usize;
                out.extend_from_slice(&input[..n]);
                *left -= n as u64;
                if *left == 0 {
                    *self = Framing::Done;
                }
                Ok(n)
            }
            Framing::Chunked(c) => {
                let n = c.feed(input, out)?;
                if matches!(c.state, State::Done) {
                    *self = Framing::Done;
                }
                Ok(n)
            }
            Framing::Close => {
                out.extend_from_slice(input);
                Ok(input.len())
            }
            Framing::Done => Ok(0),
        }
    }

    pub fn done(&self) -> bool {
        matches!(self, Framing::Done)
    }
}

#[derive(Clone, Copy)]
enum State {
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

pub struct Chunked {
    state: State,
    size: u64,
    digits: u32,
    line: u32,
    extra: u32,
}

impl Default for Chunked {
    fn default() -> Self {
        Self { state: State::Size, size: 0, digits: 0, line: 0, extra: 0 }
    }
}

impl Chunked {
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<usize, ()> {
        let mut i = 0;
        while i < input.len() {
            let c = input[i];
            if let State::Data = self.state {
                let n = self.size.min((input.len() - i) as u64) as usize;
                out.extend_from_slice(&input[i..i + n]);
                i += n;
                self.size -= n as u64;
                if self.size == 0 {
                    self.state = State::DataCr;
                }
                continue;
            }
            i += 1;
            self.state = match (self.state, c) {
                (State::Size, _) if c.is_ascii_hexdigit() => {
                    self.digits += 1;
                    if self.digits > 15 {
                        return Err(());
                    }
                    self.size = self.size << 4 | (c as char).to_digit(16).unwrap() as u64;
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
                (State::TrailerEnd, b'\n') => {
                    if self.line == 0 {
                        self.state = State::Done;
                        return Ok(i);
                    }
                    self.line = 0;
                    State::Trailer
                }
                _ => return Err(()),
            };
            if self.extra > 16 << 10 {
                return Err(());
            }
        }
        Ok(i)
    }
}

/// Append what is available. An error or a closed peer gives 0.
pub async fn fill(r: &mut (impl AsyncRead + Unpin), buf: &mut Vec<u8>, spare: usize) -> usize {
    buf.reserve(spare);
    r.read_buf(buf).await.unwrap_or(0)
}

pub fn put_int(out: &mut Vec<u8>, n: impl itoa::Integer) {
    out.extend_from_slice(itoa::Buffer::new().format(n).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_at_every_split() {
        let wire = b"5;x=1\r\nhello\r\n0a\r\n0123456789\r\n0\r\nA: b\r\n\r\nNEXT";
        for cut in 0..wire.len() {
            let (mut c, mut out) = (Chunked::default(), vec![]);
            let mut used = c.feed(&wire[..cut], &mut out).unwrap();
            if used == cut {
                used += c.feed(&wire[cut..], &mut out).unwrap_or(0);
            }
            assert_eq!(out, b"hello0123456789");
            if cut <= wire.len() - 4 {
                assert_eq!(used, wire.len() - 4, "{cut}");
            }
        }
        for bad in [
            "\r\n",
            "x\r\n",
            "5\nhello\r\n",
            "2\r\nabc\r\n",
            "0\r\n\n",
            "-1\r\n",
            "fffffffffffffffff\r\n",
        ] {
            assert!(Chunked::default().feed(bad.as_bytes(), &mut vec![]).is_err(), "{bad:?}");
        }
    }
}
