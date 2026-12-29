//! From the bytes of a request head to an `HttpRequest`, and from a response to its head.
use crate::framing::{self, Length, has_word, is_token};
use crate::routes::{self, is_compact, is_messages, reason};
use bytes::Bytes;
use gw_types::HttpRequest;
use std::cell::RefCell;
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

/// What the server knows about one request.
pub(crate) struct Head {
    pub req: HttpRequest,
    pub route: String,
    pub length: Length,
    pub http10: bool,
    pub close: bool,
    pub expects: bool,
}

/// A status and message, after which the connection has to end.
pub(crate) type Refused = (u16, &'static str);
const INVALID: Refused = (400, "Invalid HTTP request");

/// `head` ends just past its blank line, and all its lines end in CRLF.
pub(crate) fn parse(
    head: &Bytes,
    peer: SocketAddr,
    max_headers: usize,
    unversioned: bool,
) -> Result<Head, Refused> {
    let mut few = [httparse::EMPTY_HEADER; 48];
    match parse_into(head, peer, &mut few, unversioned) {
        Err((431, _)) if max_headers > few.len() => {
            let mut many = vec![httparse::EMPTY_HEADER; max_headers];
            parse_into(head, peer, &mut many, unversioned)
        }
        done => done,
    }
}

fn parse_into<'h>(
    head: &'h Bytes,
    peer: SocketAddr,
    headers: &mut [httparse::Header<'h>],
    unversioned: bool,
) -> Result<Head, Refused> {
    let mut parsed = httparse::Request::new(headers);
    match parsed.parse(head) {
        Ok(httparse::Status::Complete(n)) if n == head.len() => {}
        Err(httparse::Error::TooManyHeaders) => return Err((431, "Too many request headers")),
        Err(httparse::Error::Version) => return Err((505, "HTTP version not supported")),
        _ => return Err(INVALID),
    }
    let http10 = parsed.version == Some(0);
    let (path, query) = target(parsed.path.unwrap_or("")).ok_or(INVALID)?;
    let pairs = || parsed.headers.iter().map(|h| (h.name, h.value));
    let length = framing::length(pairs()).ok_or(INVALID)?;
    if http10 && length == Length::Chunked {
        return Err(INVALID);
    }
    // HTTP/1.0 clients, such as nginx with its default settings, get one answer per connection.
    let (mut hosts, mut close, mut expects) = (0, http10, false);
    for (name, value) in pairs() {
        if name.eq_ignore_ascii_case("host") {
            hosts += 1;
        } else if name.eq_ignore_ascii_case("connection") {
            close |= has_word(value, "close");
        } else if name.eq_ignore_ascii_case("expect") && !http10 {
            if !value.eq_ignore_ascii_case(b"100-continue") {
                return Err((417, "Expectation failed"));
            }
            expects = true;
        }
    }
    if hosts > 1 || (hosts == 0 && !http10) {
        return Err(INVALID);
    }
    let decoded = routes::unquote(path);
    let route = if unversioned { routes::versioned(&decoded) } else { None };
    Ok(Head {
        route: route.unwrap_or(decoded),
        req: HttpRequest {
            method: parsed.method.unwrap_or("").to_owned(),
            path: path.to_owned(),
            query: query.map(str::to_owned),
            headers: pairs().map(|(n, v)| (n.to_owned(), head.slice_ref(v))).collect(),
            body: Bytes::new(),
            peer,
        },
        length,
        http10,
        close,
        expects,
    })
}

/// Path and query of a request target, which may name the server as a proxy request does.
fn target(raw: &str) -> Option<(&str, Option<&str>)> {
    if !raw.bytes().all(|c| c.is_ascii_graphic() && c != b'#') {
        return None;
    }
    let mut origin = raw;
    if !raw.starts_with('/') {
        let (scheme, rest) = raw.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
            return None;
        }
        origin = &rest[rest.find(['/', '?']).unwrap_or(rest.len())..];
    }
    let (path, query) = match origin.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (origin, None),
    };
    Some((if path.is_empty() { "/" } else { path }, query))
}

/// How a response's body is delimited.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Delimited {
    Length(u64),
    Chunked,
    /// By the end of the connection, for HTTP/1.0.
    Close,
    /// The status allows no body, so nothing is said about one.
    None,
}

pub(crate) struct Response<'a> {
    pub status: u16,
    pub headers: &'a [(String, String)],
    pub body: Delimited,
    pub close: bool,
    /// The headers come from Python, which has added everything but the length and the date.
    pub relayed: bool,
    pub id: &'a str,
    pub route: &'a str,
    pub litellm: bool,
    pub alias: Option<&'a str>,
}

pub(crate) struct Invalid;

impl Response<'_> {
    pub(crate) fn encode(&self) -> Result<Vec<u8>, Invalid> {
        if !(200..1000).contains(&self.status) {
            return Err(Invalid);
        }
        let mut out = Vec::with_capacity(512);
        out.extend_from_slice(
            format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status)).as_bytes(),
        );
        let (mut dated, mut named, mut retry) = (false, false, false);
        for (name, value) in self.headers {
            let is = |other: &str| name.eq_ignore_ascii_case(other);
            // The server decides about framing and about the connection.
            if is("content-length")
                || is("transfer-encoding")
                || is("connection")
                || is("keep-alive")
            {
                continue;
            }
            let id = is("x-request-id") || is("request-id");
            let litellm = is("x-litellm-call-id");
            if self.relayed && (id || litellm) {
                named |= is("x-request-id");
                put(&mut out, name, self.id)?;
                continue;
            }
            let ours = id || self.litellm && (litellm || is("x-litellm-model-group"));
            if ours && !self.relayed {
                continue;
            }
            dated |= is("date");
            retry |= is("x-should-retry");
            put(&mut out, name, value)?;
        }
        if !dated {
            date(|text| put(&mut out, "date", text))?;
        }
        if !named {
            put(&mut out, "x-request-id", self.id)?;
        }
        if !self.relayed {
            if is_messages(self.route) {
                put(&mut out, "request-id", self.id)?;
            }
            if let (true, Some(alias)) = (self.litellm, self.alias) {
                put(&mut out, "x-litellm-call-id", self.id)?;
                let plain = |c: u8| c == b' ' || c.is_ascii_graphic();
                if alias.len() <= 512 && alias.bytes().all(plain) && alias == alias.trim() {
                    put(&mut out, "x-litellm-model-group", alias)?;
                }
            }
            // Marked retries are refused. Without this, an SDK would retry anyway and report that
            // refusal instead of the original failure.
            if is_compact(self.route) && self.status >= 400 && !retry {
                put(&mut out, "x-should-retry", "false")?;
            }
        }
        match self.body {
            Delimited::Length(n) => put(&mut out, "content-length", &n.to_string())?,
            Delimited::Chunked => put(&mut out, "transfer-encoding", "chunked")?,
            Delimited::Close | Delimited::None => {}
        }
        if self.close {
            put(&mut out, "connection", "close")?;
        }
        out.extend_from_slice(b"\r\n");
        Ok(out)
    }
}

/// Characters up to U+00FF become one byte each, as in ASGI.
fn put(out: &mut Vec<u8>, name: &str, value: &str) -> Result<(), Invalid> {
    if name.is_empty() || !name.bytes().all(is_token) {
        return Err(Invalid);
    }
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(b": ");
    for c in value.chars() {
        match u8::try_from(c) {
            Ok(b) if b == b'\t' || b >= b' ' && b != 0x7f => out.push(b),
            _ => return Err(Invalid),
        }
    }
    out.extend_from_slice(b"\r\n");
    Ok(())
}

/// Calls `f` with the current time as an HTTP date. The text is made once a second per thread.
fn date<T>(f: impl FnOnce(&str) -> T) -> T {
    thread_local!(static LAST: RefCell<(u64, String)> = const { RefCell::new((u64::MAX, String::new())) });
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    LAST.with_borrow_mut(|(second, text)| {
        if *second != now {
            (*second, *text) = (now, http_date(now));
        }
        f(text)
    })
}

fn http_date(seconds: u64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let (days, rest) = (seconds / 86400, seconds % 86400);
    // Howard Hinnant's civil_from_days, for days since 1970. Years start in March.
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let month = (5 * doy + 2) / 153;
    let day = doy - (153 * month + 2) / 5 + 1;
    let month = (month + 2) % 12;
    let year = yoe + era * 400 + u64::from(month < 2);
    format!(
        "{}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT",
        DAYS[(days % 7) as usize],
        MONTHS[month as usize],
        rest / 3600,
        rest / 60 % 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(text: &str) -> Result<Head, Refused> {
        parse(&Bytes::copy_from_slice(text.as_bytes()), ([127, 0, 0, 1], 1).into(), 256, true)
    }

    #[test]
    fn requests() {
        let h = head("POST /a%20b?x=%2F HTTP/1.1\r\nHost: G\r\nX-MiXed:  a \r\n\r\n").ok().unwrap();
        assert_eq!((h.req.path.as_str(), h.req.query.as_deref()), ("/a%20b", Some("x=%2F")));
        assert_eq!((h.route.as_str(), h.close), ("/a b", false));
        assert_eq!(h.req.headers[1], ("X-MiXed".to_owned(), Bytes::from_static(b"a")));
        let route =
            |t: &str| head(&format!("GET {t} HTTP/1.1\r\nHost: x\r\n\r\n")).map(|h| h.route);
        assert_eq!(route("/models"), Ok("/v1/models".into()));
        assert_eq!(route("http://h:1/healthz?a"), Ok("/healthz".into()));
        assert_eq!(route("http://h?a"), Ok("/".into()));
        for bad in ["*", "x", "h:443", "ftp://h/", "/a#b", "/\u{e9}", ""] {
            assert!(route(bad).is_err(), "{bad}");
        }
        assert!(head("GET / HTTP/1.0\r\n\r\n").ok().unwrap().close);
        for (bad, status) in [
            ("GET / HTTP/1.1\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nhost: a\r\nhost: a\r\n\r\n", 400),
            ("GET / HTTP/1.0\r\ntransfer-encoding: chunked\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nhost : a\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nhost: a\r\n b\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nhost: a\0\r\n\r\n", 400),
            ("GET / HTTP/1.1\r\nhost: a\rb\r\n\r\n", 400),
            ("GET  / HTTP/1.1\r\nhost: a\r\n\r\n", 400),
            ("GET / HTTP/2.0\r\nhost: a\r\n\r\n", 505),
            ("GET / HTTP/1.1\r\nhost: a\r\nexpect: x\r\n\r\n", 417),
        ] {
            assert_eq!(head(bad).err().map(|e| e.0), Some(status), "{bad:?}");
        }
        let many = |n| format!("GET / HTTP/1.1\r\nhost: a\r\n{}\r\n", "a: b\r\n".repeat(n));
        assert_eq!(head(&many(255)).ok().unwrap().req.headers.len(), 256);
        assert_eq!(head(&many(256)).err().unwrap().0, 431);
    }

    #[test]
    fn dates() {
        for (at, text) in [
            (0, "Thu, 01 Jan 1970 00:00:00 GMT"),
            (784_111_777, "Sun, 06 Nov 1994 08:49:37 GMT"),
            (951_782_400, "Tue, 29 Feb 2000 00:00:00 GMT"),
            (1_798_761_599, "Thu, 31 Dec 2026 23:59:59 GMT"),
            (4_107_542_400, "Mon, 01 Mar 2100 00:00:00 GMT"),
        ] {
            assert_eq!(http_date(at), text);
        }
    }

    #[test]
    fn header_injection_is_refused() {
        for (name, value) in
            [("a", "b\r\nc: d"), ("a b", "c"), ("", "c"), ("a", "\u{100}"), ("a\n", "b")]
        {
            let headers = [(name.to_owned(), value.to_owned())];
            let r = Response {
                status: 200,
                headers: &headers,
                body: Delimited::None,
                close: false,
                relayed: false,
                id: "1",
                route: "/",
                litellm: false,
                alias: None,
            };
            assert!(r.encode().is_err(), "{name:?} {value:?}");
        }
    }
}
