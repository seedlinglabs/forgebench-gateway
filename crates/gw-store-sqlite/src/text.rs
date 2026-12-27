//! Text that must match what Python writes, and the parts of Python's parsing that matter.

use gw_types::{JsonText, PyStyle, Value, py_dumps};
use rand::RngCore;

/// `json.dumps` of a list of strings.
pub(crate) fn dump_list<S: AsRef<str>>(items: &[S], style: PyStyle) -> String {
    let list = items.iter().map(|item| Value::String(item.as_ref().to_owned())).collect();
    // Strings always have a JSON form. Only numbers can fail. An empty text parses as
    // no list at all, so even an impossible failure grants nothing.
    py_dumps(&Value::Array(list), style).unwrap_or_default()
}

/// A JSON array that holds only strings. None for anything else, including a lone
/// surrogate, which no request can name.
pub(crate) fn parse_list(text: &str) -> Option<Vec<String>> {
    string_list(JsonText::client(text.as_bytes().to_vec().into()).ok()?.value())
}

pub(crate) fn string_list(value: Value) -> Option<Vec<String>> {
    let Value::Array(items) = value else { return None };
    items
        .into_iter()
        .map(|item| match item {
            Value::String(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// True where Python's `not value.strip()` is.
pub(crate) fn blank(value: &str) -> bool {
    value.chars().all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `int(text)` for ASCII digits. `Err(true)` means the number is too large for us.
pub(crate) fn py_int(text: &str) -> Result<i128, bool> {
    let text = text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c));
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    if !digits.split('_').all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())) {
        return Err(false);
    }
    let value: i128 = digits.replace('_', "").parse().map_err(|_| true)?;
    Ok(if negative { -value } else { value })
}

pub(crate) fn is_hex32(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `uuid4().hex`.
pub(crate) fn uuid4_hex() -> String {
    let mut bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut bytes);
    let value = u128::from_be_bytes(bytes) & !(0xf << 76) & !(0x3 << 62) | 0x4 << 76 | 0x2 << 62;
    format!("{value:032x}")
}

/// The request ID formats of `budget_evidence.valid_id`.
pub(crate) fn valid_request_id(provider: &str, id: &str) -> bool {
    match provider {
        "openai" => id.strip_prefix("req_").is_some_and(is_hex32),
        "anthropic" => id.strip_prefix("req_01").is_some_and(|rest| {
            rest.len() == 22
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() && !matches!(b, b'0' | b'I' | b'O' | b'l'))
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_round_trip() {
        let items = ["a\"\\/\n\u{1}\u{7f}", "\u{e9}\u{1f600}", ""];
        let text = dump_list(&items, PyStyle::Default);
        assert_eq!(text, r#"["a\"\\/\n\u0001\u007f", "\u00e9\ud83d\ude00", ""]"#);
        assert_eq!(parse_list(&text).unwrap(), items);
        assert_eq!(parse_list(" [ ] ").unwrap(), Vec::<String>::new());
        for bad in [
            "",
            "[",
            "[1]",
            "[\"a\",]",
            "[\"a\"]x",
            "{}",
            r#"["\ud800"]"#,
            r#"["\ud800\u0041"]"#,
            "[\"\n\"]",
            "[\"a\" \"b\"]",
            "[]]",
        ] {
            assert_eq!(parse_list(bad), None, "{bad}");
        }
    }

    #[test]
    fn integers_follow_python() {
        assert_eq!(py_int(" +1_0 "), Ok(10));
        assert_eq!(py_int("-0"), Ok(0));
        for bad in ["", "_1", "1_", "1__0", "1.0", "--1", "0x1"] {
            assert_eq!(py_int(bad), Err(false), "{bad}");
        }
        assert_eq!(py_int(&"9".repeat(60)), Err(true));
    }

    #[test]
    fn ids() {
        let id = uuid4_hex();
        assert!(is_hex32(&id));
        assert_eq!(&id[12..13], "4");
        assert!(matches!(&id[16..17], "8" | "9" | "a" | "b"));
        assert!(valid_request_id("anthropic", "req_011111111111111111111111"));
        assert!(!valid_request_id("anthropic", "req_01l111111111111111111111"));
    }
}
