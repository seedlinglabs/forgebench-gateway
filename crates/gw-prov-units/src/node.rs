//! Walks JSON that already passed a parser, without building a tree.
//!
//! A reply can hold a million floats. Spans keep their exact text and cost no allocation.

use gw_types::JsonText;
use memchr::{memchr2, memchr3};
use std::borrow::Cow;

/// One value inside a parsed text.
#[derive(Clone, Copy)]
pub(crate) struct Node<'a> {
    text: &'a JsonText,
    start: usize,
    end: usize,
    /// The parser already found the members of the whole text.
    root: bool,
}

impl<'a> Node<'a> {
    pub(crate) fn root(text: &'a JsonText) -> Self {
        let bytes = text.bytes();
        let end = bytes.iter().rposition(|b| !b.is_ascii_whitespace()).map_or(0, |at| at + 1);
        Self { text, start: space(bytes, 0), end, root: true }
    }

    fn at(text: &'a JsonText, start: usize) -> Self {
        Self { text, start, end: skip(text.bytes(), start), root: false }
    }

    pub(crate) fn span(self) -> std::ops::Range<usize> {
        self.start..self.end
    }

    /// The exact source text.
    pub(crate) fn raw(self) -> &'a [u8] {
        self.text.bytes().get(self.start..self.end).unwrap_or_default()
    }

    fn first(self) -> u8 {
        self.raw().first().copied().unwrap_or_default()
    }

    pub(crate) fn is_object(self) -> bool {
        self.first() == b'{'
    }

    pub(crate) fn is_array(self) -> bool {
        self.first() == b'['
    }

    pub(crate) fn is_string(self) -> bool {
        self.first() == b'"'
    }

    pub(crate) fn is_null(self) -> bool {
        self.first() == b'n'
    }

    pub(crate) fn bool(self) -> Option<bool> {
        match self.first() {
            b't' => Some(true),
            b'f' => Some(false),
            _ => None,
        }
    }

    /// The decoded string.
    pub(crate) fn text(self) -> Option<Cow<'a, str>> {
        if !self.is_string() {
            return None;
        }
        let raw = self.raw();
        let inner = raw.get(1..raw.len().checked_sub(1)?)?;
        if memchr::memchr(b'\\', inner).is_none() {
            return std::str::from_utf8(inner).ok().map(Cow::Borrowed);
        }
        match self.text.value_at(self.span())? {
            gw_types::Value::String(text) => Some(Cow::Owned(text)),
            _ => None,
        }
    }

    pub(crate) fn is(self, text: &str) -> bool {
        self.text().is_some_and(|t| t == text)
    }

    /// The source text of a number.
    pub(crate) fn number(self) -> Option<&'a str> {
        matches!(self.first(), b'-' | b'0'..=b'9')
            .then(|| std::str::from_utf8(self.raw()).ok())
            .flatten()
    }

    /// Python's `type(x) is int`. Anything beyond an `i128` becomes its nearest end.
    pub(crate) fn int(self) -> Option<i128> {
        let text = self.number().filter(|t| !t.contains(['.', 'e', 'E']))?;
        let end = if text.starts_with('-') { i128::MIN } else { i128::MAX };
        Some(text.parse().unwrap_or(end))
    }

    /// `type(x) is int and x >= 0`.
    pub(crate) fn count(self) -> Option<u128> {
        self.int().and_then(|n| u128::try_from(n).ok())
    }

    /// The digits of a [`count`](Self::count), however many.
    pub(crate) fn digits(self) -> Option<&'a str> {
        self.count()?;
        self.number().map(|text| if text == "-0" { "0" } else { text })
    }

    /// A number that fits a double. Huge integers don't, as in `math.isfinite`.
    pub(crate) fn is_finite(self) -> bool {
        let raw = self.raw();
        if !matches!(self.first(), b'-' | b'0'..=b'9') {
            return false;
        }
        // 300 digits without an exponent can't overflow.
        raw.len() <= 300 && !raw.iter().any(|b| matches!(b, b'e' | b'E'))
            || self.number().and_then(|n| n.parse::<f64>().ok()).is_some_and(f64::is_finite)
    }

    /// Python's `bool(x)`.
    pub(crate) fn is_truthy(self) -> bool {
        match self.first() {
            b'"' => self.raw().len() > 2,
            b'[' => self.items().next().is_some(),
            b'{' => self.members().next().is_some(),
            b't' => true,
            b'f' | b'n' => false,
            _ => self.number().and_then(|n| n.parse::<f64>().ok()).is_some_and(|n| n != 0.0),
        }
    }

    /// The elements. Nothing for other types.
    pub(crate) fn items(self) -> Items<'a> {
        Items(Cursor::new(self, b'['))
    }

    /// The members in order, repeated ones included. Nothing for other types.
    pub(crate) fn members(self) -> Members<'a> {
        Members(Cursor::new(self, b'{'))
    }

    /// One member. The last of several with this name counts.
    pub(crate) fn get(self, name: &str) -> Option<Node<'a>> {
        if self.root {
            let span = self.text.member(name)?;
            return Some(Self { text: self.text, start: span.start, end: span.end, root: false });
        }
        self.members().filter(|(key, _)| key.is(name)).last().map(|(_, value)| value)
    }

    pub(crate) fn has(self, name: &str) -> bool {
        self.get(name).is_some()
    }
}

#[derive(Clone)]
struct Cursor<'a> {
    text: &'a JsonText,
    /// `None` at the end.
    at: Option<usize>,
}

impl<'a> Cursor<'a> {
    fn new(node: Node<'a>, open: u8) -> Self {
        let mut cursor = Self { text: node.text, at: None };
        if node.first() == open {
            cursor.move_to(node.start + 1);
        }
        cursor
    }

    fn move_to(&mut self, at: usize) {
        let at = space(self.text.bytes(), at);
        let more = !matches!(self.text.bytes().get(at), None | Some(b']' | b'}'));
        self.at = more.then_some(at);
    }

    /// Step over the comma after a value.
    fn after(&mut self, end: usize) {
        let at = space(self.text.bytes(), end);
        match self.text.bytes().get(at) {
            Some(b',') => self.move_to(at + 1),
            _ => self.at = None,
        }
    }
}

#[derive(Clone)]
pub(crate) struct Items<'a>(Cursor<'a>);

impl<'a> Iterator for Items<'a> {
    type Item = Node<'a>;
    fn next(&mut self) -> Option<Node<'a>> {
        let node = Node::at(self.0.text, self.0.at?);
        self.0.after(node.end);
        Some(node)
    }
}

pub(crate) struct Members<'a>(Cursor<'a>);

impl<'a> Iterator for Members<'a> {
    type Item = (Node<'a>, Node<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        let bytes = self.0.text.bytes();
        let key = Node::at(self.0.text, self.0.at?);
        let colon = space(bytes, key.end);
        let value = Node::at(self.0.text, space(bytes, colon + 1));
        self.0.after(value.end);
        Some((key, value))
    }
}

fn space(bytes: &[u8], mut at: usize) -> usize {
    while matches!(bytes.get(at), Some(b' ' | b'\n' | b'\r' | b'\t')) {
        at += 1;
    }
    at
}

/// The end of the string that opens at `at`.
fn string_end(bytes: &[u8], at: usize) -> usize {
    let mut at = at + 1;
    while let Some(found) = bytes.get(at..).and_then(|rest| memchr2(b'"', b'\\', rest)) {
        at += found;
        if bytes.get(at) == Some(&b'"') {
            return at + 1;
        }
        at += 2;
    }
    bytes.len()
}

/// The end of the value that starts at `start`. The text is known to be valid.
fn skip(bytes: &[u8], start: usize) -> usize {
    let rest = bytes.get(start..).unwrap_or_default();
    match rest.first() {
        None => start,
        Some(b'"') => string_end(bytes, start),
        Some(b'{' | b'[') => {
            // A flat list, such as a vector: nothing before its end opens a string or a list.
            if rest.first() == Some(&b'[')
                && let Some(inner) = rest.get(1..)
                && let Some(end) = memchr3(b']', b'"', b'[', inner)
                && inner.get(end) == Some(&b']')
            {
                return start + end + 2;
            }
            let (mut at, mut depth) = (start, 0usize);
            while let Some(byte) = bytes.get(at) {
                match byte {
                    b'"' => {
                        at = string_end(bytes, at);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return at + 1;
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
            bytes.len()
        }
        Some(_) => {
            let end = |b: &u8| matches!(b, b',' | b']' | b'}' | b' ' | b'\n' | b'\r' | b'\t');
            start + rest.iter().position(end).unwrap_or(rest.len())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn parse(text: &str) -> JsonText {
        JsonText::provider(bytes::Bytes::copy_from_slice(text.as_bytes())).unwrap()
    }

    #[test]
    fn walks() {
        let text =
            parse(r#" { "a\u0062" : [ 1 , -2.5e1,"x\"]" , {"k":[]} ] ,"n":null,"n":"é\n"} "#);
        let root = Node::root(&text);
        let list = root.get("ab").unwrap();
        let raw: Vec<_> = list.items().map(|n| std::str::from_utf8(n.raw()).unwrap()).collect();
        assert_eq!(raw, ["1", "-2.5e1", r#""x\"]""#, r#"{"k":[]}"#]);
        assert_eq!(root.get("n").unwrap().text().unwrap(), "é\n");
        assert_eq!(root.members().count(), 3);
        assert_eq!(root.items().count() + list.members().count(), 0);
        assert!(root.span() == (1..text.bytes().len() - 1));
    }

    #[test]
    fn finds_the_end_of_lists() {
        for list in ["[]", "[1, 2]", "[{}]", "[{\"a\":\"]\"}]", "[[1],[2]]", "[1,[]]", "[\"]\"]"] {
            let text = parse(&format!("{{\"a\":{list} ,\"b\":0}}"));
            let (_, value) = Node::root(&text).members().next().unwrap();
            assert_eq!(value.raw(), list.as_bytes());
        }
    }

    #[test]
    fn numbers() {
        let text = parse("[0,-0,1.0,-1,1e999,99999999999999999999999999999999999999999]");
        let all: Vec<_> = Node::root(&text).items().collect();
        let counts: Vec<_> = all.iter().map(|n| n.count()).collect();
        assert_eq!(counts, [Some(0), Some(0), None, None, None, Some(i128::MAX as u128)]);
        let finite: Vec<_> = all.iter().map(|n| n.is_finite()).collect();
        assert_eq!(finite, [true, true, true, true, false, true]);
        let truthy: Vec<_> = all.iter().map(|n| n.is_truthy()).collect();
        assert_eq!(truthy, [false, false, true, true, true, true]);
        let huge = parse(&"9".repeat(400));
        assert!(!Node::root(&huge).is_finite());
    }
}
