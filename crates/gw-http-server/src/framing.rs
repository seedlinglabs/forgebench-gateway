//! HTTP/1.1 framing without sockets: strict request and reply heads, and a strict chunked decoder.
//!
//! Strict means that two programs can't read the same bytes differently. Lines end in CRLF only, a length is given
//! once, and anything odd ends the connection.
use bytes::{Buf, Bytes, BytesMut};

/// Total bytes of chunk extensions and trailers in one body. All of them are dropped.
const MAX_EXTRA: usize = 16 << 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum End {
    /// The head isn't complete.
    More,
    /// The head ends here, just past its blank line.
    At(usize),
    /// It can't become a valid head.
    Bad,
    TooLarge,
}

/// Find the end of a head. `scan` remembers what earlier calls have seen, so slow senders cost nothing extra.
pub(crate) fn head_end(buf: &[u8], scan: &mut usize, max: usize) -> End {
    // A TLS or binary client is refused at its first byte, not after a timeout.
    if buf.first().is_some_and(|&c| !is_token(c)) {
        return End::Bad;
    }
    for at in memchr::memchr_iter(b'\n', buf.get(*scan..).unwrap_or(&[])).map(|n| n + *scan) {
        if at == 0 || buf[at - 1] != b'\r' {
            return End::Bad;
        }
        if at >= max {
            return End::TooLarge;
        }
        if at >= 3 && buf[at - 2] == b'\n' {
            return End::At(at + 1);
        }
    }
    *scan = buf.len();
    if buf.len() > max { End::TooLarge } else { End::More }
}

pub(crate) fn is_token(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&c)
}

/// How a message's body is delimited.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Length {
    None,
    Known(u64),
    Chunked,
}

/// `None` if the framing headers are ambiguous or unsupported.
pub(crate) fn length<'a>(headers: impl Iterator<Item = (&'a str, &'a [u8])>) -> Option<Length> {
    let mut found = Length::None;
    for (name, value) in headers {
        let next = if name.eq_ignore_ascii_case("content-length") {
            if value.is_empty() || value.len() > 18 || !value.iter().all(u8::is_ascii_digit) {
                return None;
            }
            Length::Known(value.iter().fold(0, |n, d| n * 10 + u64::from(d - b'0')))
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            if !value.eq_ignore_ascii_case(b"chunked") {
                return None;
            }
            Length::Chunked
        } else {
            continue;
        };
        // Even an equal repeat is refused. No real client sends one.
        if found != Length::None {
            return None;
        }
        found = next;
    }
    Some(found)
}

/// Whether a comma-separated header value holds `word`.
pub(crate) fn has_word(value: &[u8], word: &str) -> bool {
    value.split(|c| *c == b',').any(|w| w.trim_ascii().eq_ignore_ascii_case(word.as_bytes()))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum At {
    Size,
    Extension,
    SizeLf,
    Data,
    DataCr,
    DataLf,
    Line,
    Trailer,
    TrailerLf,
    LastLf,
    Done,
}

#[derive(Debug)]
pub(crate) struct Dechunk {
    at: At,
    left: u64,
    digits: u32,
    extra: usize,
}

#[derive(PartialEq, Eq, Debug)]
pub(crate) enum Step {
    Data(Bytes),
    More,
    End,
}

pub(crate) struct Malformed;

impl Default for Dechunk {
    fn default() -> Self {
        Self { at: At::Size, left: 0, digits: 0, extra: 0 }
    }
}

impl Dechunk {
    /// Take the next piece of body off the front of `buf`. After `End`, `buf` starts with the next message.
    pub(crate) fn next(&mut self, buf: &mut BytesMut) -> Result<Step, Malformed> {
        let mut i = 0;
        while let Some(&c) = buf.get(i) {
            if self.at == At::Data {
                buf.advance(i);
                let n = usize::try_from(self.left).unwrap_or(usize::MAX).min(buf.len());
                self.left -= n as u64;
                if self.left == 0 {
                    self.at = At::DataCr;
                }
                return Ok(Step::Data(buf.split_to(n).freeze()));
            }
            i += 1;
            let text = c == b'\t' || (c >= b' ' && c != 0x7f);
            self.at = match (self.at, c) {
                (At::Size, _) if c.is_ascii_hexdigit() && self.digits < 15 => {
                    self.digits += 1;
                    self.left = self.left << 4 | u64::from(char::from(c).to_digit(16).unwrap_or(0));
                    At::Size
                }
                (At::Size, b'\r') if self.digits > 0 => At::SizeLf,
                (At::Size, b';' | b' ' | b'\t') if self.digits > 0 => At::Extension,
                (At::Extension, b'\r') => At::SizeLf,
                (At::Extension, _) if text => At::Extension,
                (At::SizeLf, b'\n') if self.left == 0 => At::Line,
                (At::SizeLf, b'\n') => At::Data,
                (At::DataCr, b'\r') => At::DataLf,
                (At::DataLf, b'\n') => {
                    self.digits = 0;
                    At::Size
                }
                (At::Line, b'\r') => At::LastLf,
                (At::Line, _) if is_token(c) => At::Trailer,
                (At::Trailer, b'\r') => At::TrailerLf,
                (At::Trailer, _) if text => At::Trailer,
                (At::TrailerLf, b'\n') => At::Line,
                (At::LastLf, b'\n') => At::Done,
                _ => return Err(Malformed),
            };
            if matches!(self.at, At::Extension | At::Trailer) {
                self.extra += 1;
                if self.extra > MAX_EXTRA {
                    return Err(Malformed);
                }
            }
            if self.at == At::Done {
                break;
            }
        }
        buf.advance(i);
        Ok(if self.at == At::Done { Step::End } else { Step::More })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(pieces: &[&[u8]]) -> Result<(Vec<u8>, Option<Vec<u8>>), Malformed> {
        let (mut d, mut buf, mut out) = (Dechunk::default(), BytesMut::new(), vec![]);
        for (k, piece) in pieces.iter().enumerate() {
            buf.extend_from_slice(piece);
            loop {
                match d.next(&mut buf)? {
                    Step::Data(b) => out.extend_from_slice(&b),
                    Step::More => break,
                    Step::End => {
                        pieces[k + 1..].iter().for_each(|p| buf.extend_from_slice(p));
                        return Ok((out, Some(buf.to_vec())));
                    }
                }
            }
        }
        Ok((out, None))
    }

    #[test]
    fn chunked_at_every_split() {
        let wire = b"5;x=1\r\nhello\r\n0a\r\n0123456789\r\n0\r\nA: b\r\n\r\nNEXT";
        for a in 0..wire.len() {
            for b in a..wire.len() {
                let got = decode(&[&wire[..a], &wire[a..b], &wire[b..]]).ok().unwrap();
                assert_eq!(got, (b"hello0123456789".to_vec(), Some(b"NEXT".to_vec())), "{a} {b}");
            }
        }
        // Every proper beginning is incomplete, never an end.
        for cut in 0..wire.len() - 4 {
            assert_eq!(decode(&[&wire[..cut]]).ok().unwrap().1, None);
        }
    }

    #[test]
    fn malformed_chunks() {
        for bad in [
            "\r\n",
            "x\r\n",
            " 5\r\nhello\r\n",
            "5\nhello\r\n",
            "2\r\nabc\r\n",
            "2\r\nab\n",
            "2\r\nab\rx",
            "0\r\n\n",
            "-1\r\n",
            "+1\r\na",
            "0x1\r\na",
            "ffffffffffffffff\r\n",
            "5;\x01\r\n",
            "5;a\nb",
            "5\r\r\n",
            "0\r\n: b\r\n\r\n",
            "0\r\na: \x7f\r\n\r\n",
        ] {
            assert!(decode(&[bad.as_bytes()]).is_err(), "{bad:?}");
        }
        let long = format!("1;{}\r\n", "a".repeat(MAX_EXTRA + 1));
        assert!(decode(&[long.as_bytes()]).is_err());
        let many = "1;aaaaaaa\r\nx\r\n".repeat(MAX_EXTRA / 7);
        assert!(decode(&[many.as_bytes()]).is_err());
    }

    #[test]
    fn heads_at_every_split() {
        let wire = b"GET / HTTP/1.1\r\nhost: x\r\n\r\nrest";
        for cut in 0..wire.len() {
            let mut scan = 0;
            let first = head_end(&wire[..cut], &mut scan, 100);
            assert_eq!(first, if cut < 27 { End::More } else { End::At(27) }, "{cut}");
            if first == End::More {
                assert_eq!(head_end(wire, &mut scan, 100), End::At(27), "{cut}");
            }
        }
        for bad in
            ["GET / HTTP/1.1\nhost: x\n\n", "\x16\x03\x01", " GET", "\nGET", "G\r\nhost: a\n\r\n"]
        {
            assert_eq!(head_end(bad.as_bytes(), &mut 0, 100), End::Bad, "{bad:?}");
        }
        assert_eq!(head_end(&[b'a'; 101], &mut 0, 100), End::TooLarge);
        assert_eq!(head_end(&[&[b'a'; 101][..], b"\r\n\r\n"].concat(), &mut 0, 100), End::TooLarge);
    }

    #[test]
    fn lengths() {
        let of = |h: &[(&str, &str)]| length(h.iter().map(|(n, v)| (*n, v.as_bytes())));
        assert_eq!(of(&[]), Some(Length::None));
        assert_eq!(of(&[("Content-Length", "007")]), Some(Length::Known(7)));
        assert_eq!(of(&[("Transfer-Encoding", "Chunked")]), Some(Length::Chunked));
        for bad in ["", "-1", "+1", "0x1", "1 2", "1,1", "1a", "1234567890123456789"] {
            assert_eq!(of(&[("content-length", bad)]), None, "{bad}");
        }
        for bad in ["gzip, chunked", "identity", "chunked, chunked", "xchunked", ""] {
            assert_eq!(of(&[("transfer-encoding", bad)]), None, "{bad}");
        }
        assert_eq!(of(&[("content-length", "5"), ("content-length", "5")]), None);
        assert_eq!(of(&[("content-length", "5"), ("transfer-encoding", "chunked")]), None);
        assert_eq!(of(&[("transfer-encoding", "chunked"), ("transfer-encoding", "chunked")]), None);
    }
}
