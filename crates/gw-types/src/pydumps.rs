//! Section 4: output that must match Python's `json.dumps`.

use crate::{JsonError, MAX_JSON_DEPTH, Number, Value};
use std::fmt::Write;

/// Exact copies of `json.dumps`. Floats print as `repr()` prints them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PyStyle {
    /// `separators=(",", ":")`, ASCII, `sort_keys`. Replay fingerprints, slot policies.
    CanonicalSorted,
    /// `separators=(",", ":")`, non-ASCII kept, `sort_keys`. Stored function digests.
    CanonicalSortedUnicode,
    /// `separators=(",", ":")`, ASCII. Scope names, terms, minute policies.
    Compact,
    /// Default separators `", "` and `": "`, ASCII. SQLite minute policy, key grants, tool
    /// arguments.
    Default,
    /// Default separators, non-ASCII kept. Prompt sizing.
    DefaultUnicode,
    /// `separators=(",", ":")`, non-ASCII kept. Provider bodies.
    CompactUnicode,
}

/// The text Python would write for this value.
///
/// It fails only for a tree deeper than twice [`MAX_JSON_DEPTH`], and for a float beyond the
/// range of a double. A client's text can give neither. `at` is always 0.
pub fn py_dumps(value: &Value, style: PyStyle) -> Result<String, JsonError> {
    let (item, colon) = match style {
        PyStyle::Default | PyStyle::DefaultUnicode => (", ", ": "),
        _ => (",", ":"),
    };
    let writer = Writer {
        item,
        colon,
        ascii: matches!(style, PyStyle::CanonicalSorted | PyStyle::Compact | PyStyle::Default),
        sort: matches!(style, PyStyle::CanonicalSorted | PyStyle::CanonicalSortedUnicode),
    };
    let mut out = String::new();
    writer.value(value, 1, &mut out)?;
    Ok(out)
}

/// Leaves room for a parsed value inside the envelopes that stores add.
const MAX_DEPTH: usize = 2 * MAX_JSON_DEPTH;

struct Writer {
    item: &'static str,
    colon: &'static str,
    ascii: bool,
    sort: bool,
}

impl Writer {
    fn value(&self, value: &Value, depth: usize, out: &mut String) -> Result<(), JsonError> {
        if depth > MAX_DEPTH && matches!(value, Value::Array(_) | Value::Object(_)) {
            return Err(JsonError { at: 0, what: "nested too deeply" });
        }
        match value {
            Value::Null => out.push_str("null"),
            Value::Bool(true) => out.push_str("true"),
            Value::Bool(false) => out.push_str("false"),
            Value::Number(number) => write_number(number, out)?,
            Value::String(text) => self.string(text, out),
            Value::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(self.item);
                    }
                    self.value(item, depth + 1, out)?;
                }
                out.push(']');
            }
            Value::Object(members) => {
                let mut members: Vec<_> = members.iter().collect();
                if self.sort {
                    // UTF-8 bytes sort in the same order as code points.
                    members.sort_by(|a, b| a.0.cmp(&b.0));
                }
                out.push('{');
                for (i, (key, member)) in members.into_iter().enumerate() {
                    if i > 0 {
                        out.push_str(self.item);
                    }
                    self.string(key, out);
                    out.push_str(self.colon);
                    self.value(member, depth + 1, out)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }

    fn string(&self, text: &str, out: &mut String) {
        out.push('"');
        for c in text.chars() {
            match c {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{8}' => out.push_str("\\b"),
                '\u{c}' => out.push_str("\\f"),
                ' '..='~' => out.push(c),
                // Python escapes DEL only in ASCII mode.
                _ if !self.ascii && c >= ' ' => out.push(c),
                _ => {
                    for unit in c.encode_utf16(&mut [0; 2]) {
                        // Writing to a String can't fail.
                        let _ = write!(out, "\\u{unit:04x}");
                    }
                }
            }
        }
        out.push('"');
    }
}

fn write_number(number: &Number, out: &mut String) -> Result<(), JsonError> {
    if number.is_int() {
        out.push_str(if number.as_str() == "-0" { "0" } else { number.as_str() });
        return Ok(());
    }
    let value = number.as_f64();
    if !value.is_finite() {
        return Err(JsonError { at: 0, what: "number out of range" });
    }
    out.push_str(&float_repr(value));
    Ok(())
}

/// Python's `repr` of a finite float: the shortest digits that read back the same, and an
/// exponent below 1e-4 and from 1e16.
pub(crate) fn float_repr(value: f64) -> String {
    let mut text = format!("{value:e}");
    // Two shortest texts can be equally close, as for 1832919029306661.25. Rust then takes the
    // upper one and Python the even one. Formatting with a fixed number of digits rounds a tie
    // to even, so prefer that text if it reads back the same.
    let digits = text.bytes().take_while(|c| *c != b'e').filter(u8::is_ascii_digit).count();
    let even = format!("{value:.*e}", digits.saturating_sub(1));
    if even != text && even.parse() == Ok(value) {
        text = even;
    }
    let Some((digits, exponent)) = text.split_once('e') else { return text };
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if !(-4..16).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{digits}e{sign}{:02}", exponent.unsigned_abs());
    }
    let (sign, digits) = match digits.strip_prefix('-') {
        Some(digits) => ("-", digits.replace('.', "")),
        None => ("", digits.replace('.', "")),
    };
    let Ok(whole) = usize::try_from(exponent) else {
        let zeros = "0".repeat(exponent.unsigned_abs() as usize - 1);
        return format!("{sign}0.{zeros}{digits}");
    };
    // At least one digit on each side of the point.
    let digits = format!("{digits:0<width$}", width = whole + 2);
    let (whole, fraction) = digits.split_at(whole + 1);
    format!("{sign}{whole}.{fraction}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonText;

    fn dump(text: &str, style: PyStyle) -> String {
        let text = JsonText::client(text.to_owned().into()).unwrap();
        py_dumps(&text.value(), style).unwrap()
    }

    #[test]
    fn styles() {
        let text = "{\"b\":[1,-0,2.50],\"\\ud83d\\ude00\":\"\u{7f}é\\u0001/\\\"\\\\\",\"a\":{}}";
        let ascii = r#""\ud83d\ude00":"\u007f\u00e9\u0001/\"\\""#;
        assert_eq!(dump(text, PyStyle::Compact), format!(r#"{{"b":[1,0,2.5],{ascii},"a":{{}}}}"#));
        assert_eq!(
            dump(text, PyStyle::CanonicalSorted),
            format!(r#"{{"a":{{}},"b":[1,0,2.5],{ascii}}}"#)
        );
        assert_eq!(
            dump(text, PyStyle::Default),
            r#"{"b": [1, 0, 2.5], "\ud83d\ude00": "\u007f\u00e9\u0001/\"\\", "a": {}}"#
        );
        let unicode = "\"\u{1f600}\":\"\u{7f}é\\u0001/\\\"\\\\\"";
        assert_eq!(
            dump(text, PyStyle::CompactUnicode),
            format!("{{\"b\":[1,0,2.5],{unicode},\"a\":{{}}}}")
        );
    }

    #[test]
    fn floats_print_like_python() {
        for (text, want) in [
            ("1.0", "1.0"),
            ("-0.0", "-0.0"),
            ("1e2", "100.0"),
            ("0.0001", "0.0001"),
            ("0.00001", "1e-05"),
            ("1.5e-7", "1.5e-07"),
            ("1e15", "1000000000000000.0"),
            ("1e16", "1e+16"),
            ("1.25e22", "1.25e+22"),
            ("1e100", "1e+100"),
            ("5e-324", "5e-324"),
            ("1e-400", "0.0"),
            ("0.1", "0.1"),
            ("-12.5", "-12.5"),
            ("0.00123", "0.00123"),
            ("1832919029306661.25", "1832919029306661.2"),
            ("1832919029306661.75", "1832919029306661.8"),
            ("123456789012345678.0", "1.2345678901234568e+17"),
            ("9007199254740993.0", "9007199254740992.0"),
        ] {
            assert_eq!(dump(text, PyStyle::Compact), want);
        }
        let big = "9".repeat(4000);
        assert_eq!(dump(&big, PyStyle::Compact), big);
    }

    #[test]
    fn built_trees_can_fail_but_not_overflow_the_stack() {
        let mut value = Value::Null;
        for _ in 0..=MAX_DEPTH {
            value = Value::Array(vec![value]);
        }
        assert_eq!(py_dumps(&value, PyStyle::Compact).unwrap_err().what, "nested too deeply");
    }
}
