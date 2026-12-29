use crate::JsonError;
use crate::scan::{self, Member, Scanner, unescape};
use crate::value::{self, Value, build};
use bytes::Bytes;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

/// Text that passed a parser. The only way to get one is `client` or `provider`.
///
/// Spans are byte ranges of [`bytes`](Self::bytes). The `*_at` methods take a span that this same
/// text returned. Any other span gives None or a meaningless answer, but never a panic.
#[derive(Clone)]
pub struct JsonText {
    text: Bytes,
    ambiguous: bool,
    values: usize,
    /// Without repeats: the first place with the last value.
    members: Arc<[Member]>,
}

impl JsonText {
    /// Strict: UTF-8, no repeated key at any depth, no unpaired surrogate escape, no number that
    /// overflows a double, no integer above 4,300 digits, at most 512 levels.
    pub fn client(text: Bytes) -> Result<Self, JsonError> {
        Self::check(text, true, usize::MAX)
    }

    /// Like `client`, but text with more than `most` values is refused. See
    /// [`JsonError::too_many`].
    pub fn client_within(text: Bytes, most: usize) -> Result<Self, JsonError> {
        Self::check(text, true, most)
    }

    /// Like `client`, but the last of repeated keys wins and floats may overflow.
    pub fn provider(text: Bytes) -> Result<Self, JsonError> {
        Self::check(text, false, usize::MAX)
    }

    fn check(text: Bytes, strict: bool, most: usize) -> Result<Self, JsonError> {
        let mut report = scan::check(&text, strict, most)?;
        if report.repeated {
            report.members = last_wins(&text, report.members);
        }
        Ok(Self {
            text,
            ambiguous: report.repeated,
            values: report.values,
            members: report.members.into(),
        })
    }

    /// How many values the text has, containers included. A tree of it takes memory for each.
    pub fn values(&self) -> usize {
        self.values
    }

    pub fn bytes(&self) -> &Bytes {
        &self.text
    }

    /// A provider reply that repeated a key. It can be forwarded but never priced in a header.
    pub fn ambiguous(&self) -> bool {
        self.ambiguous
    }

    /// Span of one top-level member's value.
    pub fn member(&self, name: &str) -> Option<Range<usize>> {
        self.members().find(|(key, _)| *key == name).map(|(_, span)| span)
    }

    /// Decoded names and value spans of the top-level members, in order. A repeated name keeps
    /// its first place and its last value. Empty unless the text is an object.
    pub fn members(&self) -> impl ExactSizeIterator<Item = (&str, Range<usize>)> {
        self.members.iter().map(|m| (name(&self.text, m), m.from as usize..m.to as usize))
    }

    /// The tree of one top-level member.
    pub fn member_value(&self, name: &str) -> Option<Value> {
        self.member(name).and_then(|span| self.value_at(span))
    }

    /// The whole text as a tree. A repeated key keeps its first place and its last value, like a
    /// Python dict.
    pub fn value(&self) -> Value {
        // The text was checked, so the fallback is unreachable.
        self.value_at(0..self.text.len()).unwrap_or(Value::Null)
    }

    /// Span of the whole value, without the space around it.
    pub fn root(&self) -> Range<usize> {
        let space = |c: &u8| matches!(c, b' ' | b'\n' | b'\r' | b'\t');
        let from = self.text.iter().position(|c| !space(c)).unwrap_or(0);
        let to = self.text.iter().rposition(|c| !space(c)).map_or(0, |i| i + 1);
        from..to
    }

    /// Names and value spans of the object at `span`, in order and with any repeats.
    pub fn members_at(&self, span: Range<usize>) -> Option<Vec<(Cow<'_, str>, Range<usize>)>> {
        let b = self.text.get(..span.end)?;
        let mut s = Scanner::new(b);
        let mut out = Vec::new();
        if s.at(span.start) != b'{' {
            return None;
        }
        let mut i = s.space(span.start + 1);
        while s.at(i) != b'}' {
            let (from, key, at) = value::member(&mut s, i).ok()?;
            let name = std::str::from_utf8(b.get(from..key.end)?).ok()?;
            let end = skip(&mut s, at)?;
            out.push((unescape(name, key.escaped), at..end));
            i = value::next(&s, end, b'}').ok()?;
        }
        Some(out)
    }

    /// Spans of the elements of the array at `span`.
    pub fn elements_at(&self, span: Range<usize>) -> Option<Vec<Range<usize>>> {
        let mut s = Scanner::new(self.text.get(..span.end)?);
        let mut out = Vec::new();
        if s.at(span.start) != b'[' {
            return None;
        }
        let mut i = s.space(span.start + 1);
        while s.at(i) != b']' {
            let end = skip(&mut s, i)?;
            out.push(i..end);
            i = value::next(&s, end, b']').ok()?;
        }
        Some(out)
    }

    /// The decoded string at `span`. None for any other kind of value.
    pub fn string_at(&self, span: Range<usize>) -> Option<Cow<'_, str>> {
        let quoted = self.text.get(span)?;
        let inside = quoted.strip_prefix(b"\"")?.strip_suffix(b"\"")?;
        let escaped = memchr::memchr(b'\\', inside).is_some();
        Some(unescape(simdutf8::basic::from_utf8(inside).ok()?, escaped))
    }

    /// The value at `span`. None if the span isn't one value.
    pub fn value_at(&self, span: Range<usize>) -> Option<Value> {
        let text = simdutf8::basic::from_utf8(self.text.get(span)?).ok()?;
        let mut s = Scanner::new(text.as_bytes());
        let start = s.space(0);
        let (value, end) = build(&mut s, text, start, 0, self.ambiguous).ok()?;
        (s.space(end) == text.len()).then_some(value)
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

fn name<'a>(text: &'a [u8], m: &'a Member) -> &'a str {
    let raw = || std::str::from_utf8(text.get(m.key as usize..m.key_end as usize)?).ok();
    m.decoded.as_deref().or_else(raw).unwrap_or_default()
}

fn last_wins(text: &[u8], members: Vec<Member>) -> Vec<Member> {
    let mut places: HashMap<&str, usize> = HashMap::with_capacity(members.len());
    let mut out: Vec<Member> = Vec::with_capacity(members.len());
    for m in &members {
        let at = *places.entry(name(text, m)).or_insert(out.len());
        match out.get_mut(at) {
            Some(first) => (first.from, first.to) = (m.from, m.to),
            None => out.push(m.clone()),
        }
    }
    out
}

/// End of the checked value at `i`. Only counts brackets and steps over strings.
fn skip(s: &mut Scanner, mut i: usize) -> Option<usize> {
    let mut depth = 0usize;
    loop {
        match s.b.get(i)? {
            b'"' => i = s.string(i + 1).ok()?.end + 1,
            b'{' | b'[' => {
                depth += 1;
                i += 1;
                continue;
            }
            b'}' | b']' => {
                depth = depth.checked_sub(1)?;
                i += 1;
            }
            b'-' | b'0'..=b'9' | b't' | b'f' | b'n' => i = s.scalar(i, false).ok()?,
            _ => {
                i += 1;
                continue;
            }
        }
        if depth == 0 {
            return Some(i);
        }
    }
}
