//! Hide credentials in text that came from outside.
//!
//! Python's rule is `providers/errors.py: mask`. Whatever Python hides is hidden here too. Where
//! the two differ, this hides more:
//!
//! - Only ASCII letters, digits and `_` before a key stop a pattern. In Python any Unicode
//!   letter does.
//! - A key directly after an escape such as `\n`, `\xa0`, `\u000a` or `%20` is found.
//! - A known secret is also found when some of its characters are escaped, as in `\/` or `%2F`.
//! - Every match in the original text counts, so one match can't hide the start of another, and
//!   a known secret inside a longer key doesn't leave the rest of that key visible.

use std::ops::Range;

/// `text` with each secret and anything that looks like a key replaced by `***`.
///
/// Pass complete text. A secret that was cut can't be recognized.
pub fn mask<'a>(text: &str, secrets: impl IntoIterator<Item = &'a str>) -> String {
    let mut hidden: Vec<(Range<usize>, &str)> = Vec::new();
    let mut ends = Vec::new();
    for secret in secrets.into_iter().filter(|s| !s.is_empty()) {
        for (at, _) in text.char_indices() {
            if let Some(size) = known(&text.as_bytes()[at..], secret.as_bytes()) {
                hidden.push((at..at + size, "***"));
                ends.push(at + size);
            }
        }
    }
    ends.sort_unstable();
    // The last number is how much of a match can also be the start of the next one.
    let patterns: [(Find, &str, usize); 3] = [
        (bearer, "Bearer ***", "bearer".len()),
        (|s| key(s.strip_prefix("sk-")?, 8, "_-").map(|n| n + 3), "***", 0),
        (|s| key(s.strip_prefix("AIza")?, 20, "_-").map(|n| n + 4), "***", 0),
    ];
    for (find, with, again) in patterns {
        let mut next = 0;
        for (at, c) in text.char_indices() {
            if at < next || !matches!(c, 'B' | 'b' | 's' | 'A') {
                continue;
            }
            if !boundary(&text[..at]) && ends.binary_search(&at).is_err() {
                continue;
            }
            if let Some(size) = find(&text[at..]) {
                hidden.push((at..at + size, with));
                next = at + size - again;
            }
        }
    }
    hidden.sort_by_key(|(range, _)| (range.start, std::cmp::Reverse(range.end)));
    let (mut out, mut shown) = (String::with_capacity(text.len()), 0);
    for (range, with) in hidden {
        if range.start >= shown {
            out.push_str(&text[shown..range.start]);
            out.push_str(with);
        }
        shown = shown.max(range.end);
    }
    out.push_str(&text[shown..]);
    out
}

/// The size of a match at the start of a text.
type Find = fn(&str) -> Option<usize>;

/// The size of `secret` at the start of `text`, as it is or with escaped characters.
fn known(text: &[u8], secret: &[u8]) -> Option<usize> {
    if text.starts_with(secret) {
        return Some(secret.len());
    }
    let mut at = 0;
    for want in secret {
        at += escaped(&text[at..], *want)?;
    }
    Some(at)
}

/// The size of one byte of a secret: `/`, `\/`, `\u002f` or `%2F`. Text that was escaped again,
/// as by Python's `repr`, has more backslashes.
fn escaped(text: &[u8], want: u8) -> Option<usize> {
    let is = |digits: &[u8]| {
        std::str::from_utf8(digits).is_ok_and(|d| u8::from_str_radix(d, 16) == Ok(want))
    };
    let most = if want == b'\\' { 1 } else { 8 };
    let slashes = text.iter().take(most).take_while(|c| **c == b'\\').count();
    match &text[slashes..] {
        [b'u', b'0', b'0', a, b, ..] if slashes > 0 && want.is_ascii() && is(&[*a, *b]) => {
            return Some(slashes + 5);
        }
        [c, ..] if slashes > 0 && *c == want && want.is_ascii_punctuation() => {
            return Some(slashes + 1);
        }
        _ => {}
    }
    match text {
        [b'%', a, b, ..] if is(&[*a, *b]) => Some(3),
        [c, ..] if *c == want => Some(1),
        _ => None,
    }
}

/// A key can start after `before`.
fn boundary(before: &str) -> bool {
    let b = before.as_bytes();
    let last = |n: usize| &b[b.len().saturating_sub(n)..];
    let hex = |digits: &[u8]| digits.iter().all(u8::is_ascii_hexdigit);
    b.last().is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
        || matches!(last(2), [b'\\', b'n' | b'r' | b't' | b'b' | b'f'])
        || matches!(last(3), [b'%', digits @ ..] if digits.len() == 2 && hex(digits))
        || matches!(last(4), [b'\\', b'x', digits @ ..] if digits.len() == 2 && hex(digits))
        || matches!(last(6), [b'\\', b'u', digits @ ..] if digits.len() == 4 && hex(digits))
        || matches!(last(10), [b'\\', b'U', digits @ ..] if digits.len() == 8 && hex(digits))
}

/// The size of a run of at least `least` letters, digits and `extra` characters.
fn key(text: &str, least: usize, extra: &str) -> Option<usize> {
    let size = text.find(|c: char| !c.is_ascii_alphanumeric() && !extra.contains(c));
    size.or(Some(text.len())).filter(|n| *n >= least)
}

fn bearer(text: &str) -> Option<usize> {
    let (word, rest) = text.split_at_checked("bearer".len())?;
    // Python's `\s` also has the four separators.
    let token =
        rest.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '\x1c'..='\x1f'));
    if !word.eq_ignore_ascii_case("bearer") || token.len() == rest.len() {
        return None;
    }
    // Python ignores case here, so `[a-z]` also matches the last four.
    let extra = "._~+/=-\u{130}\u{131}\u{17f}\u{212a}";
    let size = key(token, 1, extra)?;
    (token[..size].chars().count() >= 8).then_some(text.len() - token.len() + size)
}

#[cfg(test)]
mod tests {
    use super::mask;

    const SECRET: &str = "abc/123+x==";

    #[test]
    fn same_as_python() {
        for (text, want) in [
            ("", ""),
            (
                "nothing to hide: risk-management, task-12345678",
                "nothing to hide: risk-management, task-12345678",
            ),
            ("key abc/123+x== bad", "key *** bad"),
            ("abc/123+x==abc/123+x==", "******"),
            ("bEaReR \u{a0} abcdefgh.i, x", "Bearer ***, x"),
            ("Bearer\x1cabcdefgh", "Bearer ***"),
            ("Bearer short", "Bearer short"),
            ("Bearer abc\u{17f}defg h", "Bearer *** h"),
            ("Bearer QUJDREVGRw==\"", "Bearer ***\""),
            ("Bearer sk-1234567890", "Bearer ***"),
            (
                "ask-12345678 _sk-12345678 9sk-12345678 sk-12345678",
                "ask-12345678 _sk-12345678 9sk-12345678 ***",
            ),
            ("(AIza01234567890123456789)", "(***)"),
            ("sk-12345678\u{301}", "***\u{301}"),
            ("sk-1234567\u{301}8", "sk-1234567\u{301}8"),
        ] {
            assert_eq!(mask(text, ["", SECRET]), want, "{text:?}");
        }
    }

    /// Marks that Rust calls alphabetic and Python doesn't, and marks that both agree on.
    #[test]
    fn combining_marks_and_other_letters() {
        for before in [
            "\u{301}", "\u{345}", "\u{93e}", "\u{5b0}", "\u{24b6}", "é", "中", "²", "٣", "\u{200d}",
        ] {
            for key in ["sk-12345678", "AIza01234567890123456789", SECRET] {
                for after in ["", "\u{301}", "\u{345}", "é", " ", "\""] {
                    let text = format!("x{before}{key}{after}");
                    assert_eq!(mask(&text, [SECRET]), format!("x{before}***{after}"), "{text:?}");
                }
            }
            assert_eq!(
                mask(&format!("{before}bearer 12345678"), []),
                format!("{before}Bearer ***")
            );
        }
    }

    #[test]
    fn escapes() {
        for before in [
            "\\n",
            "\\r",
            "\\t",
            "\\xa0",
            "\\u000a",
            "\\u00E9",
            "\\U000e0001",
            "%20",
            "%3D",
            "\\\"",
            "\\/",
        ] {
            assert_eq!(mask(&format!("{before}sk-12345678"), []), format!("{before}***"));
        }
        for form in [
            "abc\\/123+x==",
            "abc\\\\/123+x==",
            "abc\\\\u002f123+x==",
            "abc%2F123%2Bx%3D%3D",
            "abc%2f123+x%3d=",
            "abc\\u002f123\\u002bx==",
        ] {
            assert_eq!(mask(&format!("a{form}z"), [SECRET]), "a***z", "{form}");
        }
        assert_eq!(mask("k%C3%A9y k\\\"y", ["kéy", "k\"y"]), "*** ***");
    }

    #[test]
    fn matches_that_touch_or_overlap() {
        for (text, want) in [
            ("abcdefgh", "***"),                        // Two secrets share characters.
            ("sk-abcdeXYZ", "***"),                     // A secret in the middle of a key.
            ("zabcdesk-12345678", "z******"),           // A key directly after a secret.
            ("Bearer x-bearer 12345678", "Bearer ***"), // The first match ends in the second.
            ("sk-1-Bearer 12345678", "***"),
        ] {
            assert_eq!(mask(text, ["abcde", "defgh"]), want, "{text}");
        }
        assert_eq!(mask("key-1-long key-1", ["key-1", "key-1-long"]), "*** ***");
    }

    #[test]
    fn long_text_stays_cheap() {
        let start = std::time::Instant::now();
        for part in ["sk-", "Bearer ", "bearer-", "AIza", "bearer    ", "\\u0", "%2"] {
            mask(&part.repeat(100_000), ["sk-sk-sk-sk-x", "%2%2%2%2x"]);
        }
        assert!(start.elapsed().as_secs() < 5);
    }
}
