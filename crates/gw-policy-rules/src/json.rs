//! Python's reading of decoded JSON: `dict.get`, truth, `type(x) is int`.

use crate::types::Value;

/// The last duplicate wins, as in `json.loads`.
pub(crate) fn get<'a>(object: &'a [(String, Value)], name: &str) -> Option<&'a Value> {
    object
        .iter()
        .rev()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
}

pub(crate) fn object(value: Option<&Value>) -> Option<&[(String, Value)]> {
    match value {
        Some(Value::Object(members)) => Some(members),
        _ => None,
    }
}

pub(crate) fn array(value: Option<&Value>) -> Option<&[Value]> {
    match value {
        Some(Value::Array(items)) => Some(items),
        _ => None,
    }
}

pub(crate) fn string(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::String(text)) => Some(text),
        _ => None,
    }
}

/// `value is not None`
pub(crate) fn present(value: Option<&Value>) -> bool {
    !matches!(value, None | Some(Value::Null))
}

/// `bool(value)`
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64() != 0.0,
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(members)) => !members.is_empty(),
    }
}

/// The objects of a list. Anything else yields nothing.
pub(crate) fn objects(value: Option<&Value>) -> impl Iterator<Item = &[(String, Value)]> {
    array(value)
        .unwrap_or_default()
        .iter()
        .filter_map(|item| object(Some(item)))
}

/// `not text.strip()`. Python also strips the four ASCII separators.
pub(crate) fn blank(text: &str) -> bool {
    text.chars()
        .all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}
