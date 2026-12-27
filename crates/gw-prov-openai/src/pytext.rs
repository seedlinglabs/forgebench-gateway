//! Text that Python would have made.

use crate::unprintable::printable;
use gw_types::{Number, Value};
use std::fmt::Write as _;

/// Python's `str(value)`.
pub(crate) fn str_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        _ => {
            let mut out = String::new();
            repr(value, &mut out);
            out
        }
    }
}

/// Python's `repr(value)`.
fn repr(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(number) => repr_number(number, out),
        Value::String(text) => repr_str(text, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                out.push_str(if i > 0 { ", " } else { "" });
                repr(item, out);
            }
            out.push(']');
        }
        Value::Object(members) => {
            out.push('{');
            for (i, (name, item)) in members.iter().enumerate() {
                out.push_str(if i > 0 { ", " } else { "" });
                repr_str(name, out);
                out.push_str(": ");
                repr(item, out);
            }
            out.push('}');
        }
    }
}

fn repr_number(number: &Number, out: &mut String) {
    if number.is_int() {
        return out.push_str(if number.as_str() == "-0" { "0" } else { number.as_str() });
    }
    let value = number.as_f64();
    match Number::from_f64(value) {
        Some(text) => out.push_str(text.as_str()),
        None => out.push_str(if value > 0.0 { "inf" } else { "-inf" }),
    }
}

fn repr_str(text: &str, out: &mut String) {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    out.push(quote);
    for c in text.chars() {
        // Writing to a String can't fail.
        let _ = match c {
            '\n' => out.write_str("\\n"),
            '\r' => out.write_str("\\r"),
            '\t' => out.write_str("\\t"),
            _ if c == quote || c == '\\' => write!(out, "\\{c}"),
            _ if printable(c) => out.write_char(c),
            '\0'..='\u{ff}' => write!(out, "\\x{:02x}", u32::from(c)),
            '\0'..='\u{ffff}' => write!(out, "\\u{:04x}", u32::from(c)),
            _ => write!(out, "\\U{:08x}", u32::from(c)),
        };
    }
    out.push(quote);
}

/// Python's `str.isspace` for one character.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use gw_types::JsonText;

    #[test]
    fn repr_is_pythons() {
        let text = r#"{"a":[1,1.0,-0,1e16,true,null],"it's":"\u0000\n\u00ad\"é"}"#;
        let value = JsonText::provider(Bytes::from_static(text.as_bytes())).unwrap().value();
        assert_eq!(
            str_of(&value),
            r#"{'a': [1, 1.0, 0, 1e+16, True, None], "it's": '\x00\n\xad"é'}"#
        );
    }
}
