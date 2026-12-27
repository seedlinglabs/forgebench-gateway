//! JSON as slices of its source, so that content nobody touches is copied and never rebuilt.
//!
//! `gw_types::JsonText` hides everything below its top level, and refuses texts that Python's
//! `json.loads` accepts in provider replies: unpaired surrogates, NaN and infinities. This
//! parser keeps them, and marks them as [`odd`](Node::odd).

use gw_types::{MAX_JSON_DEPTH, Number, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::Write;

/// Python refuses to convert longer integers.
const MAX_INT_DIGITS: usize = 4300;
/// Members compared one by one before a hash table takes over.
const FEW_KEYS: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The client's body. Its strict parser already refused repeated keys.
    Trusted,
    /// `json.loads`: the last of several equal keys wins.
    Lenient,
    /// Repeated keys, NaN and infinities are errors.
    Strict,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fault {
    Syntax,
    /// Deeper than [`MAX_JSON_DEPTH`].
    Depth,
}

/// A string as it was written, without its quotes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Text<'a> {
    raw: &'a str,
    escaped: bool,
    /// It holds an unpaired surrogate, which UTF-8 can't carry.
    lone: bool,
}

impl<'a> Text<'a> {
    /// `text` must need no escape.
    pub fn plain(text: &'a str) -> Self {
        Self { raw: text, escaped: false, lone: false }
    }

    /// The inside of a JSON string that this crate wrote.
    pub fn escaped(source: &'a str) -> Self {
        Self { raw: source, escaped: source.contains('\\'), lone: false }
    }

    pub fn is(self, text: &str) -> bool {
        if self.escaped { self.decode() == text } else { self.raw == text }
    }

    pub fn is_empty(self) -> bool {
        self.raw.is_empty()
    }

    /// The text. Unpaired surrogates become U+FFFD.
    pub fn decode(self) -> Cow<'a, str> {
        if !self.escaped {
            return Cow::Borrowed(self.raw);
        }
        let mut out = String::with_capacity(self.raw.len());
        let mut high = None;
        self.pieces(|piece| match piece {
            Piece::Str(text) => {
                if high.take().is_some() {
                    out.push('\u{fffd}');
                }
                out.push_str(text);
            }
            Piece::Unit(unit) => {
                let pair = high.take().map(|h| char::decode_utf16([h, unit]).next());
                match pair {
                    Some(Some(Ok(c))) => return out.push(c),
                    Some(_) => out.push('\u{fffd}'),
                    None => {}
                }
                match char::from_u32(unit.into()) {
                    Some(c) => out.push(c),
                    None if unit < 0xdc00 => high = Some(unit),
                    None => out.push('\u{fffd}'),
                }
            }
        });
        if high.is_some() {
            out.push('\u{fffd}');
        }
        Cow::Owned(out)
    }

    /// Runs without escapes, and one UTF-16 unit for each escape.
    fn pieces(self, mut each: impl FnMut(Piece<'a>)) {
        let mut rest = self.raw;
        while let Some((run, tail)) = rest.split_once('\\') {
            if !run.is_empty() {
                each(Piece::Str(run));
            }
            let mut chars = tail.chars();
            let unit = match chars.next() {
                Some('n') => 10,
                Some('r') => 13,
                Some('t') => 9,
                Some('b') => 8,
                Some('f') => 12,
                Some('u') => {
                    let (hex, after) = chars.as_str().split_at_checked(4).unwrap_or_default();
                    chars = after.chars();
                    u16::from_str_radix(hex, 16).unwrap_or(0xfffd)
                }
                // Only a quote, a slash and a backslash are left. All are ASCII.
                c => c.map_or(0xfffd, |c| c as u16),
            };
            each(Piece::Unit(unit));
            rest = chars.as_str();
        }
        if !rest.is_empty() {
            each(Piece::Str(rest));
        }
    }

    /// Python's `not text.strip()`.
    pub fn is_blank(self) -> bool {
        match self.raw.chars().next() {
            None => true,
            Some(c) if c != '\\' && !is_space(c) => false,
            _ => self.decode().chars().all(is_space),
        }
    }

    /// The source between the quotes, for use inside another JSON string.
    pub fn inner(self) -> &'a str {
        self.raw
    }

    pub fn lone(self) -> bool {
        self.lone
    }

    fn write(self, out: &mut String) {
        out.push('"');
        out.push_str(self.raw);
        out.push('"');
    }

    /// As `json.dumps` writes it with `ensure_ascii`.
    fn write_ascii(self, out: &mut String) {
        out.push('"');
        self.pieces(|piece| match piece {
            Piece::Unit(unit) => ascii_unit(unit, out),
            Piece::Str(text) => {
                for c in text.chars() {
                    if matches!(c, ' '..='~') {
                        out.push(c);
                    } else {
                        c.encode_utf16(&mut [0; 2]).iter().for_each(|unit| ascii_unit(*unit, out));
                    }
                }
            }
        });
        out.push('"');
    }
}

enum Piece<'a> {
    Str(&'a str),
    Unit(u16),
}

fn ascii_unit(unit: u16, out: &mut String) {
    match u8::try_from(unit) {
        Ok(b'"') => out.push_str("\\\""),
        Ok(b'\\') => out.push_str("\\\\"),
        Ok(b'\n') => out.push_str("\\n"),
        Ok(b'\r') => out.push_str("\\r"),
        Ok(b'\t') => out.push_str("\\t"),
        Ok(8) => out.push_str("\\b"),
        Ok(12) => out.push_str("\\f"),
        Ok(c @ b' '..=b'~') => out.push(c.into()),
        _ => {
            // Writing to a String can't fail.
            let _ = write!(out, "\\u{unit:04x}");
        }
    }
}

/// `str.isspace`. Rust leaves out four separators.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}')
}

/// Append `text` as a JSON string.
pub(crate) fn quote(text: &str, out: &mut String) {
    out.push('"');
    escape(text, out);
    out.push('"');
}

/// Append `text` for use inside a JSON string.
pub(crate) fn escape(text: &str, out: &mut String) {
    let mut from = 0;
    for (at, byte) in text.bytes().enumerate() {
        if byte >= b' ' && byte != b'"' && byte != b'\\' {
            continue;
        }
        // Every byte handled here is ASCII, so both offsets are character boundaries.
        out.push_str(text.get(from..at).unwrap_or_default());
        ascii_unit(byte.into(), out);
        from = at + 1;
    }
    out.push_str(text.get(from..).unwrap_or_default());
}

#[derive(Clone, Debug)]
pub(crate) enum Kind<'a> {
    Null,
    Bool(bool),
    Int,
    Float,
    /// `NaN`, `Infinity` or `-Infinity`.
    Special,
    Str(Text<'a>),
    Arr(Vec<Node<'a>>),
    Obj(Vec<(Text<'a>, Node<'a>)>),
}

#[derive(Clone, Debug)]
pub(crate) struct Node<'a> {
    pub kind: Kind<'a>,
    /// The source. Empty for a container that was built.
    raw: &'a str,
    /// Offset of `raw` in the parsed text.
    pub at: usize,
    /// `raw` says the same as `kind`.
    exact: bool,
    /// Something in it has no JSON form in UTF-8: an unpaired surrogate or no finite number.
    pub odd: bool,
}

impl<'a> Node<'a> {
    fn new(kind: Kind<'a>, raw: &'a str, at: usize, exact: bool) -> Self {
        let odd = match &kind {
            Kind::Null | Kind::Bool(_) | Kind::Int => false,
            Kind::Float => !raw.parse::<f64>().is_ok_and(f64::is_finite),
            Kind::Special => true,
            Kind::Str(text) => text.lone,
            Kind::Arr(items) => items.iter().any(|item| item.odd),
            Kind::Obj(members) => members.iter().any(|(key, value)| key.lone || value.odd),
        };
        Self { kind, raw, at, exact, odd }
    }

    pub fn object(members: Vec<(Text<'a>, Node<'a>)>) -> Self {
        Self::new(Kind::Obj(members), "", 0, false)
    }

    pub fn array(items: Vec<Node<'a>>) -> Self {
        Self::new(Kind::Arr(items), "", 0, false)
    }

    /// `text` must need no escape.
    pub fn plain(text: &'a str) -> Self {
        Self::string(Text::plain(text))
    }

    pub fn string(text: Text<'a>) -> Self {
        Self::new(Kind::Str(text), "", 0, false)
    }

    /// Bytes of the source.
    pub fn len(&self) -> usize {
        self.raw.len()
    }

    pub fn members(&self) -> Option<&[(Text<'a>, Node<'a>)]> {
        if let Kind::Obj(members) = &self.kind { Some(members) } else { None }
    }

    pub fn items(&self) -> Option<&[Node<'a>]> {
        if let Kind::Arr(items) = &self.kind { Some(items) } else { None }
    }

    pub fn text(&self) -> Option<Text<'a>> {
        if let Kind::Str(text) = &self.kind { Some(*text) } else { None }
    }

    pub fn is_null(&self) -> bool {
        matches!(self.kind, Kind::Null)
    }

    pub fn as_bool(&self) -> Option<bool> {
        if let Kind::Bool(value) = self.kind { Some(value) } else { None }
    }

    /// A member. `None` too if this isn't an object.
    pub fn get(&self, name: &str) -> Option<&Node<'a>> {
        self.members()?.iter().find(|(key, _)| key.is(name)).map(|(_, value)| value)
    }

    pub fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    pub fn is(&self, text: &str) -> bool {
        self.text().is_some_and(|t| t.is(text))
    }

    /// An object with exactly these members, which must be distinct.
    pub fn has_exactly(&self, names: &[&str]) -> bool {
        self.members().is_some_and(|m| m.len() == names.len()) && self.has_only(names)
    }

    /// An object without other members.
    pub fn has_only(&self, names: &[&str]) -> bool {
        self.members().is_some_and(|m| m.iter().all(|(key, _)| names.iter().any(|n| key.is(n))))
    }

    /// An integer or a float, never a boolean.
    pub fn number(&self) -> Option<f64> {
        match self.kind {
            Kind::Int | Kind::Float => self.raw.parse().ok(),
            _ => None,
        }
    }

    pub fn is_int(&self) -> bool {
        matches!(self.kind, Kind::Int)
    }

    /// The digits of an integer that is zero or more.
    pub fn count(&self) -> Option<&'a str> {
        match self.kind {
            Kind::Int if self.raw == "-0" => Some("0"),
            Kind::Int if !self.raw.starts_with('-') => Some(self.raw),
            _ => None,
        }
    }

    /// An integer above zero.
    pub fn is_positive(&self) -> bool {
        self.count().is_some_and(|digits| digits != "0")
    }

    /// Python's `bool(value)`.
    pub fn truthy(&self) -> bool {
        match &self.kind {
            Kind::Null => false,
            Kind::Bool(value) => *value,
            Kind::Int | Kind::Float => self.number() != Some(0.0),
            Kind::Special => true,
            Kind::Str(text) => !text.is_empty(),
            Kind::Arr(items) => !items.is_empty(),
            Kind::Obj(members) => !members.is_empty(),
        }
    }

    /// The same meaning. Copies the source wherever nothing changed.
    pub fn write(&self, out: &mut String) {
        if self.exact {
            return out.push_str(self.raw);
        }
        match &self.kind {
            Kind::Str(text) => text.write(out),
            Kind::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.write(out);
                }
                out.push(']');
            }
            Kind::Obj(members) => {
                out.push('{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    key.write(out);
                    out.push(':');
                    value.write(out);
                }
                out.push('}');
            }
            // Never built, so always exact.
            _ => out.push_str(self.raw),
        }
    }

    /// The exact text of `json.dumps(value)`. NaN and infinities print as Python prints them.
    pub fn dumps(&self, out: &mut String) {
        match &self.kind {
            Kind::Null => out.push_str("null"),
            Kind::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Kind::Int => out.push_str(if self.raw == "-0" { "0" } else { self.raw }),
            Kind::Float => match float_repr(self.raw) {
                Some(text) => out.push_str(&text),
                None if self.raw.starts_with('-') => out.push_str("-Infinity"),
                None => out.push_str("Infinity"),
            },
            Kind::Special => out.push_str(self.raw),
            Kind::Str(text) => text.write_ascii(out),
            Kind::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.dumps(out);
                }
                out.push(']');
            }
            Kind::Obj(members) => {
                out.push('{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    key.write_ascii(out);
                    out.push_str(": ");
                    value.dumps(out);
                }
                out.push('}');
            }
        }
    }

    /// Everything that has no finite number becomes null.
    pub fn to_value(&self) -> Value {
        match &self.kind {
            Kind::Null | Kind::Special => Value::Null,
            Kind::Bool(value) => Value::Bool(*value),
            Kind::Int | Kind::Float => Number::new(self.raw).map_or(Value::Null, Value::Number),
            Kind::Str(text) => Value::String(text.decode().into_owned()),
            Kind::Arr(items) => Value::Array(items.iter().map(Node::to_value).collect()),
            Kind::Obj(members) => Value::Object(
                members.iter().map(|(k, v)| (k.decode().into_owned(), v.to_value())).collect(),
            ),
        }
    }

    /// `str(value)`. `repr` applies inside lists and dicts.
    pub fn python_str(&self, repr: bool, out: &mut String) {
        match &self.kind {
            Kind::Null => out.push_str("None"),
            Kind::Bool(value) => out.push_str(if *value { "True" } else { "False" }),
            Kind::Int => out.push_str(if self.raw == "-0" { "0" } else { self.raw }),
            Kind::Float => match float_repr(self.raw) {
                Some(text) => out.push_str(&text),
                None => out.push_str(if self.raw.starts_with('-') { "-inf" } else { "inf" }),
            },
            Kind::Special => out.push_str(match self.raw {
                "NaN" => "nan",
                "Infinity" => "inf",
                _ => "-inf",
            }),
            Kind::Str(text) if repr => crate::text::repr(&text.decode(), out),
            Kind::Str(text) => out.push_str(&text.decode()),
            Kind::Arr(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    item.python_str(true, out);
                }
                out.push(']');
            }
            Kind::Obj(members) => {
                out.push('{');
                for (i, (key, value)) in members.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    crate::text::repr(&key.decode(), out);
                    out.push_str(": ");
                    value.python_str(true, out);
                }
                out.push('}');
            }
        }
    }
}

/// Python's `repr`, or `None` beyond the range of a double.
fn float_repr(raw: &str) -> Option<String> {
    Number::from_f64(raw.parse().ok()?).map(|n| n.as_str().to_owned())
}

/// The sum of two decimal numbers. Python's counters have no size limit.
pub(crate) fn sum(a: &str, b: &str) -> String {
    if let (Ok(a), Ok(b)) = (a.parse::<u64>(), b.parse::<u64>()) {
        return (u128::from(a) + u128::from(b)).to_string();
    }
    let digit = |s: &str, i: usize| {
        s.len().checked_sub(i + 1).and_then(|at| s.as_bytes().get(at)).map_or(0, |c| c - b'0')
    };
    let mut carry = 0;
    let mut out = Vec::new();
    for i in 0..a.len().max(b.len()) {
        let total = digit(a, i) + digit(b, i) + carry;
        out.push(char::from(b'0' + total % 10));
        carry = total / 10;
    }
    if carry > 0 {
        out.push('1');
    }
    out.iter().rev().collect()
}

/// Parse one complete value.
pub(crate) fn parse(text: &str, mode: Mode) -> Result<Node<'_>, Fault> {
    let mut parser = Parser { text, b: text.as_bytes(), at: 0, mode };
    parser.space();
    let node = parser.value(1)?;
    parser.space();
    if parser.at == text.len() { Ok(node) } else { Err(Fault::Syntax) }
}

/// Parse a buffered reply as `json.loads(bytes)` does. Texts in UTF-16 and UTF-32 are refused.
pub(crate) fn parse_reply(body: &[u8]) -> Result<Node<'_>, Fault> {
    let body = body.strip_prefix(b"\xef\xbb\xbf").unwrap_or(body);
    parse(std::str::from_utf8(body).map_err(|_| Fault::Syntax)?, Mode::Lenient)
}

struct Parser<'a> {
    text: &'a str,
    b: &'a [u8],
    at: usize,
    mode: Mode,
}

impl<'a> Parser<'a> {
    fn space(&mut self) {
        while matches!(self.b.get(self.at), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        let hit = self.b.get(self.at) == Some(&byte);
        self.at += usize::from(hit);
        hit
    }

    fn slice(&self, from: usize) -> Result<&'a str, Fault> {
        self.text.get(from..self.at).ok_or(Fault::Syntax)
    }

    fn word(&mut self, word: &str, kind: Kind<'a>) -> Result<Node<'a>, Fault> {
        let from = self.at;
        if !self.b.get(from..).is_some_and(|rest| rest.starts_with(word.as_bytes())) {
            return Err(Fault::Syntax);
        }
        self.at += word.len();
        Ok(Node::new(kind, self.slice(from)?, from, true))
    }

    fn special(&mut self, word: &str) -> Result<Node<'a>, Fault> {
        if self.mode == Mode::Strict {
            return Err(Fault::Syntax);
        }
        self.word(word, Kind::Special)
    }

    fn value(&mut self, depth: usize) -> Result<Node<'a>, Fault> {
        let from = self.at;
        match self.b.get(from).ok_or(Fault::Syntax)? {
            b'"' => {
                let text = self.string()?;
                Ok(Node::new(Kind::Str(text), self.slice(from)?, from, true))
            }
            b'{' | b'[' if depth > MAX_JSON_DEPTH => Err(Fault::Depth),
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b't' => self.word("true", Kind::Bool(true)),
            b'f' => self.word("false", Kind::Bool(false)),
            b'n' => self.word("null", Kind::Null),
            b'N' => self.special("NaN"),
            b'I' => self.special("Infinity"),
            b'-' if self.b.get(from + 1) == Some(&b'I') => self.special("-Infinity"),
            _ => self.number(),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Node<'a>, Fault> {
        let from = self.at;
        self.at += 1;
        let mut members = Vec::new();
        self.space();
        if !self.eat(b'}') {
            loop {
                self.space();
                let key = self.string()?;
                self.space();
                if !self.eat(b':') {
                    return Err(Fault::Syntax);
                }
                self.space();
                members.push((key, self.value(depth + 1)?));
                self.space();
                if self.eat(b'}') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(Fault::Syntax);
                }
            }
        }
        let unique = self.mode == Mode::Trusted || !collapse(&mut members);
        if !unique && self.mode == Mode::Strict {
            return Err(Fault::Syntax);
        }
        let exact = unique && members.iter().all(|(_, value)| value.exact);
        Ok(Node::new(Kind::Obj(members), self.slice(from)?, from, exact))
    }

    fn array(&mut self, depth: usize) -> Result<Node<'a>, Fault> {
        let from = self.at;
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if !self.eat(b']') {
            loop {
                self.space();
                items.push(self.value(depth + 1)?);
                self.space();
                if self.eat(b']') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(Fault::Syntax);
                }
            }
        }
        let exact = items.iter().all(|item| item.exact);
        Ok(Node::new(Kind::Arr(items), self.slice(from)?, from, exact))
    }

    fn string(&mut self) -> Result<Text<'a>, Fault> {
        if !self.eat(b'"') {
            return Err(Fault::Syntax);
        }
        let from = self.at;
        if self.mode == Mode::Trusted {
            let end = gw_wire::text::string_end(self.b, from).ok_or(Fault::Syntax)?;
            self.at = end.quote + 1;
            let raw = self.text.get(from..end.quote).ok_or(Fault::Syntax)?;
            // The strict parser refused unpaired surrogates.
            return Ok(Text { raw, escaped: end.escaped, lone: false });
        }
        let (mut escaped, mut lone) = (false, false);
        // The high surrogate that ended right here, if any.
        let mut high = None;
        loop {
            let end = special(self.b, self.at);
            if end > self.at {
                lone |= high.take().is_some();
            }
            self.at = end;
            if self.eat(b'"') {
                lone |= high.is_some();
                let raw = self.text.get(from..self.at - 1).ok_or(Fault::Syntax)?;
                return Ok(Text { raw, escaped, lone });
            }
            // The end of the text, or a control character.
            if !self.eat(b'\\') {
                return Err(Fault::Syntax);
            }
            escaped = true;
            let kind = self.b.get(self.at).ok_or(Fault::Syntax)?;
            self.at += 1;
            let unit = match kind {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => 0,
                b'u' => self.hex()?,
                _ => return Err(Fault::Syntax),
            };
            match (high.take(), unit) {
                (Some(()), 0xdc00..=0xdfff) => {}
                (before, _) => {
                    lone |= before.is_some() || matches!(unit, 0xdc00..=0xdfff);
                    high = matches!(unit, 0xd800..=0xdbff).then_some(());
                }
            }
        }
    }

    fn hex(&mut self) -> Result<u32, Fault> {
        let digits = self.b.get(self.at..self.at + 4).ok_or(Fault::Syntax)?;
        self.at += 4;
        digits.iter().try_fold(0, |n, c| {
            char::from(*c).to_digit(16).map(|d| n * 16 + d).ok_or(Fault::Syntax)
        })
    }

    fn digits(&mut self) -> usize {
        let from = self.at;
        while self.b.get(self.at).is_some_and(u8::is_ascii_digit) {
            self.at += 1;
        }
        self.at - from
    }

    fn number(&mut self) -> Result<Node<'a>, Fault> {
        let from = self.at;
        self.eat(b'-');
        let first = self.b.get(self.at).copied();
        let whole = self.digits();
        if whole == 0 || (first == Some(b'0') && whole > 1) {
            return Err(Fault::Syntax);
        }
        let mut kind = Kind::Int;
        if self.eat(b'.') {
            kind = Kind::Float;
            if self.digits() == 0 {
                return Err(Fault::Syntax);
            }
        }
        if matches!(self.b.get(self.at), Some(b'e' | b'E')) {
            kind = Kind::Float;
            self.at += 1;
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            if self.digits() == 0 {
                return Err(Fault::Syntax);
            }
        }
        if matches!(kind, Kind::Int) && whole > MAX_INT_DIGITS {
            return Err(Fault::Syntax);
        }
        Ok(Node::new(kind, self.slice(from)?, from, true))
    }
}

/// Index of the first quote, backslash or control byte at or after `at`, or the length.
#[inline]
fn special(b: &[u8], mut at: usize) -> usize {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    while let Some(block) = b.get(at..).and_then(|rest| rest.first_chunk()) {
        // The top bit of each byte that is below `n`. Bytes after the first hit may be wrong.
        let x = u64::from_le_bytes(*block);
        let below = |x: u64, n: u64| x.wrapping_sub(ONES * n) & !x;
        let equal = |c: u8| below(x ^ (ONES * u64::from(c)), 1);
        let hits = (below(x, 0x20) | equal(b'"') | equal(b'\\')) & (ONES << 7);
        if hits != 0 {
            return at + hits.trailing_zeros() as usize / 8;
        }
        at += 8;
    }
    let tail = b.get(at..).unwrap_or_default();
    let stop = |c: &u8| matches!(c, b'"' | b'\\' | ..=0x1f);
    at + tail.iter().position(stop).unwrap_or(tail.len())
}

/// Keep the first place and the last value of each key, like a dict. True if any was repeated.
fn collapse<'a>(members: &mut Vec<(Text<'a>, Node<'a>)>) -> bool {
    let same = |a: Text, b: Text| if a.escaped { b.is(&a.decode()) } else { b.is(a.raw) };
    let repeated = if members.len() <= FEW_KEYS {
        members
            .iter()
            .enumerate()
            .any(|(i, (key, _))| members.iter().take(i).any(|(earlier, _)| same(*key, *earlier)))
    } else {
        let mut seen = std::collections::HashSet::with_capacity(members.len());
        !members.iter().all(|(key, _)| seen.insert(key.decode()))
    };
    if !repeated {
        return false;
    }
    let mut places: HashMap<Cow<'a, str>, usize> = HashMap::new();
    let mut kept: Vec<(Text<'a>, Node<'a>)> = Vec::new();
    for (key, value) in members.drain(..) {
        match places.get(&key.decode()).and_then(|at| kept.get_mut(*at)) {
            Some(member) => member.1 = value,
            None => {
                places.insert(key.decode(), kept.len());
                kept.push((key, value));
            }
        }
    }
    *members = kept;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dumps(text: &str) -> String {
        let mut out = String::new();
        parse(text, Mode::Lenient).unwrap().dumps(&mut out);
        out
    }

    #[test]
    fn dumps_like_python() {
        assert_eq!(
            dumps(
                r#"{"a":[1,-0,1e2,1e999,NaN,-Infinity],"\u0062\/":"é\ud83d\ude00\ud800\u007f\n"}"#
            ),
            r#"{"a": [1, 0, 100.0, Infinity, NaN, -Infinity], "b/": "\u00e9\ud83d\ude00\ud800\u007f\n"}"#
        );
    }

    #[test]
    fn repeated_keys_keep_the_first_place_and_the_last_value() {
        let text = r#"{"a":1,"b":2,"\u0061":[3]}"#;
        assert_eq!(dumps(text), r#"{"a": [3], "b": 2}"#);
        let mut out = String::new();
        parse(text, Mode::Lenient).unwrap().write(&mut out);
        assert_eq!(out, r#"{"a":[3],"b":2}"#);
        assert_eq!(parse(text, Mode::Strict).unwrap_err(), Fault::Syntax);
        let many: Vec<_> = (0..40).map(|i| format!("\"k{}\":{i}", i % 30)).collect();
        let text = format!("{{{}}}", many.join(","));
        let node = parse(&text, Mode::Lenient).unwrap();
        assert_eq!(node.members().unwrap().len(), 30);
        assert_eq!(node.get("k5").unwrap().count(), Some("35"));
    }

    #[test]
    fn surrogates() {
        for (text, lone, decoded) in [
            (r#""\ud83d\ude00""#, false, "\u{1f600}"),
            (r#""\ud83dx\ude00""#, true, "\u{fffd}x\u{fffd}"),
            (r#""\ud83d\ud83d\ude00""#, true, "\u{fffd}\u{1f600}"),
            (r#""\ud83d""#, true, "\u{fffd}"),
            (r#""\ud83d\n""#, true, "\u{fffd}\n"),
        ] {
            let node = parse(text, Mode::Lenient).unwrap();
            assert_eq!((node.odd, &*node.text().unwrap().decode()), (lone, decoded), "{text}");
        }
    }

    #[test]
    fn refused_texts() {
        for text in [
            "",
            "01",
            "1.",
            ".5",
            "+1",
            "1e",
            "[1,]",
            "{\"a\":1,}",
            "{a:1}",
            "\"\t\"",
            "\"\\x\"",
            "\"\\u12\"",
            "\"",
            "tru",
            "[1] 2",
            "\u{feff}1",
            "-",
            "[",
            "{\"a\"",
        ] {
            assert_eq!(parse(text, Mode::Lenient).unwrap_err(), Fault::Syntax, "{text}");
        }
        let deep = "[".repeat(513) + &"]".repeat(513);
        assert_eq!(parse(&deep, Mode::Lenient).unwrap_err(), Fault::Depth);
        assert!(parse(&deep[1..1025], Mode::Lenient).is_ok());
    }

    #[test]
    fn special_bytes_are_found_anywhere() {
        for byte in 0..=255u8 {
            for at in 0..20 {
                let mut text = [b'\x7f'; 20];
                text[at] = byte;
                let stop = byte < 0x20 || byte == b'"' || byte == b'\\';
                assert_eq!(special(&text, 0), if stop { at } else { 20 }, "{byte} {at}");
            }
        }
    }

    #[test]
    fn sums_have_no_limit() {
        assert_eq!(sum("0", "0"), "0");
        assert_eq!(sum("18446744073709551615", "1"), "18446744073709551616");
        assert_eq!(sum("99999999999999999999999", "1"), "100000000000000000000000");
    }
}
