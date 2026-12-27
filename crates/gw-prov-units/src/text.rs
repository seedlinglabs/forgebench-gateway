//! Python's rules for text, and JSON output.

use crate::node::Node;
use crate::unprintable::UNPRINTABLE;
use bytes::Bytes;
use gw_types::{PyStyle, Value, py_dumps};

/// `str.isspace` for one character. Unlike Rust, Python counts four separators as space.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\x1c'..='\x1f').contains(&c)
}

/// `bool(text.strip())`.
pub(crate) fn is_filled(text: &str) -> bool {
    !text.chars().all(is_space)
}

/// `text == text.strip()`.
pub(crate) fn is_stripped(text: &str) -> bool {
    !text.starts_with(is_space) && !text.ends_with(is_space)
}

/// `str.isprintable`.
pub(crate) fn is_printable(text: &str) -> bool {
    !text.chars().any(|c| {
        let code = u32::from(c);
        let after = UNPRINTABLE.partition_point(|&(first, _)| first <= code);
        after.checked_sub(1).and_then(|i| UNPRINTABLE.get(i)).is_some_and(|&(_, last)| code <= last)
    })
}

/// Text that holds more than space.
pub(crate) fn filled(node: Node<'_>) -> bool {
    // Most text starts with a letter. Don't decode a long prompt to see that.
    node.raw().get(1).is_some_and(|c| node.is_string() && c.is_ascii_alphanumeric())
        || node.text().is_some_and(|text| is_filled(&text))
}

/// Text of at least one character.
pub(crate) fn nonempty(node: Node<'_>) -> bool {
    node.is_string() && node.raw().len() > 2
}

/// A list with at least one element, all of which pass.
pub(crate) fn list_of(node: Node<'_>, test: impl Fn(Node<'_>) -> bool) -> bool {
    let mut items = node.items().peekable();
    items.peek().is_some() && items.all(test)
}

/// Integers from 0.
pub(crate) fn indexes(node: Node<'_>) -> bool {
    list_of(node, |n| n.count().is_some())
}

/// One JSON string, as `json.dumps(ensure_ascii=False)` writes it.
pub(crate) fn quoted(text: &str) -> String {
    // A string always has a JSON form.
    py_dumps(&Value::from(text), PyStyle::CompactUnicode).unwrap_or_default()
}

/// Builds an object from parts that are JSON already. Names are plain ASCII.
pub(crate) struct Object(Vec<u8>);

impl Object {
    pub(crate) fn new() -> Self {
        Self(vec![b'{'])
    }

    pub(crate) fn with(mut self, name: &str, value: impl AsRef<[u8]>) -> Self {
        self.set(name, value);
        self
    }

    pub(crate) fn set(&mut self, name: &str, value: impl AsRef<[u8]>) {
        if self.0.len() > 1 {
            self.0.push(b',');
        }
        self.0.push(b'"');
        self.0.extend_from_slice(name.as_bytes());
        self.0.extend_from_slice(b"\":");
        self.0.extend_from_slice(value.as_ref());
    }

    pub(crate) fn end(mut self) -> Bytes {
        self.0.push(b'}');
        self.0.into()
    }
}

/// An array of parts that are JSON already.
pub(crate) fn array<T: AsRef<[u8]>>(items: impl IntoIterator<Item = T>) -> Vec<u8> {
    let mut out = vec![b'['];
    for item in items {
        if out.len() > 1 {
            out.push(b',');
        }
        out.extend_from_slice(item.as_ref());
    }
    out.push(b']');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_text_rules() {
        assert!(!is_filled(" \x1c\u{3000}\u{85}\n") && is_filled(" a") && !is_filled(""));
        assert!(is_stripped("a b") && is_stripped("") && !is_stripped("a\x1f"));
        for (text, want) in
            [("", true), ("aé 日", true), ("\u{a0}", false), ("a\n", false), ("\u{378}", false)]
        {
            assert_eq!(is_printable(text), want, "{text:?}");
        }
        assert_eq!(quoted("a\"é\n"), r#""a\"é\n""#);
        assert_eq!(array(["1", "2"]), b"[1,2]");
        assert_eq!(array::<&str>([]), b"[]");
        assert_eq!(Object::new().with("a", "1").with("b", "[]").end(), r#"{"a":1,"b":[]}"#);
    }
}
