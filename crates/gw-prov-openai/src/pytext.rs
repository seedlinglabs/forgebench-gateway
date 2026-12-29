//! Text that Python would have made.

use gw_types::{Number, Value, text};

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
        Value::String(value) => text::repr(value, out),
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
                text::repr(name, out);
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
