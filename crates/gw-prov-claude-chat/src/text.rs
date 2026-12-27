//! Python's rules for text: character classes, base64 and URLs.

use crate::tables::{HIDES_DELIMITER, UNPRINTABLE, WORD};
use std::net::Ipv6Addr;

fn within(table: &[(u32, u32)], c: char) -> bool {
    let c = u32::from(c);
    let at = table.partition_point(|(_, last)| *last < c);
    table.get(at).is_some_and(|(first, _)| *first <= c)
}

/// `c.isprintable()`
pub(crate) fn printable(c: char) -> bool {
    if c.is_ascii() { (' '..='~').contains(&c) } else { !within(UNPRINTABLE, c) }
}

/// What `\w` matches.
fn is_word(c: char) -> bool {
    if c.is_ascii() { c.is_ascii_alphanumeric() || c == '_' } else { within(WORD, c) }
}

/// `name.isidentifier()`, except that a few joined marks are left out.
pub(crate) fn is_identifier(name: &str) -> bool {
    !name.starts_with(|c: char| c.is_ascii_digit() || !c.is_ascii() && c.is_numeric())
        && !name.is_empty()
        && name.chars().all(is_word)
}

/// What `strip()` removes. Rust doesn't call the four separators whitespace.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `[a-zA-Z0-9_-]{1,64}`
pub(crate) fn is_name(text: &str) -> bool {
    text.len() <= 64 && is_token(text)
}

fn is_token(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

/// An ID that Anthropic takes for a tool call.
pub(crate) fn is_call_id(text: &str) -> bool {
    is_token(text) && !text.contains("__thought__")
}

const fn alphabet() -> [u8; 256] {
    let mut table = [0x80; 256];
    let letters = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut i = 0;
    while i < letters.len() {
        table[letters[i] as usize] = i as u8;
        i += 1;
    }
    table
}
/// Values of the base64 alphabet. Everything else has the top bit.
static ALPHABET: [u8; 256] = alphabet();

/// Whether `b64decode(data, validate=True)` takes the text, and up to six decoded bytes.
pub(crate) fn base64_start(data: &str) -> Option<Vec<u8>> {
    let data = data.as_bytes();
    let digits = data.strip_suffix(b"==").or_else(|| data.strip_suffix(b"=")).unwrap_or(data);
    let value = |c: &u8| ALPHABET[usize::from(*c)];
    if !data.len().is_multiple_of(4) || digits.iter().fold(0, |all, c| all | value(c)) & 0x80 != 0 {
        return None;
    }
    let mut start = Vec::with_capacity(6);
    for group in digits.chunks(4).take(2) {
        let bits = group.iter().fold(0u32, |bits, c| bits << 6 | u32::from(value(c)));
        let bits = bits << (6 * (4 - group.len()));
        start.extend(bits.to_be_bytes().iter().skip(1).take(group.len() * 3 / 4));
    }
    Some(start)
}

/// An HTTPS URL that a provider may fetch: a host, no user, a usable port, nothing hidden.
/// Follows `urllib.parse.urlsplit`.
pub(crate) fn is_public_url(url: &str) -> bool {
    if !url.chars().all(|c| printable(c) && c != ' ' && c != '\\') {
        return false;
    }
    let Some((scheme, rest)) = url.split_once(':') else { return false };
    let Some(rest) = rest.strip_prefix("//") else { return false };
    let netloc = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("https")
        || netloc.contains('@')
        || netloc.ends_with(':')
        || netloc.chars().any(|c| within(HIDES_DELIMITER, c))
    {
        return false;
    }
    let (host, port) = if netloc.contains(['[', ']']) {
        let Some(inside) = netloc.strip_prefix('[') else { return false };
        let Some((host, after)) = inside.split_once(']') else { return false };
        if !is_bracketed_host(host) || !(after.is_empty() || after.starts_with(':')) {
            return false;
        }
        (host, after.strip_prefix(':').unwrap_or_default())
    } else {
        netloc.split_once(':').unwrap_or((netloc, ""))
    };
    // Port 0 can't be reached. An empty text here means that there is no port.
    let digits = port.trim_start_matches('0');
    let good_port = port.is_empty()
        || port.len() <= 4300
            && port.bytes().all(|c| c.is_ascii_digit())
            && !digits.is_empty()
            && digits.parse::<u16>().is_ok();
    !host.is_empty() && good_port
}

/// An IPv6 address or the future form of RFC 3986.
fn is_bracketed_host(host: &str) -> bool {
    if let Some(future) = host.strip_prefix('v') {
        return future.split_once('.').is_some_and(|(version, address)| {
            !version.is_empty()
                && version.bytes().all(|c| c.is_ascii_hexdigit())
                && !address.is_empty()
        });
    }
    let (address, zone) = host.split_once('%').map_or((host, None), |(a, z)| (a, Some(z)));
    zone.is_none_or(|zone| !zone.is_empty() && !zone.contains('%'))
        && address.parse::<Ipv6Addr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_is_strict() {
        for (text, want) in [
            ("", Some(&b""[..])),
            ("AA==", Some(b"\0")),
            ("AAA=", Some(b"\0\0")),
            ("JVBERi0xLjc=", Some(b"%PDF-1")),
            ("AAAA=", None),
            ("AAAA====", None),
            ("A===", None),
            ("AA=A", None),
            ("=AAA", None),
            ("AAAAA", None),
            ("AA==\n", None),
            ("AAA\u{e9}", None),
        ] {
            assert_eq!(base64_start(text).as_deref(), want, "{text:?}");
        }
    }

    #[test]
    fn urls() {
        for good in [
            "https://a.example/x.png",
            "HTTPS://a:443",
            "https://a:00443/",
            "https://[::1]:8/x",
            "https://[fe80::1%25]/",
            "https://[v1.x]/",
            "https://é.example?a@b",
            "https://a/\u{e9}",
        ] {
            assert!(is_public_url(good), "{good}");
        }
        for bad in [
            "http://a/",
            "https:/a",
            "https://",
            "https://u@a/",
            "https://a:/",
            "https://a:0/",
            "https://a:65536/",
            "https://a:x/",
            "https://a b/",
            "https://a/\\",
            "https://a/\u{200b}",
            "https://a\u{2100}b/",
            "https://[1.2.3.4]/",
            "https://x[::1]/",
            "https://[::1]x/",
            "https://[::1/",
            "https://:80/",
            " https://a/",
        ] {
            assert!(!is_public_url(bad), "{bad}");
        }
    }
}
