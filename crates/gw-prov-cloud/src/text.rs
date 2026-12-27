//! The credentials to hide, and strings as Python prints them.

use crate::unprintable::printable;
use gw_types::{Secret, Target, mask};
use std::fmt::Write;

/// Every credential a provider could echo in a reply to this target.
pub(crate) fn secrets(target: &Target) -> Vec<Secret> {
    let mut all: Vec<_> = target.replicas.iter().map(|replica| replica.key.clone()).collect();
    all.push(target.key.clone());
    all
}

/// `text` without these and anything that looks like a key.
pub(crate) fn hide(text: &str, secrets: &[Secret]) -> String {
    mask(text, secrets.iter().map(Secret::expose))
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
    fn repr_like_python() {
        let mut out = String::new();
        repr("a'b\\\n\u{7f}é\u{ad}\u{2028}\u{e0001}\u{1f600}", &mut out);
        assert_eq!(out, "\"a'b\\\\\\n\\x7fé\\xad\\u2028\\U000e0001\u{1f600}\"");
        out.clear();
        repr("a'b\"", &mut out);
        assert_eq!(out, "'a\\'b\"'");
    }
}
