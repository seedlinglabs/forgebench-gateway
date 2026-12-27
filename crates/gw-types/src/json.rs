//! Section 4: validated JSON text, ordered values and edits.
//!
//! The parser here is small, safe and complete. `gw-json` may replace it with a faster
//! one, as long as both accept the same texts. See `CHANGES.md`.

use bytes::Bytes;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

/// The deepest nesting of arrays and objects a parser accepts.
pub const MAX_JSON_DEPTH: usize = 512;

/// The longest integer Python reads.
const MAX_INTEGER_DIGITS: usize = 4300;

/// Why a text was refused. It never contains the text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JsonError {
    /// Byte offset.
    pub at: usize,
    /// Reason.
    pub what: &'static str,
}

impl fmt::Display for JsonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} at byte {}", self.what, self.at)
    }
}
impl std::error::Error for JsonError {}

type Members = Vec<(Box<str>, Range<usize>)>;

/// Text that passed a parser. The only way to get one is [`client`](Self::client) or
/// [`provider`](Self::provider).
#[derive(Clone)]
pub struct JsonText {
    text: Bytes,
    ambiguous: bool,
    /// Top-level members, found while parsing. Empty unless the text is an object.
    members: Arc<Members>,
}

impl JsonText {
    /// Strict: UTF-8, no duplicate key at any depth, no trailing data, no NaN, no number
    /// beyond the range of a double, no integer above 4,300 digits, no unpaired surrogate
    /// escape, at most [`MAX_JSON_DEPTH`] levels.
    pub fn client(text: Bytes) -> Result<Self, JsonError> {
        Self::parse(text, true)
    }

    /// Like `client`, except that floats may overflow, and that the last duplicate wins and
    /// marks the text as ambiguous.
    pub fn provider(text: Bytes) -> Result<Self, JsonError> {
        Self::parse(text, false)
    }

    fn parse(text: Bytes, unique: bool) -> Result<Self, JsonError> {
        let mut parser = Parser::new(&text, unique)?;
        let mut members = Members::new();
        parser.space();
        if parser.peek() == Some(b'{') {
            parser.object(1, &mut |p, key, repeated| {
                let start = p.at;
                p.skip(2)?;
                let span = start..p.at;
                match members.iter_mut().find(|(k, _)| repeated && **k == *key) {
                    Some(old) => old.1 = span,
                    None => members.push((key.into(), span)),
                }
                Ok(())
            })?;
        } else {
            parser.skip(1)?;
        }
        parser.end()?;
        let ambiguous = parser.ambiguous;
        Ok(Self { text, ambiguous, members: Arc::new(members) })
    }

    /// The exact text.
    pub fn bytes(&self) -> &Bytes {
        &self.text
    }

    /// A provider reply that repeated a key. It can be forwarded but never priced in a header.
    pub fn ambiguous(&self) -> bool {
        self.ambiguous
    }

    /// Span of one top-level member's value, without the space around it.
    /// `name` is the decoded key.
    pub fn member(&self, name: &str) -> Option<Range<usize>> {
        self.members.iter().find(|(key, _)| **key == *name).map(|(_, span)| span.clone())
    }

    /// Decoded names and value spans of the top-level members, in order.
    pub fn members(&self) -> impl ExactSizeIterator<Item = (&str, Range<usize>)> {
        self.members.iter().map(|(key, span)| (&**key, span.clone()))
    }

    /// The whole text as a tree. A repeated key keeps its first place and its last value,
    /// like a Python dict.
    pub fn value(&self) -> Value {
        self.value_at(0..self.text.len()).unwrap_or(Value::Null)
    }

    /// The tree of one top-level member.
    pub fn member_value(&self, name: &str) -> Option<Value> {
        self.member(name).and_then(|span| self.value_at(span))
    }

    /// The value at a span that this text returned. `None` if the span isn't one value.
    pub fn value_at(&self, span: Range<usize>) -> Option<Value> {
        let mut parser = Parser::new(self.text.get(span)?, false).ok()?;
        parser.space();
        let value = parser.tree(1).ok()?;
        parser.end().ok()?;
        Some(value)
    }
}

impl fmt::Debug for JsonText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the text: it can be a prompt.
        f.debug_struct("JsonText")
            .field("len", &self.text.len())
            .field("ambiguous", &self.ambiguous)
            .finish_non_exhaustive()
    }
}

/// A JSON tree. It keeps member order and the source text of numbers.
///
/// Equality compares numbers by their text: `1.0` and `1.00` differ.
#[derive(Clone, PartialEq, Debug)]
#[allow(missing_docs)]
pub enum Value {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    /// One member of an object.
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.as_object()?.iter().find(|(key, _)| key == name).map(|(_, value)| value)
    }

    /// Set one member. An existing one keeps its place. False if this isn't an object.
    pub fn set(&mut self, name: &str, value: Value) -> bool {
        let Self::Object(members) = self else { return false };
        match members.iter_mut().find(|(key, _)| key == name) {
            Some(member) => member.1 = value,
            None => members.push((name.to_owned(), value)),
        }
        true
    }

    /// Remove one member.
    pub fn remove(&mut self, name: &str) -> Option<Value> {
        let Self::Object(members) = self else { return None };
        let at = members.iter().position(|(key, _)| key == name)?;
        Some(members.remove(at).1)
    }

    /// True for `null`.
    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    /// The boolean, if it is one.
    pub fn as_bool(&self) -> Option<bool> {
        if let Self::Bool(value) = self { Some(*value) } else { None }
    }

    /// The number, if it is one.
    pub fn as_number(&self) -> Option<&Number> {
        if let Self::Number(value) = self { Some(value) } else { None }
    }

    /// An integer from 0 to `u64::MAX`. `1.0` is not one.
    pub fn as_u64(&self) -> Option<u64> {
        self.as_number()?.as_u64()
    }

    /// The text, if it is a string.
    pub fn as_str(&self) -> Option<&str> {
        if let Self::String(value) = self { Some(value) } else { None }
    }

    /// The elements, if it is an array.
    pub fn as_array(&self) -> Option<&[Value]> {
        if let Self::Array(value) = self { Some(value) } else { None }
    }

    /// The members in order, if it is an object.
    pub fn as_object(&self) -> Option<&[(String, Value)]> {
        if let Self::Object(value) = self { Some(value) } else { None }
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}
impl From<&str> for Value {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}
impl From<String> for Value {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}
impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Self::Number(value.into())
    }
}
impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::Number(value.into())
    }
}
impl From<Number> for Value {
    fn from(value: Number) -> Self {
        Self::Number(value)
    }
}
impl From<Vec<Value>> for Value {
    fn from(value: Vec<Value>) -> Self {
        Self::Array(value)
    }
}

/// A number as it was written.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Number(Box<str>);

impl Number {
    /// `None` unless the text is exactly one JSON number.
    pub fn new(text: &str) -> Option<Self> {
        let mut parser = Parser::new(text.as_bytes(), true).ok()?;
        parser.number().ok()?;
        (parser.at == text.len()).then(|| Self(text.into()))
    }

    /// `None` for NaN and infinities. The text is what Python's `repr` gives.
    pub fn from_f64(value: f64) -> Option<Self> {
        value.is_finite().then(|| Self(crate::pydumps::float_repr(value).into()))
    }

    /// The same as [`new`](Self::new). `gw-json` calls it this.
    pub fn parse(text: &str) -> Option<Self> {
        Self::new(text)
    }

    /// The source text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True only for Python's `type(x) is int`: no dot, no exponent.
    pub fn is_int(&self) -> bool {
        !self.0.contains(['.', 'e', 'E'])
    }

    /// The value, if it is an integer from 0 to `u64::MAX`. `-0` is 0.
    pub fn as_u64(&self) -> Option<u64> {
        if &*self.0 == "-0" { Some(0) } else { self.0.parse().ok() }
    }

    /// The value, if it is an integer in range.
    pub fn as_i64(&self) -> Option<i64> {
        self.0.parse().ok()
    }

    /// The nearest double. A huge integer gives an infinity.
    pub fn as_f64(&self) -> f64 {
        self.0.parse().unwrap_or(f64::NAN)
    }
}

impl From<u64> for Number {
    fn from(value: u64) -> Self {
        Self(value.to_string().into())
    }
}
impl From<i64> for Number {
    fn from(value: i64) -> Self {
        Self(value.to_string().into())
    }
}
impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Edits to one body. Spans must not overlap.
///
/// An empty span inserts; several inserts at one place keep the order of the calls. After a
/// span that is reversed, outside the body or overlaps another, the whole splice is empty: a
/// half-edited body must never be sent. Check [`is_valid`](Self::is_valid) before sending.
#[derive(Clone)]
pub struct Splice {
    body: Bytes,
    /// Sorted by start, then end.
    edits: Vec<(Range<usize>, Bytes)>,
    valid: bool,
}

impl Splice {
    /// A body without edits.
    pub fn new(body: Bytes) -> Self {
        Self { body, edits: Vec::new(), valid: true }
    }

    /// Replace one span.
    pub fn replace(&mut self, span: Range<usize>, with: Bytes) {
        let at = self.edits.partition_point(|(s, _)| (s.start, s.end) <= (span.start, span.end));
        let before = at.checked_sub(1).and_then(|i| self.edits.get(i));
        self.valid &= span.start <= span.end
            && span.end <= self.body.len()
            && before.is_none_or(|(s, _)| s.end <= span.start)
            && self.edits.get(at).is_none_or(|(s, _)| span.end <= s.start);
        self.edits.insert(at, (span, with));
    }

    /// False if a span was out of range or overlapped another.
    pub fn is_valid(&self) -> bool {
        self.valid
    }

    /// Slices in order, for a vectored write. No copy of the prompt. None of them is empty.
    pub fn parts(&self) -> Vec<&[u8]> {
        if !self.valid {
            return Vec::new();
        }
        let mut parts = Vec::with_capacity(self.edits.len() * 2 + 1);
        let mut from = 0;
        for (span, with) in &self.edits {
            parts.push(&self.body[from..span.start]);
            parts.push(with);
            from = span.end;
        }
        parts.push(&self.body[from..]);
        parts.retain(|part| !part.is_empty());
        parts
    }

    /// Length after the edits.
    pub fn len(&self) -> usize {
        self.parts().iter().map(|part| part.len()).sum()
    }

    /// True if nothing is left to send.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One copy of the edited body.
    pub fn to_bytes(&self) -> Bytes {
        self.parts().concat().into()
    }
}

impl fmt::Debug for Splice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Splice")
            .field("body_len", &self.body.len())
            .field("edits", &self.edits.len())
            .field("valid", &self.valid)
            .finish()
    }
}

/// What goes to the provider.
#[derive(Clone)]
pub enum Body {
    /// The client's text with small edits.
    Spliced(Splice),
    /// Built from scratch.
    Owned(Bytes),
}

impl Body {
    /// Slices in order.
    pub fn parts(&self) -> Vec<&[u8]> {
        match self {
            Self::Spliced(splice) => splice.parts(),
            Self::Owned(bytes) if bytes.is_empty() => Vec::new(),
            Self::Owned(bytes) => vec![bytes],
        }
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        match self {
            Self::Spliced(splice) => splice.len(),
            Self::Owned(bytes) => bytes.len(),
        }
    }

    /// True for an empty body.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// One contiguous copy. For tests, signatures and retries, not for the fast path.
    pub fn to_bytes(&self) -> Bytes {
        match self {
            Self::Spliced(splice) => splice.to_bytes(),
            Self::Owned(bytes) => bytes.clone(),
        }
    }
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spliced(splice) => splice.fmt(f),
            Self::Owned(bytes) => write!(f, "Owned({} bytes)", bytes.len()),
        }
    }
}

/// One pass over a text that is known to be UTF-8.
struct Parser<'a> {
    text: &'a str,
    b: &'a [u8],
    at: usize,
    unique: bool,
    ambiguous: bool,
}

type Step<T> = Result<T, JsonError>;

impl<'a> Parser<'a> {
    fn new(b: &'a [u8], unique: bool) -> Step<Self> {
        let text = match simdutf8::basic::from_utf8(b) {
            Ok(text) => text,
            Err(_) => {
                let at = std::str::from_utf8(b).err().map_or(0, |e| e.valid_up_to());
                return Err(JsonError { at, what: "invalid UTF-8" });
            }
        };
        Ok(Self { text, b, at: 0, unique, ambiguous: false })
    }

    fn fail<T>(&self, what: &'static str) -> Step<T> {
        Err(JsonError { at: self.at, what })
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.at += 1;
        }
    }

    fn end(&mut self) -> Step<()> {
        self.space();
        if self.at == self.b.len() { Ok(()) } else { self.fail("trailing data") }
    }

    fn word(&mut self, word: &str) -> Step<()> {
        if !self.b[self.at..].starts_with(word.as_bytes()) {
            return self.fail("expected a value");
        }
        self.at += word.len();
        Ok(())
    }

    fn digits(&mut self) -> Step<()> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        if self.at > start { Ok(()) } else { self.fail("invalid number") }
    }

    fn number(&mut self) -> Step<&'a str> {
        let start = self.at;
        let mut float = false;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        if self.peek() == Some(b'0') {
            self.at += 1;
        } else {
            self.digits()?;
        }
        if self.peek() == Some(b'.') {
            float = true;
            self.at += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            float = true;
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.digits()?;
        }
        let text = &self.text[start..self.at];
        if float && self.unique && text.parse::<f64>().is_ok_and(f64::is_infinite) {
            return Err(JsonError { at: start, what: "number out of range" });
        }
        // Python's own limit against quadratic conversion. The sign doesn't count.
        if !float && text.trim_start_matches('-').len() > MAX_INTEGER_DIGITS {
            return Err(JsonError { at: start, what: "integer has too many digits" });
        }
        Ok(text)
    }

    fn hex4(&mut self) -> Step<u32> {
        let mut value = 0;
        for _ in 0..4 {
            let Some(digit) = self.peek().and_then(|c| char::from(c).to_digit(16)) else {
                return self.fail("invalid escape");
            };
            value = value << 4 | digit;
            self.at += 1;
        }
        Ok(value)
    }

    /// `out` is None when only validity matters.
    fn escape(&mut self, out: Option<&mut String>) -> Step<()> {
        let start = self.at;
        self.at += 1;
        let Some(kind) = self.peek() else { return self.fail("unterminated string") };
        self.at += 1;
        let c = match kind {
            b'"' | b'\\' | b'/' => char::from(kind),
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let mut code = self.hex4()?;
                if (0xd800..0xdc00).contains(&code) && self.b[self.at..].starts_with(b"\\u") {
                    self.at += 2;
                    let low = self.hex4()?;
                    if (0xdc00..0xe000).contains(&low) {
                        code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    }
                }
                // Only an unpaired surrogate is not a character here.
                let Some(c) = char::from_u32(code) else {
                    return Err(JsonError { at: start, what: "unpaired surrogate" });
                };
                c
            }
            _ => return Err(JsonError { at: start, what: "invalid escape" }),
        };
        if let Some(out) = out {
            out.push(c);
        }
        Ok(())
    }

    /// Stop at a quote, a backslash or a control byte.
    fn plain(&mut self) {
        while self.peek().is_some_and(|c| c != b'"' && c != b'\\' && c >= 0x20) {
            self.at += 1;
        }
    }

    fn string(&mut self, mut out: Option<&mut String>) -> Step<()> {
        if self.peek() != Some(b'"') {
            return self.fail("expected a string");
        }
        self.at += 1;
        loop {
            let start = self.at;
            self.plain();
            if let Some(out) = out.as_deref_mut() {
                out.push_str(&self.text[start..self.at]);
            }
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(());
                }
                Some(b'\\') => self.escape(out.as_deref_mut())?,
                Some(_) => return self.fail("control character in a string"),
                None => return self.fail("unterminated string"),
            }
        }
    }

    /// Calls `member` with the parser at each value, the decoded key, and whether that key
    /// was there before. It must consume the value.
    fn object(
        &mut self,
        depth: usize,
        member: &mut dyn FnMut(&mut Self, &str, bool) -> Step<()>,
    ) -> Step<()> {
        if depth > MAX_JSON_DEPTH {
            return self.fail("nested too deeply");
        }
        self.at += 1;
        self.space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(());
        }
        let mut seen = Seen::default();
        loop {
            self.space();
            let start = self.at;
            let mut key = String::new();
            self.string(Some(&mut key))?;
            self.space();
            if self.peek() != Some(b':') {
                return self.fail("expected a colon");
            }
            self.at += 1;
            self.space();
            let repeated = !seen.insert(&key);
            if repeated {
                if self.unique {
                    return Err(JsonError { at: start, what: "duplicate key" });
                }
                self.ambiguous = true;
            }
            member(self, &key, repeated)?;
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b'}') => {
                    self.at += 1;
                    return Ok(());
                }
                _ => return self.fail("expected a comma or a closing brace"),
            }
        }
    }

    fn array(&mut self, depth: usize, item: &mut dyn FnMut(&mut Self) -> Step<()>) -> Step<()> {
        if depth > MAX_JSON_DEPTH {
            return self.fail("nested too deeply");
        }
        self.at += 1;
        self.space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(());
        }
        loop {
            self.space();
            item(self)?;
            self.space();
            match self.peek() {
                Some(b',') => self.at += 1,
                Some(b']') => {
                    self.at += 1;
                    return Ok(());
                }
                _ => return self.fail("expected a comma or a closing bracket"),
            }
        }
    }

    fn skip(&mut self, depth: usize) -> Step<()> {
        match self.peek() {
            Some(b'"') => self.string(None),
            Some(b'{') => self.object(depth, &mut |p, _, _| p.skip(depth + 1)),
            Some(b'[') => self.array(depth, &mut |p| p.skip(depth + 1)),
            Some(b't') => self.word("true"),
            Some(b'f') => self.word("false"),
            Some(b'n') => self.word("null"),
            Some(b'-' | b'0'..=b'9') => self.number().map(drop),
            _ => self.fail("expected a value"),
        }
    }

    fn tree(&mut self, depth: usize) -> Step<Value> {
        Ok(match self.peek() {
            Some(b'"') => {
                let mut text = String::new();
                self.string(Some(&mut text))?;
                Value::String(text)
            }
            Some(b'{') => {
                let mut members: Vec<(String, Value)> = Vec::new();
                let mut places: HashMap<String, usize> = HashMap::new();
                self.object(depth, &mut |p, key, _| {
                    let value = p.tree(depth + 1)?;
                    match places.entry(key.to_owned()) {
                        Entry::Occupied(old) => members[*old.get()].1 = value,
                        Entry::Vacant(new) => {
                            new.insert(members.len());
                            members.push((key.to_owned(), value));
                        }
                    }
                    Ok(())
                })?;
                Value::Object(members)
            }
            Some(b'[') => {
                let mut items = Vec::new();
                self.array(depth, &mut |p| {
                    items.push(p.tree(depth + 1)?);
                    Ok(())
                })?;
                Value::Array(items)
            }
            Some(b't') => self.word("true").map(|()| Value::Bool(true))?,
            Some(b'f') => self.word("false").map(|()| Value::Bool(false))?,
            Some(b'n') => self.word("null").map(|()| Value::Null)?,
            Some(b'-' | b'0'..=b'9') => Value::Number(Number(self.number()?.into())),
            _ => return self.fail("expected a value"),
        })
    }
}

/// The keys of one object. Most objects are small, so hash only the large ones.
#[derive(Default)]
struct Seen {
    few: Vec<Box<str>>,
    many: std::collections::HashSet<Box<str>>,
}

impl Seen {
    /// False if the key was there already.
    fn insert(&mut self, key: &str) -> bool {
        if self.many.is_empty() {
            if self.few.iter().any(|k| **k == *key) {
                return false;
            }
            if self.few.len() < 16 {
                self.few.push(key.into());
                return true;
            }
            self.many = self.few.drain(..).collect();
        }
        self.many.insert(key.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client(text: &str) -> Result<JsonText, JsonError> {
        JsonText::client(Bytes::copy_from_slice(text.as_bytes()))
    }
    fn provider(text: &str) -> JsonText {
        JsonText::provider(Bytes::copy_from_slice(text.as_bytes())).unwrap()
    }

    #[test]
    fn refuses() {
        for bad in [
            "",
            " ",
            "{",
            "{}x",
            "NaN",
            "Infinity",
            "-",
            "01",
            "1.",
            ".5",
            "+1",
            "1e",
            "1e999",
            "-1e999",
            "tru",
            "[1,]",
            "[1 2]",
            "{\"a\":1,}",
            "{\"a\" 1}",
            "{'a':1}",
            "{a:1}",
            "\"\\x\"",
            "\"\n\"",
            "\"\\ud800\"",
            "\"\\udc00\"",
            "\"\\ud800\\u0041\"",
            "\"\\ud800\\ud800\"",
            "\"\\u12\"",
            "\"\\u+123\"",
            "\"\\",
            "\"x",
            "\u{feff}{}",
            "{\"a\":1,\"\\u0061\":2}",
            "[{\"b\":[{\"c\":1,\"c\":1}]}]",
        ] {
            assert!(client(bad).is_err(), "{bad}");
        }
        for bad in [&b"\"\xff\""[..], b"\"\xed\xa0\x80\"", b"\xef\xbb\xbf{}"] {
            assert!(JsonText::client(Bytes::copy_from_slice(bad)).is_err());
        }
        assert_eq!(client("[1, x]").unwrap_err(), JsonError { at: 4, what: "expected a value" });
    }

    #[test]
    fn finds_duplicates_in_small_and_large_objects() {
        let many: String = (0..40).map(|i| format!("\"k{i}\":0,")).collect();
        assert!(client(&format!("{{{many}\"z\":0}}")).is_ok());
        for key in ["k0", "k15", "k16", "k39"] {
            assert!(client(&format!("{{{many}\"{key}\":0}}")).is_err(), "{key}");
        }
    }

    #[test]
    fn depth_is_limited_on_every_path() {
        let nest = |n| "[".repeat(n) + &"]".repeat(n);
        let deepest = client(&nest(512)).unwrap();
        assert!(crate::py_dumps(&deepest.value(), crate::PyStyle::Compact).is_ok());
        assert!(client(&nest(513)).is_err());
        assert!(client(&format!("{{\"a\":{}}}", nest(511))).is_ok());
        assert!(client(&format!("{{\"a\":{}}}", nest(512))).is_err());
        assert!(client(&"[".repeat(1_000_000)).is_err());
    }

    #[test]
    fn members_and_values() {
        let text = client(" {\"\\u0061\" : [1, 2] ,\"b\":\"\\ud83d\\ude00\\n\"} ").unwrap();
        assert_eq!(&text.bytes()[text.member("a").unwrap()], b"[1, 2]");
        assert_eq!(text.member("c"), None);
        assert_eq!(text.member_value("b"), Some("\u{1f600}\n".into()));
        assert_eq!(text.members().map(|(name, _)| name).collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(client("[1]").unwrap().members().len(), 0);
        assert!(!text.ambiguous());
        assert!(!format!("{text:?}").contains("1, 2"));
    }

    #[test]
    fn the_last_duplicate_wins_for_providers() {
        let text = provider("{\"a\":1,\"b\":2,\"a\":3}");
        assert!(text.ambiguous());
        assert_eq!(&text.bytes()[text.member("a").unwrap()], b"3");
        assert_eq!(
            text.value(),
            Value::Object(vec![("a".into(), 3u64.into()), ("b".into(), 2u64.into())])
        );
        assert!(provider("[{\"a\":1,\"a\":1}]").ambiguous());
        assert!(!provider("[{\"a\":1},{\"a\":1}]").ambiguous());
    }

    #[test]
    fn numbers() {
        let n = |text| Number::new(text).unwrap();
        assert!(n("12").is_int() && !n("1.0").is_int() && !n("1e2").is_int());
        assert_eq!((n("-0").as_u64(), n("-1").as_u64(), n("1.0").as_u64()), (Some(0), None, None));
        assert_eq!(n("18446744073709551615").as_u64(), Some(u64::MAX));
        assert_eq!(n("18446744073709551616").as_u64(), None);
        assert_eq!(n("-5").as_i64(), Some(-5));
        for bad in ["", "1 ", " 1", "1,", "NaN", "0x1", "1e999", "é"] {
            assert_eq!(Number::new(bad), None, "{bad}");
        }
        assert_eq!(Number::from_f64(f64::NAN), None);
        assert_eq!(Number::from_f64(1.0).unwrap().as_str(), "1.0");
    }

    #[test]
    fn value_edits() {
        let mut value = client("{\"a\":1,\"b\":2}").unwrap().value();
        assert!(value.set("a", Value::Null) && value.set("c", true.into()));
        assert_eq!(value.remove("b").and_then(|v| v.as_u64()), Some(2));
        assert_eq!(value.get("c").and_then(Value::as_bool), Some(true));
        assert!(value.get("a").is_some_and(Value::is_null));
        assert!(!Value::Null.set("a", Value::Null));
    }

    fn text(splice: &Splice) -> String {
        let all = splice.parts().concat();
        assert_eq!(all.len(), splice.len());
        String::from_utf8(all).unwrap()
    }

    #[test]
    fn splices_in_any_order() {
        let mut splice = Splice::new(Bytes::from_static(b"0123456789"));
        for (span, with) in
            [(8..10, "END"), (2..4, "_"), (4..4, "a"), (4..4, "b"), (4..5, ""), (2..2, "<")]
        {
            splice.replace(span, Bytes::from_static(with.as_bytes()));
        }
        assert!(splice.is_valid());
        assert_eq!(text(&splice), "01<_ab567END");
        let (start, end) = (6, 5);
        for bad in [3..3, 3..5, 0..10, 9..9, 1..3, 10..11, start..end, usize::MAX..usize::MAX] {
            let mut splice = splice.clone();
            splice.replace(bad.clone(), Bytes::from_static(b"!"));
            assert!(!splice.is_valid() && splice.is_empty(), "{bad:?}");
        }
        assert_eq!(Body::Spliced(splice).to_bytes(), "01<_ab567END");
    }

    #[test]
    fn an_empty_body_has_no_parts() {
        let mut splice = Splice::new(Bytes::from_static(b"ab"));
        splice.replace(0..2, Bytes::new());
        assert!(splice.is_valid() && splice.is_empty() && splice.parts().is_empty());
        assert!(Body::Owned(Bytes::new()).parts().is_empty());
    }

    #[test]
    fn number_limits_match_python() {
        assert!(client(&format!("-{}", "9".repeat(4300))).is_ok());
        assert!(client(&"9".repeat(4301)).is_err());
        assert_eq!(provider("1e999").value().as_number().map(Number::as_f64), Some(f64::INFINITY));
    }
}
