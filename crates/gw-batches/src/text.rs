//! Small rules that must give the same answer as Python.

use gw_types::{PyStyle, Value, py_dumps};
use sha2::{Digest, Sha256};

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

/// SHA-256 in hexadecimal.
pub(crate) fn digest(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

/// Names a private value in an index. The hash of the fields as a JSON list.
pub fn fingerprint(fields: &[&str]) -> String {
    let list = Value::Array(fields.iter().map(|field| Value::from(*field)).collect());
    // A list of strings always has a JSON form.
    digest(py_dumps(&list, PyStyle::Compact).unwrap_or_default().as_bytes())
}

/// `N` random bytes in hexadecimal.
pub(crate) fn token<const N: usize>() -> String {
    hex(&rand::random::<[u8; N]>())
}

pub(crate) fn is_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// True where Python's `not text.strip()` is.
pub(crate) fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// `PREFIX[A-Za-z0-9][A-Za-z0-9_-]{0,127}`, the provider's IDs.
pub(crate) fn is_remote(text: &str, prefix: &str) -> bool {
    text.strip_prefix(prefix).is_some_and(|id| {
        (1..=128).contains(&id.len())
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            && id.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
    })
}

/// The model itself, or a dated snapshot of it.
pub(crate) fn is_model(reported: &str, upstream: &str) -> bool {
    reported.strip_prefix(upstream).is_some_and(|date| {
        date.is_empty()
            || date.len() == 11
                && date.bytes().enumerate().all(|(at, b)| match at {
                    0 | 5 | 8 => b == b'-',
                    _ => b.is_ascii_digit(),
                })
    })
}

/// Python's `==` for two JSON values: the order of members doesn't count.
pub(crate) fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Object(a), Value::Object(b)) => {
            // Both files hold up to 1,000 members here, almost always in one order.
            a.len() == b.len()
                && (a.iter().zip(b).all(|(x, y)| x.0 == y.0 && same(&x.1, &y.1))
                    || a.iter().all(|(name, x)| {
                        b.iter().find(|(other, _)| other == name).is_some_and(|(_, y)| same(x, y))
                    }))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(x, y)| same(x, y))
        }
        _ => a == b,
    }
}

pub(crate) fn object<const N: usize>(members: [(&str, Value); N]) -> Value {
    Value::Object(members.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

/// The members of an object by name.
pub(crate) fn index(value: &Value) -> std::collections::HashMap<&str, &Value> {
    value.as_object().unwrap_or_default().iter().map(|(name, value)| (&**name, value)).collect()
}

/// A member that is there and not null.
pub(crate) fn get<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.get(name).filter(|member| !member.is_null())
}

/// The names of an object's members are all in `allowed`.
pub(crate) fn only(value: &Value, allowed: &[&str]) -> bool {
    value.as_object().is_some_and(|m| m.iter().all(|(name, _)| allowed.contains(&&**name)))
}

/// An object with exactly these members.
pub(crate) fn exactly(value: &Value, names: &[&str]) -> bool {
    only(value, names) && value.as_object().is_some_and(|members| members.len() == names.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(is_model("gpt-4o", "gpt-4o") && is_model("gpt-4o-2026-01-02", "gpt-4o"));
        for bad in ["gpt-4", "gpt-4o-mini", "gpt-4o-2026-01-0x", "gpt-4o-2026-01-02 ", "gpt-4o\n"] {
            assert!(!is_model(bad, "gpt-4o"), "{bad}");
        }
        assert!(is_remote("file-a_-", "file-") && !is_remote("file--a", "file-"));
        assert!(!is_remote(&format!("file-{}", "a".repeat(129)), "file-"));
        // hashlib.sha256(b'["openai","\\u00e9"]').hexdigest()
        assert_eq!(fingerprint(&["openai", "\u{e9}"]), digest(br#"["openai","\u00e9"]"#));
    }

    #[test]
    fn equality_ignores_member_order_only() {
        let read = |t: &'static str| {
            gw_types::JsonText::client(t.into()).map(|t| t.value()).unwrap_or(Value::Null)
        };
        assert!(same(&read(r#"{"a":[1],"b":2}"#), &read(r#"{"b":2,"a":[1]}"#)));
        assert!(!same(&read(r#"{"a":[1,2]}"#), &read(r#"{"a":[2,1]}"#)));
        assert!(!same(&read(r#"{"a":1}"#), &read(r#"{"a":1,"b":1}"#)));
    }
}
