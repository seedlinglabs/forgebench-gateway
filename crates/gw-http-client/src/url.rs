//! Absolute provider URLs. Anything unusual is refused instead of repaired.

use std::net::{IpAddr, Ipv6Addr};

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Url {
    pub https: bool,
    /// Lowercase, without brackets.
    pub host: String,
    pub port: u16,
    /// Path and query, as given.
    pub path: String,
}

impl Url {
    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let (https, rest) = match text.split_once("://") {
            Some(("https", rest)) => (true, rest),
            Some(("http", rest)) => (false, rest),
            _ => return Err("Request URL is missing an 'http://' or 'https://' protocol."),
        };
        // httpx would escape these characters. A translator has to do that itself.
        if rest.bytes().any(|b| !b.is_ascii_graphic() || b"\"<>\\^`{|}#".contains(&b)) {
            return Err("Request URL has a character that must be escaped");
        }
        let at = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(at);
        if authority.contains('@') {
            return Err("Request URL must not hold credentials");
        }
        let (host, port) = split_authority(authority).ok_or("Request URL has an invalid host")?;
        let port = port.unwrap_or(if https { 443 } else { 80 });
        let segments = path.split('?').next().unwrap_or("");
        if segments.split('/').any(|s| matches!(s, "." | "..")) {
            return Err("Request URL has a relative path");
        }
        let path = if path.starts_with('/') { path.to_owned() } else { format!("/{path}") };
        Ok(Self { https, host, port, path })
    }

    pub fn default_port(&self) -> bool {
        self.port == if self.https { 443 } else { 80 }
    }

    /// `host:port`, with brackets around an IPv6 address.
    pub fn host_port(&self) -> String {
        format!("{}:{}", bracketed(&self.host), self.port)
    }

    /// The value of the Host header.
    pub fn authority(&self) -> String {
        if self.default_port() { bracketed(&self.host) } else { self.host_port() }
    }
}

fn bracketed(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_owned() }
}

/// Host in lowercase and an optional port. `None` if either is invalid.
pub(crate) fn split_authority(authority: &str) -> Option<(String, Option<u16>)> {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, port) = rest.split_once(']')?;
        host.parse::<Ipv6Addr>().ok()?;
        (host, if port.is_empty() { "" } else { port.strip_prefix(':')? })
    } else {
        let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
        let name = |b: u8| b.is_ascii_alphanumeric() || b"-_.".contains(&b);
        if host.is_empty() || host.len() > 253 || !host.bytes().all(name) {
            return None;
        }
        // "127.1" and "0x7f.1" are addresses to some resolvers and names to others.
        let last = host.trim_end_matches('.').rsplit('.').next()?;
        let numeric = last.starts_with(|c: char| c.is_ascii_digit())
            && (last.bytes().all(|b| b.is_ascii_digit())
                || last.get(..2).is_some_and(|p| p.eq_ignore_ascii_case("0x")));
        if numeric && host.parse::<IpAddr>().is_err() {
            return None;
        }
        (host, port)
    };
    let port = match port {
        "" => None,
        text if text.bytes().all(|b| b.is_ascii_digit()) => match text.parse().ok()? {
            0 => return None,
            port => Some(port),
        },
        _ => return None,
    };
    Some((host.to_ascii_lowercase(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_provider_urls() {
        let url = Url::parse("https://API.openai.com/v1/chat/completions").unwrap();
        assert_eq!((url.https, &*url.host, url.port), (true, "api.openai.com", 443));
        assert_eq!(
            (url.authority(), &*url.path),
            ("api.openai.com".into(), "/v1/chat/completions")
        );
        let url = Url::parse("http://[::1]:8080?a=b%20c").unwrap();
        assert_eq!((url.authority(), url.host_port()), ("[::1]:8080".into(), "[::1]:8080".into()));
        assert_eq!((&*url.host, &*url.path), ("::1", "/?a=b%20c"));
        assert_eq!(Url::parse("https://h:443/v1beta/models/x:generate").unwrap().authority(), "h");
    }

    #[test]
    fn refuses_everything_unusual() {
        for bad in [
            "",
            "h/",
            "ftp://h/",
            "HTTPS://h/",
            "https://",
            "https:///x",
            "https://u:p@h/",
            "https://h/#f",
            "https://h/a b",
            "https://h/\r\nx: y",
            "https://h\\@evil/",
            "https://é/",
            "https://h:0/",
            "https://h:65536/",
            "https://h:+1/",
            "https://h:1:2/",
            "https://[::1/",
            "https://[x]/",
            "https://[::1]x/",
            "https://::1/",
            "https://h/../x",
            "https://h/./x",
            "https://127.1/",
            "https://0x7f.0.0.1/",
            "https://127.0.0.0x1/",
            "https://0X7F000001/",
            "https://1.2.3.4.5/",
            "https://h/{x}",
        ] {
            assert!(Url::parse(bad).is_err(), "{bad:?}");
        }
    }
}
