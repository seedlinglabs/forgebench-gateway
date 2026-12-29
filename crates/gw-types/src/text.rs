//! Python's rules for text. Model names, policies and error texts are judged by them.

use crate::unicode::{PRINTABLE, WORD};
use std::fmt::Write;

/// `str.isspace` for one character. Unlike Rust, Python counts four separators as space.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\x1c'..='\x1f')
}

/// `text.strip()`.
pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// Nothing but space, or nothing at all.
pub fn is_blank(text: &str) -> bool {
    text.chars().all(is_space)
}

/// The tables hold the code points where the answer changes, starting with true.
fn inside(table: &[u32], c: char) -> bool {
    table.partition_point(|start| *start <= u32::from(c)) % 2 == 1
}

/// What `\w` matches in a Python pattern.
pub fn is_word(c: char) -> bool {
    if c.is_ascii() { c.is_ascii_alphanumeric() || c == '_' } else { inside(&WORD, c) }
}

/// `str.isprintable` for one character.
pub fn printable(c: char) -> bool {
    if c.is_ascii() { matches!(c, ' '..='~') } else { inside(&PRINTABLE, c) }
}

/// `str.isprintable`. True for empty text.
pub fn is_printable(text: &str) -> bool {
    text.chars().all(printable)
}

/// Append `repr(text)`.
pub fn repr(text: &str, out: &mut String) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spaces_and_unprintable_characters() {
        assert!(is_blank(" \x1c\u{3000}\u{85}\n") && is_blank("") && !is_blank(" a"));
        assert_eq!(strip("\x1c a \u{2028}"), "a");
        for (text, want) in
            [("", true), ("aé 日", true), ("\u{a0}", false), ("a\n", false), ("\u{378}", false)]
        {
            assert_eq!(is_printable(text), want, "{text:?}");
        }
    }

    #[test]
    fn repr_as_python_writes_it() {
        for (text, want) in [
            (
                "a'b\\\n\u{7f}é\u{ad}\u{2028}\u{e0001}\u{1f600}",
                "\"a'b\\\\\\n\\x7fé\\xad\\u2028\\U000e0001\u{1f600}\"",
            ),
            ("a'b\"", "'a\\'b\"'"),
        ] {
            let mut out = String::new();
            repr(text, &mut out);
            assert_eq!(out, want);
        }
    }
}
