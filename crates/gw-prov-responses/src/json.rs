//! Provider JSON as Python's `json.loads` reads it.
//!
//! The parser in `gw-types` refuses unpaired surrogate escapes and `NaN`. Python doesn't, and a
//! provider that splits an emoji over two text deltas really sends such escapes. This reader
//! accepts them and remembers that the value can't be written again.

use bytes::Bytes;
use gw_types::{GatewayError, Number, PyStyle, Value, py_dumps};
use memchr::memchr2;
use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

/// The same limit as every parser of the gateway.
const MAX_DEPTH: usize = gw_types::MAX_JSON_DEPTH;
/// Python refuses to convert longer integers.
const MAX_DIGITS: usize = 4300;
/// Members compared one by one before a hash set takes over.
const FEW_KEYS: usize = 16;

/// What the reader noticed on the way.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Flags {
    /// A key was repeated, or may have been. Python keeps the last value only.
    pub repeated: bool,
    /// `NaN`, an infinity or an unpaired surrogate. Python can't encode the value.
    pub unencodable: bool,
}

/// The members of one object, as spans of the text.
#[derive(Debug, Default)]
pub(crate) struct Members<'a> {
    list: Vec<(Cow<'a, str>, Range<usize>)>,
    pub flags: Flags,
}

impl<'a> Members<'a> {
    /// Check the whole text. `None` if it isn't exactly one JSON object. `deep` also looks for
    /// repeated keys in nested objects.
    pub fn read(text: &'a str, deep: bool) -> Option<Self> {
        let mut reader = Reader::new(text, deep);
        reader.space();
        if reader.peek() != Some(b'{') {
            return None;
        }
        let mut list: Vec<(Cow<'a, str>, Range<usize>)> = Vec::with_capacity(8);
        let mut repeated = false;
        reader.object(1, |reader, key| {
            let from = reader.at;
            reader.skip(2)?;
            let span = from..reader.at;
            match list.iter_mut().find(|(k, _)| *k == key) {
                Some(old) => {
                    old.1 = span;
                    repeated = true;
                }
                None => list.push((key, span)),
            }
            Some(())
        })?;
        reader.end()?;
        reader.flags.repeated |= repeated;
        Some(Self { list, flags: reader.flags })
    }

    pub fn span(&self, name: &str) -> Option<Range<usize>> {
        self.list.iter().find(|(key, _)| key == name).map(|(_, span)| span.clone())
    }

    /// The source text of a member.
    pub fn raw<'t>(&self, text: &'t str, name: &str) -> Option<&'t str> {
        text.get(self.span(name)?)
    }
}

/// Spans of the elements of an array inside a text that was already checked.
pub(crate) fn elements(text: &str, array: Range<usize>) -> Option<Vec<Range<usize>>> {
    let mut reader = Reader::new(text, false);
    reader.at = array.start;
    let mut list = Vec::new();
    reader.array(1, |reader| {
        let from = reader.at;
        reader.skip(2)?;
        list.push(from..reader.at);
        Some(())
    })?;
    Some(list)
}

/// The whole text as a tree. Repeated keys keep their first place and last value.
pub(crate) fn tree(text: &str) -> Option<(Value, Flags)> {
    let mut reader = Reader::new(text, false);
    reader.space();
    let value = reader.tree(1)?;
    reader.end()?;
    Some((value, reader.flags))
}

/// The text of a string value, if it is one. `raw` was already checked.
pub(crate) fn string(raw: &str) -> Option<Cow<'_, str>> {
    raw.starts_with('"').then(|| Reader::new(raw, false).key())?
}

/// Compact JSON for a provider or client.
pub(crate) fn encode(value: &Value) -> Option<String> {
    py_dumps(value, PyStyle::CompactUnicode).ok()
}

/// A string as JSON. It can't fail.
pub(crate) fn quoted(text: &str) -> String {
    encode(&Value::from(text)).unwrap_or_default()
}

/// `text` with one member of `inside` replaced. `None` if the span is wrong.
pub(crate) fn replaced(text: &str, span: Range<usize>, with: &str) -> Option<Bytes> {
    let (before, after) = (text.get(..span.start)?, text.get(span.end..)?);
    Some([before, with, after].concat().into())
}

struct Reader<'a> {
    text: &'a str,
    b: &'a [u8],
    at: usize,
    deep: bool,
    flags: Flags,
}

impl<'a> Reader<'a> {
    fn new(text: &'a str, deep: bool) -> Self {
        Self { text, b: text.as_bytes(), at: 0, deep, flags: Flags::default() }
    }

    fn peek(&self) -> Option<u8> {
        self.b.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.at += 1;
        }
    }

    fn take(&mut self, byte: u8) -> Option<()> {
        (self.peek() == Some(byte)).then(|| self.at += 1)
    }

    fn end(&mut self) -> Option<()> {
        self.space();
        (self.at == self.b.len()).then_some(())
    }

    fn word(&mut self, word: &str) -> bool {
        let found = self.b.get(self.at..).is_some_and(|rest| rest.starts_with(word.as_bytes()));
        if found {
            self.at += word.len();
        }
        found
    }

    fn digits(&mut self) -> Option<usize> {
        let from = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        Some(self.at - from).filter(|n| *n > 0)
    }

    /// The source text of a number, or `None` for one of the three words that aren't JSON.
    fn number(&mut self) -> Option<Option<&'a str>> {
        if self.word("NaN") || self.word("Infinity") || self.word("-Infinity") {
            self.flags.unencodable = true;
            return Some(None);
        }
        let from = self.at;
        let _ = self.take(b'-');
        let digits = if self.take(b'0').is_some() { 1 } else { self.digits()? };
        let mut float = false;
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
        let text = self.text.get(from..self.at)?;
        if !float {
            return (digits <= MAX_DIGITS).then_some(Some(text));
        }
        if text.parse::<f64>().is_ok_and(f64::is_finite) {
            return Some(Some(text));
        }
        self.flags.unencodable = true;
        Some(None)
    }

    fn hex4(&mut self) -> Option<u32> {
        let digits = self.b.get(self.at..self.at + 4)?;
        let mut value = 0;
        for digit in digits {
            value = value << 4 | char::from(*digit).to_digit(16)?;
        }
        self.at += 4;
        Some(value)
    }

    /// After the backslash.
    fn escape(&mut self) -> Option<char> {
        let kind = self.peek()?;
        self.at += 1;
        Some(match kind {
            b'"' | b'\\' | b'/' => char::from(kind),
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let high = self.hex4()?;
                let after = self.at;
                if (0xd800..0xdc00).contains(&high) && self.word("\\u") {
                    let low = self.hex4()?;
                    if (0xdc00..0xe000).contains(&low) {
                        return char::from_u32(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00));
                    }
                    self.at = after;
                }
                char::from_u32(high).unwrap_or_else(|| {
                    self.flags.unencodable = true;
                    char::REPLACEMENT_CHARACTER
                })
            }
            _ => return None,
        })
    }

    /// Up to the next quote or backslash. No control character may be in between.
    fn plain(&mut self) -> Option<(&'a str, u8)> {
        let rest = self.b.get(self.at..)?;
        let n = memchr2(b'"', b'\\', rest)?;
        let run = self.text.get(self.at..self.at + n)?;
        // No early exit, so this compiles to vector code.
        let control = run.as_bytes().iter().fold(false, |bad, c| bad | (*c < 0x20));
        self.at += n + 1;
        (!control).then(|| (run, rest[n]))
    }

    fn key(&mut self) -> Option<Cow<'a, str>> {
        self.take(b'"')?;
        let (run, stop) = self.plain()?;
        if stop == b'"' {
            return Some(Cow::Borrowed(run));
        }
        let mut out = String::from(run);
        loop {
            out.push(self.escape()?);
            let (run, stop) = self.plain()?;
            out.push_str(run);
            if stop == b'"' {
                return Some(Cow::Owned(out));
            }
        }
    }

    fn skip_string(&mut self) -> Option<()> {
        self.take(b'"')?;
        while self.plain()?.1 != b'"' {
            self.escape()?;
        }
        Some(())
    }

    /// `member` gets each key with the reader at its value.
    fn object(
        &mut self,
        depth: usize,
        mut member: impl FnMut(&mut Self, Cow<'a, str>) -> Option<()>,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.at += 1;
        self.space();
        if self.take(b'}').is_some() {
            return Some(());
        }
        loop {
            self.space();
            let key = self.key()?;
            self.space();
            self.take(b':')?;
            self.space();
            member(self, key)?;
            self.space();
            if self.take(b',').is_none() {
                return self.take(b'}');
            }
        }
    }

    fn array(
        &mut self,
        depth: usize,
        mut element: impl FnMut(&mut Self) -> Option<()>,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        self.at += 1;
        self.space();
        if self.take(b']').is_some() {
            return Some(());
        }
        loop {
            self.space();
            element(self)?;
            self.space();
            if self.take(b',').is_none() {
                return self.take(b']');
            }
        }
    }

    fn skip(&mut self, depth: usize) -> Option<()> {
        match self.peek()? {
            b'"' => self.skip_string(),
            b'{' if self.deep => {
                let mut seen = Seen::default();
                self.object(depth, |reader, key| {
                    reader.flags.repeated |= !seen.insert(key);
                    reader.skip(depth + 1)
                })
            }
            b'{' => self.object(depth, |reader, _| reader.skip(depth + 1)),
            b'[' => self.array(depth, |reader| reader.skip(depth + 1)),
            b't' => self.word("true").then_some(()),
            b'f' => self.word("false").then_some(()),
            b'n' => self.word("null").then_some(()),
            _ => self.number().map(|_| ()),
        }
    }

    fn tree(&mut self, depth: usize) -> Option<Value> {
        Some(match self.peek()? {
            b'"' => Value::String(self.key()?.into_owned()),
            b'{' => {
                let mut members: Vec<(String, Value)> = Vec::new();
                let mut seen = Seen::default();
                self.object(depth, |reader, key| {
                    let value = reader.tree(depth + 1)?;
                    if seen.insert(key.clone()) {
                        members.push((key.into_owned(), value));
                    } else if let Some(old) = members.iter_mut().find(|(k, _)| *k == key) {
                        reader.flags.repeated = true;
                        old.1 = value;
                    }
                    Some(())
                })?;
                Value::Object(members)
            }
            b'[' => {
                let mut items = Vec::new();
                self.array(depth, |reader| {
                    items.push(reader.tree(depth + 1)?);
                    Some(())
                })?;
                Value::Array(items)
            }
            b't' => self.word("true").then_some(Value::Bool(true))?,
            b'f' => self.word("false").then_some(Value::Bool(false))?,
            b'n' => self.word("null").then_some(Value::Null)?,
            // A float stands in for a number that has no JSON form. The flag keeps it from use.
            _ => Value::Number(Number::new(self.number()?.unwrap_or("0.5"))?),
        })
    }
}

/// The keys of one object.
#[derive(Default)]
struct Seen<'a> {
    few: Vec<Cow<'a, str>>,
    many: HashSet<Cow<'a, str>>,
}

impl<'a> Seen<'a> {
    /// False if the key was there.
    fn insert(&mut self, key: Cow<'a, str>) -> bool {
        if self.many.is_empty() {
            if self.few.contains(&key) {
                return false;
            }
            if self.few.len() < FEW_KEYS {
                self.few.push(key);
                return true;
            }
            self.many.extend(self.few.drain(..));
        }
        self.many.insert(key)
    }
}

/// White space as Python's `str.strip` sees it.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// A string with something in it.
pub(crate) fn nonblank(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str).filter(|text| !strip(text).is_empty())
}

/// Python's truth of a value.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// There and not null.
pub(crate) fn some(value: Option<&Value>) -> bool {
    value.is_some_and(|value| !value.is_null())
}

pub(crate) fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}

/// The member is missing or exactly this string.
pub(crate) fn absent_or(value: &Value, name: &str, expected: &str) -> bool {
    value.get(name).is_none_or(|value| value.as_str() == Some(expected))
}

/// The member is missing or a string.
pub(crate) fn absent_or_text(value: &Value, name: &str) -> bool {
    value.get(name).is_none_or(|value| value.as_str().is_some())
}

/// The member is missing or `false`.
pub(crate) fn absent_or_false(value: &Value, name: &str) -> bool {
    value.get(name).is_none_or(|value| *value == Value::Bool(false))
}

/// The member is missing or `[]`.
pub(crate) fn absent_or_empty(value: &Value, name: &str) -> bool {
    value.get(name).is_none_or(|value| value.as_array().is_some_and(<[_]>::is_empty))
}

/// An object whose keys are all in `allowed`.
pub(crate) fn only(value: &Value, allowed: &[&str]) -> bool {
    value.as_object().is_some_and(|members| members.iter().all(|(k, _)| allowed.contains(&&**k)))
}

/// An object with exactly these keys. Keys of a tree are unique.
pub(crate) fn exactly(value: &Value, names: &[&str]) -> bool {
    only(value, names) && value.as_object().is_some_and(|members| members.len() == names.len())
}

/// Python's `type(value) is int and value >= 0`, for a value of any size.
pub(crate) fn is_count(value: &Value) -> bool {
    value
        .as_number()
        .is_some_and(|n| n.is_int() && (!n.as_str().starts_with('-') || n.as_str() == "-0"))
}

/// UTF-8 text of a provider body, or this error.
pub(crate) fn utf8(body: &[u8], error: GatewayError) -> Result<&str, GatewayError> {
    // `json.loads` skips a byte order mark at the start of bytes.
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    std::str::from_utf8(body).map_err(|_| error)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_python_reads() {
        for (text, unencodable) in [
            (r#"{"a":"\ud83d"}"#, true),
            (r#"{"a":"\ud83d\ude00\ud83dx"}"#, true),
            (r#"{"a":"\ud83d\ude00"}"#, false),
            (r#"{"a":[NaN,-Infinity,1e999]}"#, true),
            (r#" {"a" : [ 1 , -0.5e+3, true, null, {} , [ ] ] } "#, false),
        ] {
            let members = Members::read(text, true).unwrap();
            assert_eq!(members.flags, Flags { repeated: false, unencodable }, "{text}");
            assert_eq!(tree(text).unwrap().1, members.flags);
        }
        for text in [
            "",
            "{",
            "[]",
            "{}x",
            r#"{"a":01}"#,
            r#"{"a":1.}"#,
            r#"{"a":+1}"#,
            "{\"a\":\"\n\"}",
            r#"{"a":"\x"}"#,
            r#"{"a":"\ud83d\u12"}"#,
            r#"{"a":1,}"#,
            r#"{"a":[1,]}"#,
            r#"{a:1}"#,
            "\u{feff}{}",
            r#"{"a":tru}"#,
            r#"{"a":nan}"#,
        ] {
            assert!(Members::read(text, true).is_none(), "{text}");
            assert!(tree(text).is_none_or(|(v, _)| v.as_object().is_none()), "{text}");
        }
        let deep = |n: usize| format!("{{\"a\":{}{}}}", "[".repeat(n), "]".repeat(n));
        assert!(Members::read(&deep(MAX_DEPTH - 1), false).is_some());
        assert!(
            Members::read(&deep(MAX_DEPTH), false).is_none() && tree(&deep(MAX_DEPTH)).is_none()
        );
    }

    #[test]
    fn repeated_keys_keep_the_last_value() {
        let text = r#"{"a":1,"b":{"c":1,"\u0063":2},"a":3}"#;
        let (value, flags) = tree(text).unwrap();
        assert_eq!(encode(&value).unwrap(), r#"{"a":3,"b":{"c":2}}"#);
        assert!(flags.repeated);
        let members = Members::read(r#"{"b":{"c":1,"\u0063":2}}"#, true).unwrap();
        assert!(members.flags.repeated);
        let many: Vec<_> = (0..40).map(|i| format!("\"k{i}\":{i}")).collect();
        let text = |last: &str| format!("{{\"o\":{{{},{last}}}}}", many.join(","));
        assert!(!Members::read(&text("\"z\":0"), true).unwrap().flags.repeated);
        assert!(Members::read(&text("\"k3\":0"), true).unwrap().flags.repeated);
    }
}
