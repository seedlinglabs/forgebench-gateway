//! A JSON tree that borrows its text.
//!
//! Strings stay in their escaped form, so a prompt goes from the client's body to the
//! provider's in one copy and an escape is only decoded where its meaning matters. Everything
//! else follows Python: member access, truth, equality and `json.dumps`.

use gw_types::{MAX_JSON_DEPTH, Number, Value};
use gw_wire::text::string_end;
use memchr::{memchr, memchr2};
use std::borrow::Cow;
use std::collections::HashSet;

/// Python would raise here. Every caller turns it into one fixed message.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Bad;

pub(crate) type R<T> = Result<T, Bad>;

/// The inside of a JSON string, still escaped.
#[derive(Clone, Debug)]
pub(crate) struct Str<'a> {
    raw: Cow<'a, str>,
    /// Holds a backslash.
    esc: bool,
}

/// Decodes one string. Unpaired surrogates come out as they are, like in Python.
struct Chars<'s> {
    rest: &'s str,
}

fn hex4(text: &str) -> Option<u32> {
    let digits = text.get(..4)?;
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(digits, 16).ok()
}

impl Iterator for Chars<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let c = self.rest.chars().next()?;
        if c != '\\' {
            self.rest = &self.rest[c.len_utf8()..];
            return Some(c.into());
        }
        let kind = self.rest.as_bytes().get(1).copied().unwrap_or(b'\\');
        self.rest = self.rest.get(2..).unwrap_or_default();
        Some(match kind {
            b'b' => 8,
            b'f' => 12,
            b'n' => 10,
            b'r' => 13,
            b't' => 9,
            b'u' => {
                let high = hex4(self.rest).unwrap_or(0xfffd);
                self.rest = self.rest.get(4..).unwrap_or_default();
                let low = (0xd800..0xdc00)
                    .contains(&high)
                    .then(|| self.rest.strip_prefix("\\u").and_then(hex4))
                    .flatten()
                    .filter(|low| (0xdc00..0xe000).contains(low));
                match low {
                    Some(low) => {
                        self.rest = self.rest.get(6..).unwrap_or_default();
                        0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00)
                    }
                    None => high,
                }
            }
            other => other.into(),
        })
    }
}

/// Append one character as `json.dumps(ensure_ascii=False)` writes it inside a string.
fn escape(code: u32, out: &mut String) {
    match code {
        0x22 => out.push_str("\\\""),
        0x5c => out.push_str("\\\\"),
        8 => out.push_str("\\b"),
        9 => out.push_str("\\t"),
        10 => out.push_str("\\n"),
        12 => out.push_str("\\f"),
        13 => out.push_str("\\r"),
        _ => match char::from_u32(code) {
            Some(c) if code >= 0x20 => out.push(c),
            // A control character, or a surrogate that UTF-8 can't hold.
            _ => {
                out.push_str("\\u");
                for shift in [12, 8, 4, 0] {
                    out.extend(char::from_digit(code >> shift & 15, 16));
                }
            }
        },
    }
}

impl<'a> Str<'a> {
    /// Text without quotes, backslashes and control characters.
    pub(crate) const fn lit(text: &'static str) -> Self {
        Self { raw: Cow::Borrowed(text), esc: false }
    }

    /// Any text.
    pub(crate) fn text(text: &str) -> Self {
        let mut raw = String::with_capacity(text.len());
        text.chars().for_each(|c| escape(c.into(), &mut raw));
        Self::escaped(raw)
    }

    /// Text that is already escaped.
    pub(crate) fn escaped(raw: String) -> Self {
        let esc = memchr(b'\\', raw.as_bytes()).is_some();
        Self { raw: raw.into(), esc }
    }

    pub(crate) fn raw(&self) -> &str {
        &self.raw
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.raw.is_empty()
    }

    fn chars(&self) -> Chars<'_> {
        Chars { rest: &self.raw }
    }

    /// Python's `len`.
    pub(crate) fn len(&self) -> usize {
        if self.esc { self.chars().count() } else { self.raw.chars().count() }
    }

    pub(crate) fn is(&self, text: &str) -> bool {
        if self.esc { self.chars().eq(text.chars().map(u32::from)) } else { self.raw == text }
    }

    /// The decoded text. An unpaired surrogate becomes a replacement character: check
    /// [`lone`](Self::lone) where that matters.
    pub(crate) fn decode(&self) -> Cow<'_, str> {
        if !self.esc {
            return Cow::Borrowed(&self.raw);
        }
        let mut out = String::with_capacity(self.raw.len());
        let mut rest = &*self.raw;
        while let Some(at) = memchr(b'\\', rest.as_bytes()) {
            out.push_str(&rest[..at]);
            let mut chars = Chars { rest: &rest[at..] };
            out.extend(chars.next().map(|c| char::from_u32(c).unwrap_or('\u{fffd}')));
            rest = chars.rest;
        }
        out.push_str(rest);
        Cow::Owned(out)
    }

    /// Whether it holds an unpaired surrogate, which can't be sent as UTF-8.
    pub(crate) fn lone(&self) -> bool {
        self.esc
            && memchr::memmem::find(self.raw.as_bytes(), b"\\u").is_some()
            && self.chars().any(|c| (0xd800..0xe000).contains(&c))
    }

    /// The same text with only the escapes `json.dumps` needs. Equal texts are then equal bytes.
    pub(crate) fn canonical(self) -> Self {
        if !self.esc {
            return self;
        }
        let mut raw = String::with_capacity(self.raw.len());
        self.chars().for_each(|c| escape(c, &mut raw));
        Self::escaped(raw)
    }

    /// Python's `str.partition`: the parts around the first `mark`, which must be plain text.
    pub(crate) fn split_once(&self, mark: &str) -> Option<(Str<'a>, Str<'a>)> {
        let text = self.clone().canonical();
        let at = text.raw.find(mark)?;
        let (head, tail) = (at, at + mark.len());
        let cut = |from: usize, to: usize| match &text.raw {
            Cow::Borrowed(raw) => Str::from_raw(&raw[from..to]),
            Cow::Owned(raw) => Str::escaped(raw[from..to].to_owned()),
        };
        Some((cut(0, head), cut(tail, text.raw.len())))
    }

    /// Text from a parser.
    fn from_raw(raw: &'a str) -> Self {
        Self { raw: Cow::Borrowed(raw), esc: memchr(b'\\', raw.as_bytes()).is_some() }
    }

    pub(crate) fn concat<'s>(parts: impl IntoIterator<Item = &'s Str<'s>>) -> Str<'a> {
        let mut raw = String::new();
        parts.into_iter().for_each(|part| raw.push_str(&part.raw));
        Str::escaped(raw)
    }

    /// The first character, for `text[0]`.
    pub(crate) fn first(&self) -> Option<Str<'static>> {
        let mut raw = String::new();
        escape(self.chars().next()?, &mut raw);
        Some(Str::escaped(raw))
    }

    pub(crate) fn into_owned(self) -> Str<'static> {
        Str { raw: Cow::Owned(self.raw.into_owned()), esc: self.esc }
    }
}

impl PartialEq for Str<'_> {
    fn eq(&self, other: &Self) -> bool {
        if self.esc || other.esc {
            self.raw == other.raw || self.chars().eq(other.chars())
        } else {
            self.raw == other.raw
        }
    }
}

/// One value. Object keys are canonical, so they compare by bytes.
#[derive(Clone, Debug)]
pub(crate) enum J<'a> {
    Null,
    Bool(bool),
    /// Source text. From Python-style parsing also `NaN`, `Infinity` and `-Infinity`.
    Num(Cow<'a, str>),
    Str(Str<'a>),
    Arr(Vec<J<'a>>),
    Obj(Vec<(Str<'a>, J<'a>)>),
}

pub(crate) type Members<'a> = Vec<(Str<'a>, J<'a>)>;

pub(crate) fn s<'a>(text: &'static str) -> J<'a> {
    J::Str(Str::lit(text))
}

/// Object from pairs with plain names.
pub(crate) fn obj<'a, const N: usize>(members: [(&'static str, J<'a>); N]) -> J<'a> {
    J::Obj(members.into_iter().map(|(name, value)| (Str::lit(name), value)).collect())
}

pub(crate) fn whole(number: &str) -> bool {
    !number.contains(['.', 'e', 'E', 'N', 'I'])
}

fn double(number: &str) -> f64 {
    // Rust reads `NaN` and `Infinity` too.
    number.parse().unwrap_or(f64::NAN)
}

/// Python's text of a number. `None` for what isn't JSON.
fn number_text(raw: &str) -> Option<Cow<'_, str>> {
    if raw == "-0" {
        return Some("0".into());
    }
    if whole(raw) {
        return Some(raw.into());
    }
    let text = Number::from_f64(double(raw))?;
    Some(if text.as_str() == raw { raw.into() } else { text.as_str().to_owned().into() })
}

impl<'a> J<'a> {
    /// `value.get(name)`.
    pub(crate) fn get(&self, name: &str) -> R<Option<&J<'a>>> {
        let J::Obj(members) = self else { return Err(Bad) };
        Ok(find(members, name))
    }

    /// `value[name]`.
    pub(crate) fn at(&self, name: &str) -> R<&J<'a>> {
        self.get(name)?.ok_or(Bad)
    }

    /// `value.get(name)`, with null as absent.
    pub(crate) fn some(&self, name: &str) -> R<Option<&J<'a>>> {
        Ok(self.get(name)?.filter(|v| !matches!(v, J::Null)))
    }

    /// `value.get(name) or default`.
    pub(crate) fn full(&self, name: &str) -> R<Option<&J<'a>>> {
        Ok(self.get(name)?.filter(|v| v.truthy()))
    }

    pub(crate) fn members(&self) -> R<&Members<'a>> {
        if let J::Obj(members) = self { Ok(members) } else { Err(Bad) }
    }

    pub(crate) fn str(&self) -> R<&Str<'a>> {
        if let J::Str(text) = self { Ok(text) } else { Err(Bad) }
    }

    pub(crate) fn arr(&self) -> R<&[J<'a>]> {
        if let J::Arr(items) = self { Ok(items) } else { Err(Bad) }
    }

    pub(crate) fn is(&self, text: &str) -> bool {
        matches!(self, J::Str(value) if value.is(text))
    }

    pub(crate) fn truthy(&self) -> bool {
        match self {
            J::Null => false,
            J::Bool(b) => *b,
            J::Num(n) => double(n) != 0.0,
            J::Str(text) => !text.is_empty(),
            J::Arr(items) => !items.is_empty(),
            J::Obj(members) => !members.is_empty(),
        }
    }

    /// Can be a dict key or set element.
    pub(crate) fn hashable(&self) -> bool {
        !matches!(self, J::Arr(_) | J::Obj(_))
    }

    /// `type(value) is int`.
    pub(crate) fn int(&self) -> Option<&str> {
        if let J::Num(n) = self { Some(&**n).filter(|n| whole(n)) } else { None }
    }

    /// A positive `int`, capped at 64 bits.
    pub(crate) fn positive(&self) -> Option<u64> {
        let digits = self.int().filter(|n| !n.starts_with('-') && *n != "0")?;
        Some(digits.parse().unwrap_or(u64::MAX))
    }

    pub(crate) fn put(&mut self, name: &'static str, value: J<'a>) {
        if let J::Obj(members) = self {
            set(members, name, value);
        }
    }

    /// Python's `==`.
    pub(crate) fn same(&self, other: &J<'_>) -> bool {
        match (self, other) {
            (J::Null, J::Null) => true,
            (J::Str(a), J::Str(b)) => a.eq(b),
            (J::Arr(a), J::Arr(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same(b)),
            (J::Obj(a), J::Obj(b)) => {
                a.len() == b.len()
                    && a.iter().zip(b).all(|((key, value), (other_key, other))| {
                        if key.raw == other_key.raw {
                            value.same(other)
                        } else {
                            find(b, &key.raw).is_some_and(|other| value.same(other))
                        }
                    })
            }
            _ => match (self.numeric(), other.numeric()) {
                (Some(a), Some(b)) => same_number(a, b),
                _ => false,
            },
        }
    }

    fn numeric(&self) -> Option<&str> {
        match self {
            J::Bool(true) => Some("1"),
            J::Bool(false) => Some("0"),
            J::Num(n) if *n == "-0" => Some("0"),
            J::Num(n) => Some(n),
            _ => None,
        }
    }

    /// Equal values have equal digests, whatever the order of their members.
    pub(crate) fn digest(&self) -> u64 {
        let mix = |a: u64, b: u64| (a ^ b).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29);
        match self {
            J::Null => 7,
            J::Str(text) if text.esc => text.chars().fold(11, |all, c| mix(all, c.into())),
            J::Str(text) => text.raw.chars().fold(11, |all, c| mix(all, c.into())),
            J::Arr(items) => items.iter().fold(13, |all, item| mix(all, item.digest())),
            J::Obj(members) => members.iter().fold(17, |all: u64, (key, value)| {
                let key = key.raw.bytes().fold(19, |all, b| mix(all, b.into()));
                all.wrapping_add(mix(key, value.digest()))
            }),
            _ => mix(23, (double(self.numeric().unwrap_or("0")) + 0.0).to_bits()),
        }
    }

    pub(crate) fn into_owned(self) -> J<'static> {
        match self {
            J::Null => J::Null,
            J::Bool(b) => J::Bool(b),
            J::Num(n) => J::Num(Cow::Owned(n.into_owned())),
            J::Str(text) => J::Str(text.into_owned()),
            J::Arr(items) => J::Arr(items.into_iter().map(J::into_owned).collect()),
            J::Obj(members) => {
                J::Obj(members.into_iter().map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
            }
        }
    }

    /// For crates that take the shared type.
    pub(crate) fn to_value(&self) -> Value {
        match self {
            J::Null => Value::Null,
            J::Bool(b) => Value::Bool(*b),
            J::Num(n) => Number::new(n).map_or(Value::Null, Value::Number),
            J::Str(text) => Value::String(text.decode().into_owned()),
            J::Arr(items) => Value::Array(items.iter().map(J::to_value).collect()),
            J::Obj(members) => Value::Object(
                members.iter().map(|(k, v)| (k.decode().into_owned(), v.to_value())).collect(),
            ),
        }
    }

    /// Compact JSON. Fails on what UTF-8 JSON can't hold: NaN, infinities, unpaired surrogates.
    pub(crate) fn write(&self, out: &mut String) -> R<()> {
        self.put_text(out, true)
    }

    /// Like [`write`](Self::write), but an unpaired surrogate stays an escape. Python's ASCII
    /// output does that too.
    pub(crate) fn write_ascii(&self, out: &mut String) -> R<()> {
        self.put_text(out, false)
    }

    fn put_text(&self, out: &mut String, strict: bool) -> R<()> {
        match self {
            J::Null => out.push_str("null"),
            J::Bool(true) => out.push_str("true"),
            J::Bool(false) => out.push_str("false"),
            J::Num(n) => out.push_str(&number_text(n).ok_or(Bad)?),
            J::Str(text) => write_str(text, out, strict)?,
            J::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.put_text(out, strict)?;
                }
                out.push(']');
            }
            J::Obj(members) => {
                out.push('{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_str(key, out, strict)?;
                    out.push(':');
                    value.put_text(out, strict)?;
                }
                out.push('}');
            }
        }
        Ok(())
    }

    /// `json.dumps(value, ensure_ascii=False)` as the inside of another JSON string.
    pub(crate) fn dumped(&self, out: &mut String) {
        match self {
            J::Null => out.push_str("null"),
            J::Bool(true) => out.push_str("true"),
            J::Bool(false) => out.push_str("false"),
            J::Num(n) => match number_text(n) {
                Some(text) => out.push_str(&text),
                None if double(n).is_nan() => out.push_str("NaN"),
                None if n.starts_with('-') => out.push_str("-Infinity"),
                None => out.push_str("Infinity"),
            },
            J::Str(text) => dump_str(text, out),
            J::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.dumped(out);
                }
                out.push(']');
            }
            J::Obj(members) => {
                out.push('{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    dump_str(key, out);
                    out.push_str(": ");
                    value.dumped(out);
                }
                out.push('}');
            }
        }
    }

    /// Python's `str(value)`.
    pub(crate) fn display(&self) -> Str<'a> {
        match self {
            J::Str(text) => text.clone(),
            other => {
                let mut out = String::new();
                other.repr(&mut out);
                Str::text(&out)
            }
        }
    }

    fn repr(&self, out: &mut String) {
        match self {
            J::Null => out.push_str("None"),
            J::Bool(true) => out.push_str("True"),
            J::Bool(false) => out.push_str("False"),
            J::Num(n) => match number_text(n) {
                Some(text) => out.push_str(&text),
                None if double(n).is_nan() => out.push_str("nan"),
                None if n.starts_with('-') => out.push_str("-inf"),
                None => out.push_str("inf"),
            },
            J::Str(text) => repr_str(text, out),
            J::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.repr(out);
                }
                out.push(']');
            }
            J::Obj(members) => {
                out.push('{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    repr_str(key, out);
                    out.push_str(": ");
                    value.repr(out);
                }
                out.push('}');
            }
        }
    }
}

/// Python's `repr` of a string. Unprintable characters beyond the control range are left as
/// they are: this text only appears in messages about malformed provider errors.
fn repr_str(text: &Str<'_>, out: &mut String) {
    let quote = if text.raw.contains('\'') && !text.decode().contains('"') { '"' } else { '\'' };
    out.push(quote);
    for code in text.chars() {
        match char::from_u32(code) {
            Some('\n') => out.push_str("\\n"),
            Some('\r') => out.push_str("\\r"),
            Some('\t') => out.push_str("\\t"),
            Some('\\') => out.push_str("\\\\"),
            Some(c) if c == quote => {
                out.push('\\');
                out.push(c);
            }
            Some(c) if c < ' ' || ('\u{7f}'..='\u{a0}').contains(&c) || c == '\u{ad}' => {
                out.push_str(&format!("\\x{code:02x}"));
            }
            Some(c) => out.push(c),
            None => out.push_str(&format!("\\u{code:04x}")),
        }
    }
    out.push(quote);
}

pub(crate) fn write_str(text: &Str<'_>, out: &mut String, strict: bool) -> R<()> {
    if strict && text.lone() {
        return Err(Bad);
    }
    out.push('"');
    out.push_str(&text.raw);
    out.push('"');
    Ok(())
}

fn dump_str(text: &Str<'_>, out: &mut String) {
    out.push_str("\\\"");
    if text.esc {
        let mut inner = String::new();
        for code in text.chars() {
            if (0xd800..0xe000).contains(&code) {
                // `json.dumps` keeps it, so only the outer string escapes it.
                escape(code, out);
                continue;
            }
            inner.clear();
            escape(code, &mut inner);
            inner.chars().for_each(|c| escape(c.into(), out));
        }
    } else {
        out.push_str(&text.raw);
    }
    out.push_str("\\\"");
}

/// Compare numbers by value. Two integers compare by every digit.
fn same_number(a: &str, b: &str) -> bool {
    match (whole(a), whole(b)) {
        (true, true) => a == b,
        (false, false) => double(a) == double(b),
        (a_whole, _) => {
            let (int, float) = if a_whole { (a, double(b)) } else { (b, double(a)) };
            double(int) == float
                && (float.abs() < 9e15 || float.is_finite() && format!("{float:.0}") == int)
        }
    }
}

/// A member by its plain or canonical name.
pub(crate) fn find<'s, 'a>(members: &'s [(Str<'a>, J<'a>)], name: &str) -> Option<&'s J<'a>> {
    members.iter().find(|(key, _)| key.raw == name).map(|(_, value)| value)
}

pub(crate) fn find_mut<'s, 'a>(members: &'s mut Members<'a>, name: &str) -> Option<&'s mut J<'a>> {
    members.iter_mut().find(|(key, _)| key.raw == name).map(|(_, value)| value)
}

/// `members[name] = value`: a known name keeps its place.
pub(crate) fn set<'a>(members: &mut Members<'a>, name: &'static str, value: J<'a>) {
    match find_mut(members, name) {
        Some(old) => *old = value,
        None => members.push((Str::lit(name), value)),
    }
}

/// `members.pop(name, None)`.
pub(crate) fn pop<'a>(members: &mut Members<'a>, name: &str) -> Option<J<'a>> {
    let at = members.iter().position(|(key, _)| key.raw == name)?;
    Some(members.remove(at).1)
}

/// Whether every name is in the list.
pub(crate) fn only(members: &[(Str<'_>, J<'_>)], names: &[&str]) -> bool {
    members.iter().all(|(key, _)| names.contains(&&*key.raw))
}

/// Python refuses to convert longer integers.
const MAX_DIGITS: usize = 4300;
/// Members compared one by one before a hash set takes over.
const FEW: usize = 16;

/// Why a text isn't read.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ParseError {
    /// `json.loads` raises `ValueError`.
    Syntax,
    /// Deeper than any parser of the gateway takes. Python raises `RecursionError` later.
    Depth,
}

impl From<ParseError> for Bad {
    fn from(_: ParseError) -> Self {
        Bad
    }
}

type P<T> = Result<T, ParseError>;

/// Read text as `json.loads` does: the last repeated name wins at the first one's place, and
/// NaN, infinities and unpaired surrogates pass.
pub(crate) fn parse(text: &str) -> P<J<'_>> {
    run(text, false)
}

/// Read text that passed `JsonText::client`. Skips the checks that did.
pub(crate) fn parse_checked(text: &str) -> P<J<'_>> {
    run(text, true)
}

/// `json.loads(bytes)`, but only for UTF-8.
pub(crate) fn utf8(bytes: &[u8]) -> Option<&str> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    simdutf8::basic::from_utf8(bytes).ok()
}

fn run(text: &str, checked: bool) -> P<J<'_>> {
    let mut parser = Parser { text, b: text.as_bytes(), at: 0, checked };
    parser.space();
    let value = parser.value(1)?;
    parser.space();
    if parser.at == parser.b.len() { Ok(value) } else { Err(ParseError::Syntax) }
}

struct Parser<'a> {
    text: &'a str,
    b: &'a [u8],
    at: usize,
    checked: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> u8 {
        self.b.get(self.at).copied().unwrap_or(0)
    }

    fn space(&mut self) {
        while matches!(self.peek(), b' ' | b'\n' | b'\r' | b'\t') {
            self.at += 1;
        }
    }

    fn word(&mut self, word: &str, value: J<'a>) -> P<J<'a>> {
        if !self.b[self.at..].starts_with(word.as_bytes()) {
            return Err(ParseError::Syntax);
        }
        self.at += word.len();
        Ok(value)
    }

    fn value(&mut self, depth: usize) -> P<J<'a>> {
        match self.peek() {
            b'"' => self.string().map(J::Str),
            b'{' | b'[' if depth > MAX_JSON_DEPTH => Err(ParseError::Depth),
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b't' => self.word("true", J::Bool(true)),
            b'f' => self.word("false", J::Bool(false)),
            b'n' => self.word("null", J::Null),
            b'N' => self.word("NaN", J::Num("NaN".into())),
            b'I' => self.word("Infinity", J::Num("Infinity".into())),
            b'-' if self.b.get(self.at + 1) == Some(&b'I') => {
                self.word("-Infinity", J::Num("-Infinity".into()))
            }
            _ => self.number(),
        }
    }

    fn array(&mut self, depth: usize) -> P<J<'a>> {
        self.at += 1;
        self.space();
        let mut items = Vec::new();
        if self.peek() == b']' {
            self.at += 1;
            return Ok(J::Arr(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            if self.next(b']')? {
                return Ok(J::Arr(items));
            }
        }
    }

    /// Past a comma, or past the closing bracket (true).
    fn next(&mut self, close: u8) -> P<bool> {
        self.space();
        let c = self.peek();
        self.at += 1;
        if c == close {
            return Ok(true);
        }
        if c != b',' {
            return Err(ParseError::Syntax);
        }
        self.space();
        Ok(false)
    }

    fn object(&mut self, depth: usize) -> P<J<'a>> {
        self.at += 1;
        self.space();
        let mut members = Members::new();
        if self.peek() == b'}' {
            self.at += 1;
            return Ok(J::Obj(members));
        }
        loop {
            if self.peek() != b'"' {
                return Err(ParseError::Syntax);
            }
            let key = self.string()?.canonical();
            self.space();
            if self.peek() != b':' {
                return Err(ParseError::Syntax);
            }
            self.at += 1;
            self.space();
            members.push((key, self.value(depth + 1)?));
            if self.next(b'}')? {
                break;
            }
        }
        if !self.checked {
            unique(&mut members);
        }
        Ok(J::Obj(members))
    }

    fn string(&mut self) -> P<Str<'a>> {
        self.at += 1;
        let start = self.at;
        if self.checked {
            let end = string_end(self.b, start).ok_or(ParseError::Syntax)?;
            self.at = end.quote + 1;
            return Ok(Str { raw: Cow::Borrowed(&self.text[start..end.quote]), esc: end.escaped });
        }
        let mut esc = false;
        loop {
            let rest = self.b.get(self.at..).unwrap_or_default();
            let n = memchr2(b'"', b'\\', rest).ok_or(ParseError::Syntax)?;
            if rest[..n].iter().any(|&b| b < 0x20) {
                return Err(ParseError::Syntax);
            }
            self.at += n;
            if rest[n] == b'"' {
                break;
            }
            esc = true;
            let kind = self.b.get(self.at + 1).copied().unwrap_or(0);
            self.at += match kind {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => 2,
                b'u' if self.text.get(self.at + 2..).and_then(hex4).is_some() => 6,
                _ => return Err(ParseError::Syntax),
            };
        }
        let raw = &self.text[start..self.at];
        self.at += 1;
        Ok(Str { raw: Cow::Borrowed(raw), esc })
    }

    fn digits(&mut self) -> bool {
        let start = self.at;
        while self.peek().is_ascii_digit() {
            self.at += 1;
        }
        self.at > start
    }

    fn number(&mut self) -> P<J<'a>> {
        let start = self.at;
        if self.peek() == b'-' {
            self.at += 1;
        }
        let first = self.at;
        if self.peek() == b'0' {
            self.at += 1;
        } else if !self.digits() {
            return Err(ParseError::Syntax);
        }
        let end = self.at;
        // Like Python, stop before a dot or exponent without digits. That is then trailing data.
        if self.peek() == b'.' {
            self.at += 1;
            if !self.digits() {
                return Err(ParseError::Syntax);
            }
        }
        if matches!(self.peek(), b'e' | b'E') {
            self.at += 1;
            if matches!(self.peek(), b'+' | b'-') {
                self.at += 1;
            }
            if !self.digits() {
                return Err(ParseError::Syntax);
            }
        }
        if self.at == end && end - first > MAX_DIGITS {
            return Err(ParseError::Syntax);
        }
        Ok(J::Num(Cow::Borrowed(&self.text[start..self.at])))
    }
}

/// Keep the first place and the last value of each repeated name.
fn unique(members: &mut Members<'_>) {
    let repeated = if members.len() <= FEW {
        (1..members.len()).any(|i| members[..i].iter().any(|(k, _)| k.raw == members[i].0.raw))
    } else {
        let mut seen = HashSet::with_capacity(members.len());
        !members.iter().all(|(key, _)| seen.insert(&*key.raw))
    };
    if !repeated {
        return;
    }
    let mut places = std::collections::HashMap::<String, usize>::new();
    let mut kept = Members::with_capacity(members.len());
    for (key, value) in members.drain(..) {
        match places.get(&*key.raw) {
            Some(&at) => kept[at].1 = value,
            None => {
                places.insert(key.raw.clone().into_owned(), kept.len());
                kept.push((key, value));
            }
        }
    }
    *members = kept;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    fn text(value: &J<'_>) -> String {
        let mut out = String::new();
        value.write(&mut out).unwrap();
        out
    }

    #[test]
    fn reads_like_python() {
        let value = parse(r#" {"a":1,"b":[1e2,-0,1.50],"a":"\u0041\/\ud83d\ude00","\u0062":2} "#);
        assert_eq!(text(&value.unwrap()), r#"{"a":"\u0041\/\ud83d\ude00","b":2}"#);
        assert_eq!(text(&parse("[1e2,-0,1.50,-0.0]").unwrap()), "[100.0,0,1.5,-0.0]");
        for bad in
            ["", "01", "1.", "[1,]", "{\"a\"}", "\"\t\"", "\"\\x\"", "\"\\u12g4\"", "nul", "1 2"]
        {
            assert_eq!(parse(bad).unwrap_err(), ParseError::Syntax, "{bad}");
        }
        assert_eq!(parse(&"[".repeat(600)).unwrap_err(), ParseError::Depth);
        for odd in ["NaN", "[-Infinity]", "1e999", r#""\ud83d""#] {
            assert_eq!(parse(odd).unwrap().write(&mut String::new()), Err(Bad), "{odd}");
        }
    }

    #[test]
    fn strings() {
        let J::Str(text) = parse(r#""a\/b\n\"\ud83d\ude00\u00e9""#).unwrap() else { panic!() };
        assert_eq!(text.decode(), "a/b\n\"😀é");
        assert_eq!((text.len(), text.is("a/b\n\"😀é"), text.lone()), (7, true, false));
        assert_eq!(text.clone().canonical().raw(), "a/b\\n\\\"😀é");
        assert_eq!(text, Str::text("a/b\n\"😀é"));
        let (a, b) = text.split_once("/").unwrap();
        assert_eq!((a.raw(), b.raw()), ("a", "b\\n\\\"😀é"));
    }

    #[test]
    fn dumps_inside_a_string() {
        let value = parse(r#"{"k":["\n\u0001\"\\é\ud800",1.0,NaN]}"#).unwrap();
        let mut out = String::new();
        value.dumped(&mut out);
        assert_eq!(out, r#"{\"k\": [\"\\n\\u0001\\\"\\\\é\ud800\", 1.0, NaN]}"#);
    }

    #[test]
    fn equality_is_pythons() {
        let same = |a, b| {
            let (a, b) = (parse(a).unwrap(), parse(b).unwrap());
            assert!(!a.same(&b) || a.digest() == b.digest());
            a.same(&b)
        };
        assert!(same(r#"{"a":1,"b":true}"#, r#"{"b":1.0,"a":1.0}"#));
        assert!(same("[0,-0.0]", "[false,-0]"));
        assert!(!same("9007199254740993", "9007199254740992.0"));
        assert!(!same("null", "0") && !same("\"1\"", "1") && !same("NaN", "NaN"));
    }
}
