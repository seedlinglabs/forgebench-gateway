//! Short questions about parsed JSON, with Python's answers.

use gw_types::{PyStyle, Value, py_dumps};
use sha2::{Digest, Sha256};

/// An object whose keys are all in `names`.
pub(crate) fn only(value: &Value, names: &[&str]) -> bool {
    value.as_object().is_some_and(|members| members.iter().all(|(k, _)| names.contains(&&**k)))
}

/// An object with exactly these keys.
pub(crate) fn exactly(value: &Value, names: &[&str]) -> bool {
    only(value, names) && value.as_object().is_some_and(|members| members.len() == names.len())
}

pub(crate) fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name)?.as_str()
}

/// Python's `type(x) is int`. Numbers beyond 128 bits are out of every range used here.
pub(crate) fn int(value: Option<&Value>) -> Option<i128> {
    value?.as_number().filter(|number| number.is_int())?.as_str().parse().ok()
}

/// Python's `body.get(name, default)` compared with a text.
pub(crate) fn absent_or(value: &Value, name: &str, wanted: &str) -> bool {
    value.get(name).is_none_or(|value| value.as_str() == Some(wanted))
}

pub(crate) fn absent_or_false(value: &Value, name: &str) -> bool {
    value.get(name).is_none_or(|value| value.as_bool() == Some(false))
}

pub(crate) fn absent_or_text(value: &Value, name: &str) -> bool {
    value.get(name).is_none_or(|value| value.as_str().is_some())
}

/// Missing and null are the same.
pub(crate) fn none(value: Option<&Value>) -> bool {
    value.is_none_or(Value::is_null)
}

pub(crate) fn is_empty_list(value: &Value) -> bool {
    value.as_array().is_some_and(<[_]>::is_empty)
}

/// The value if the list holds one.
pub(crate) fn single(value: Option<&Value>) -> Option<&Value> {
    match value?.as_array()? {
        [item] => Some(item),
        _ => None,
    }
}

/// A prefix followed by 1 to 250 characters of `A-Za-z0-9_-`, but not by the gateway's own mark.
pub(crate) fn is_provider_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix).is_some_and(|rest| {
        (1..=250).contains(&rest.len()) && !rest.starts_with("fb_") && rest.bytes().all(is_word)
    })
}

/// `[A-Za-z0-9_-]`
pub(crate) fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

/// `resp_fb_` and 64 hexadecimal digits.
pub(crate) fn is_handle(text: &str) -> bool {
    text.strip_prefix("resp_fb_").is_some_and(|rest| {
        rest.len() == 64 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `fingerprint` of `resource_ledger.py`.
pub(crate) fn fingerprint(fields: &[&str]) -> String {
    let list = Value::Array(fields.iter().map(|field| Value::from(*field)).collect());
    // Writing a flat list of texts can't fail.
    let encoded = py_dumps(&list, PyStyle::Compact).unwrap_or_default();
    hex(&Sha256::digest(encoded))
}

/// `digest` of `stored_functions.py`.
pub(crate) fn digest(value: &Value) -> Option<String> {
    let encoded = py_dumps(value, PyStyle::CanonicalSortedUnicode).ok()?;
    Some(hex(&Sha256::digest(encoded)))
}

pub(crate) fn encode(value: &Value) -> Option<String> {
    py_dumps(value, PyStyle::CompactUnicode).ok()
}
