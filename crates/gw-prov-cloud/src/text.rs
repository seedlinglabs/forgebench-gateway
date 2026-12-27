//! Masking, and strings as Python prints them.

use crate::unprintable::printable;
use gw_types::{Secret, Target};
use std::fmt::Write;

/// Every credential a provider could echo in a reply to this target.
pub(crate) fn secrets(target: &Target) -> Vec<Secret> {
    let mut all: Vec<_> = target.replicas.iter().map(|replica| replica.key.clone()).collect();
    all.push(target.key.clone());
    // A key that starts with another key must not leave its tail behind.
    all.sort_by_key(|key| std::cmp::Reverse(key.expose().len()));
    all
}

/// `text` with each secret and anything that looks like a key replaced.
///
/// `secrets` must be sorted from long to short. The same function is in `gw-http-client`, which
/// a translator must not depend on.
pub(crate) fn mask(text: &str, secrets: &[Secret]) -> String {
    let mut text = text.to_owned();
    for secret in secrets.iter().map(Secret::expose).filter(|s| !s.is_empty()) {
        if text.contains(secret) {
            text = text.replace(secret, "***");
        }
    }
    let dash = |b| b == b'_' || b == b'-';
    text = substitute(text, bearer, "Bearer ***");
    text = substitute(text, |s| key(s, "sk-", 8, dash), "***");
    substitute(text, |s| key(s, "AIza", 20, dash), "***")
}

/// Replace every match that starts at a word boundary. `find` gives the length of a match.
fn substitute(text: String, find: impl Fn(&str) -> Option<usize>, with: &str) -> String {
    let (mut out, mut rest, mut word, mut changed) = (String::new(), &*text, false, false);
    while let Some(c) = rest.chars().next() {
        let found = if word { None } else { find(rest) };
        let (head, tail) = rest.split_at(found.unwrap_or(c.len_utf8()));
        out.push_str(if found.is_some() { with } else { head });
        changed |= found.is_some();
        word = head.chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
        rest = tail;
    }
    if changed { out } else { text }
}

/// Length of `prefix` and at least `least` more characters of a key.
fn key(text: &str, prefix: &str, least: usize, extra: impl Fn(u8) -> bool) -> Option<usize> {
    let rest = text.strip_prefix(prefix)?;
    let n = rest.bytes().take_while(|b| b.is_ascii_alphanumeric() || extra(*b)).count();
    (n >= least).then_some(prefix.len() + n)
}

fn bearer(text: &str) -> Option<usize> {
    let (word, rest) = text.split_at_checked(6)?;
    let token = rest.trim_start_matches(crate::node::is_space);
    if !word.eq_ignore_ascii_case("bearer") || token.len() == rest.len() {
        return None;
    }
    Some(text.len() - token.len() + key(token, "", 8, |b| b"._~+/=-".contains(&b))?)
}

/// Python's `repr` of a string.
pub(crate) fn repr(text: &str, out: &mut String) {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    out.push(quote);
    for c in text.chars() {
        // Writing to a String can't fail.
        let _ = match (c, u32::from(c)) {
            ('\n', _) => out.write_str("\\n"),
            ('\r', _) => out.write_str("\\r"),
            ('\t', _) => out.write_str("\\t"),
            (c, _) if c == '\\' || c == quote => write!(out, "\\{c}"),
            (c, _) if printable(c) => out.write_char(c),
            (_, code @ ..=0xff) => write!(out, "\\x{code:02x}"),
            (_, code @ ..=0xffff) => write!(out, "\\u{code:04x}"),
            (_, code) => write!(out, "\\U{code:08x}"),
        };
    }
    out.push(quote);
}

/// `str.isprintable`.
pub(crate) fn is_printable(text: &str) -> bool {
    text.chars().all(printable)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_like_python() {
        let secrets = ["abc123xyz", "abc123"].map(Secret::new);
        for (text, want) in [
            ("key abc123 bad", "key *** bad"),
            ("abc123xyz", "***"),
            ("bEaReR \u{a0} abcdefgh.i, x", "Bearer ***, x"),
            ("Bearer short", "Bearer short"),
            ("ask-12345678 sk-12345678", "ask-12345678 ***"),
            ("(AIza01234567890123456789)", "(***)"),
            ("éBearer abcdefgh", "éBearer abcdefgh"),
            ("Bearer sk-1234567890", "Bearer ***"),
            ("sk-12345678 sk-87654321é", "*** ***é"),
        ] {
            assert_eq!(mask(text, &secrets), want, "{text}");
        }
    }

    #[test]
    fn repr_like_python() {
        let mut out = String::new();
        repr("a'b\\\n\u{7f}é\u{ad}\u{2028}\u{e0001}\u{1f600}", &mut out);
        assert_eq!(out, "\"a'b\\\\\\n\\x7fé\\xad\\u2028\\U000e0001\u{1f600}\"");
        out.clear();
        repr("a'b\"", &mut out);
        assert_eq!(out, "'a\\'b\"'");
    }
}
