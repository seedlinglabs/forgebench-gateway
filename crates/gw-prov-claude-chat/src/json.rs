//! JSON as Python's `json.loads` reads it, with the source text of every value at hand.
//!
//! A [`Node`] borrows from the text it was read from, so an untouched value is written by
//! copying its span. An edited value drops its span, and so do the values around it.
//!
//! Unlike `gw_types::JsonText`, this reader takes NaN, infinities and unpaired surrogates,
//! because Python refuses them only when a value that holds one is written again. [`Doc`] says
//! whether there are any.

use crate::closing::closing_quote;
use memchr::memchr2;
use std::borrow::Cow;

/// Levels of arrays and objects.
const MAX_DEPTH: usize = gw_types::MAX_JSON_DEPTH;
/// Python refuses to convert longer integers.
const MAX_DIGITS: usize = 4300;
/// Members compared one by one before sorting takes over.
const FEW: usize = 16;

/// The source of a string, without its quotes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Str<'a> {
    pub raw: &'a str,
    escaped: bool,
    /// Holds half of a surrogate pair, which UTF-8 can't carry.
    pub lone: bool,
}

#[derive(Clone, Debug)]
pub(crate) enum Kind<'a> {
    Null,
    Bool(bool),
    Int,
    Float(f64),
    Str(Str<'a>),
    Array(Vec<Node<'a>>),
    /// Without repeated names. The last value wins and takes the first one's place.
    Object(Vec<(Str<'a>, Node<'a>)>),
}

#[derive(Clone, Debug)]
pub(crate) struct Node<'a> {
    /// The source text. Empty for an array or object that differs from it.
    raw: &'a str,
    pub kind: Kind<'a>,
}

/// A whole text.
pub(crate) struct Doc<'a> {
    pub root: Node<'a>,
    /// A number is NaN or infinite.
    pub odd: bool,
    /// A string holds an unpaired surrogate.
    pub lone: bool,
}

impl Doc<'_> {
    /// Whether Python can write the value as UTF-8 JSON.
    pub fn encodable(&self) -> bool {
        !self.odd && !self.lone || self.root.encodable()
    }
}

/// `json.loads(text)`. `None` if it raises.
pub(crate) fn parse(text: &str) -> Option<Doc<'_>> {
    read(text, false)
}

fn read(text: &str, checked: bool) -> Option<Doc<'_>> {
    let mut parser = Parser { text, b: text.as_bytes(), at: 0, checked, odd: false, lone: false };
    parser.space();
    let root = parser.value(1)?;
    parser.space();
    (parser.at == text.len()).then_some(Doc { root, odd: parser.odd, lone: parser.lone })
}

/// `json.loads(body)` for bytes, without the UTF-16 and UTF-32 that Python also takes.
pub(crate) fn parse_bytes(body: &[u8]) -> Option<Doc<'_>> {
    let text = std::str::from_utf8(body).ok()?;
    parse(text.strip_prefix('\u{feff}').unwrap_or(text))
}

/// The same for the text of a `JsonText::client`. Its strings only have to be passed over.
pub(crate) fn parse_checked(body: &[u8]) -> Option<Doc<'_>> {
    let text = std::str::from_utf8(body).ok()?;
    read(text.strip_prefix('\u{feff}').unwrap_or(text), true)
}

struct Parser<'a> {
    text: &'a str,
    b: &'a [u8],
    at: usize,
    /// It is strict JSON: no unknown escape, no control character, no half of a pair.
    checked: bool,
    odd: bool,
    lone: bool,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.peek() == Some(c);
        self.at += usize::from(found);
        found
    }

    fn word(&mut self, word: &str, kind: Kind<'a>) -> Option<Kind<'a>> {
        self.b.get(self.at..)?.starts_with(word.as_bytes()).then(|| {
            self.at += word.len();
            kind
        })
    }

    fn value(&mut self, depth: usize) -> Option<Node<'a>> {
        let start = self.at;
        let mut edited = false;
        let kind = match self.peek()? {
            b'"' => Kind::Str(self.string()?),
            b'{' => {
                let (members, changed) = self.object(depth)?;
                edited = changed;
                Kind::Object(members)
            }
            b'[' => {
                let (items, changed) = self.array(depth)?;
                edited = changed;
                Kind::Array(items)
            }
            b't' => self.word("true", Kind::Bool(true))?,
            b'f' => self.word("false", Kind::Bool(false))?,
            b'n' => self.word("null", Kind::Null)?,
            b'N' => self.not_finite("NaN", f64::NAN)?,
            b'I' => self.not_finite("Infinity", f64::INFINITY)?,
            b'-' if self.b.get(self.at + 1) == Some(&b'I') => {
                self.not_finite("-Infinity", f64::NEG_INFINITY)?
            }
            _ => self.number()?,
        };
        let raw = if edited { "" } else { self.text.get(start..self.at)? };
        Some(Node { raw, kind })
    }

    fn not_finite(&mut self, word: &str, value: f64) -> Option<Kind<'a>> {
        self.odd = true;
        self.word(word, Kind::Float(value))
    }

    fn digits(&mut self) -> Option<()> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        (self.at > start).then_some(())
    }

    fn number(&mut self) -> Option<Kind<'a>> {
        let start = self.at;
        self.eat(b'-');
        let whole = self.at;
        if !self.eat(b'0') {
            self.digits()?;
        }
        let end = self.at;
        // As in Python, a point or an exponent without digits ends the number before it, and
        // what follows is then an error in any place.
        if self.eat(b'.') {
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _sign = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        if self.at == end {
            return (end - whole <= MAX_DIGITS).then_some(Kind::Int);
        }
        let value: f64 = self.text.get(start..self.at)?.parse().ok()?;
        self.odd |= !value.is_finite();
        Some(Kind::Float(value))
    }

    fn string(&mut self) -> Option<Str<'a>> {
        self.at += 1;
        let start = self.at;
        if self.checked {
            let end = closing_quote(self.b, start)?;
            self.at = end + 1;
            let raw = self.text.get(start..end)?;
            let escaped = memchr::memchr(b'\\', raw.as_bytes()).is_some();
            return Some(Str { raw, escaped, lone: false });
        }
        let (mut escaped, mut lone) = (false, false);
        loop {
            let from = self.at;
            let found = from + memchr2(b'"', b'\\', self.b.get(from..)?)?;
            // A fold without an early exit, so the compiler can use vectors.
            if self.b.get(from..found)?.iter().fold(false, |bad, c| bad | (*c < 0x20)) {
                return None;
            }
            self.at = found + 1;
            if self.b.get(found) == Some(&b'"') {
                self.lone |= lone;
                return Some(Str { raw: self.text.get(start..found)?, escaped, lone });
            }
            escaped = true;
            let kind = self.peek()?;
            self.at += 1;
            match kind {
                b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                b'u' => {
                    let code = self.hex4()?;
                    if (0xdc00..0xe000).contains(&code) {
                        lone = true;
                    } else if (0xd800..0xdc00).contains(&code) {
                        let back = self.at;
                        let low = if self.b.get(back..)?.starts_with(b"\\u") {
                            self.at += 2;
                            self.hex4()?
                        } else {
                            0
                        };
                        if !(0xdc00..0xe000).contains(&low) {
                            self.at = back;
                            lone = true;
                        }
                    }
                }
                _ => return None,
            }
        }
    }

    fn hex4(&mut self) -> Option<u32> {
        let code = hex(self.b.get(self.at..self.at + 4)?)?;
        self.at += 4;
        Some(code)
    }

    fn array(&mut self, depth: usize) -> Option<(Vec<Node<'a>>, bool)> {
        self.at += 1;
        let (mut items, mut edited) = (Vec::new(), false);
        self.space();
        if self.eat(b']') {
            return Some((items, false));
        }
        if depth >= MAX_DEPTH {
            return None;
        }
        loop {
            self.space();
            let item = self.value(depth + 1)?;
            edited |= item.raw.is_empty();
            items.push(item);
            self.space();
            if self.eat(b']') {
                return Some((items, edited));
            }
            if !self.eat(b',') {
                return None;
            }
        }
    }

    fn object(&mut self, depth: usize) -> Option<(Vec<(Str<'a>, Node<'a>)>, bool)> {
        self.at += 1;
        let (mut members, mut edited) = (Vec::new(), false);
        self.space();
        if self.eat(b'}') {
            return Some((members, false));
        }
        if depth >= MAX_DEPTH {
            return None;
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return None;
            }
            let name = self.string()?;
            self.space();
            if !self.eat(b':') {
                return None;
            }
            self.space();
            let value = self.value(depth + 1)?;
            edited |= value.raw.is_empty();
            members.push((name, value));
            self.space();
            if self.eat(b'}') {
                break;
            }
            if !self.eat(b',') {
                return None;
            }
        }
        edited |= merge_repeated(&mut members);
        Some((members, edited))
    }
}

/// Give the first of several equal names the last value and drop the others.
fn merge_repeated(members: &mut Vec<(Str<'_>, Node<'_>)>) -> bool {
    let repeated = if members.len() <= FEW {
        members
            .iter()
            .enumerate()
            .any(|(i, (name, _))| members.iter().take(i).any(|(other, _)| other.same(name)))
    } else {
        let mut names: Vec<_> = members.iter().map(|(name, _)| name.key()).collect();
        names.sort_unstable();
        names.windows(2).any(|pair| matches!(pair, [a, b] if a == b))
    };
    if repeated {
        let mut places = std::collections::HashMap::new();
        let mut merged: Vec<(Str<'_>, Node<'_>)> = Vec::with_capacity(members.len());
        for (name, value) in members.drain(..) {
            let place = *places.entry(name.key()).or_insert(merged.len());
            match merged.get_mut(place) {
                Some(member) => member.1 = value,
                None => merged.push((name, value)),
            }
        }
        *members = merged;
    }
    repeated
}

fn hex(digits: &[u8]) -> Option<u32> {
    digits.iter().try_fold(0, |code, c| Some(code << 4 | char::from(*c).to_digit(16)?))
}

/// The code points of a string's source, with unpaired surrogates as they are.
struct Points<'a>(&'a str);

impl Iterator for Points<'_> {
    type Item = u32;

    fn next(&mut self) -> Option<u32> {
        let mut chars = self.0.chars();
        let first = chars.next()?;
        self.0 = chars.as_str();
        if first != '\\' {
            return Some(first.into());
        }
        let kind = chars.next()?;
        self.0 = chars.as_str();
        Some(match kind {
            'b' => 8,
            'f' => 12,
            'n' => 10,
            'r' => 13,
            't' => 9,
            'u' => {
                let high = self.unit()?;
                let rest = self.0;
                if (0xd800..0xdc00).contains(&high)
                    && let Some(after) = rest.strip_prefix("\\u")
                {
                    self.0 = after;
                    match self.unit() {
                        Some(low) if (0xdc00..0xe000).contains(&low) => {
                            return Some(0x10000 + ((high - 0xd800) << 10) + (low - 0xdc00));
                        }
                        _ => self.0 = rest,
                    }
                }
                high
            }
            other => other.into(),
        })
    }
}

impl Points<'_> {
    fn unit(&mut self) -> Option<u32> {
        let (digits, rest) = self.0.split_at_checked(4)?;
        self.0 = rest;
        hex(digits.as_bytes())
    }
}

impl<'a> Str<'a> {
    /// The decoded text. An unpaired surrogate becomes U+FFFD, so check [`lone`](Self::lone)
    /// where that matters.
    pub fn text(&self) -> Cow<'a, str> {
        if !self.escaped {
            return Cow::Borrowed(self.raw);
        }
        let mut text = String::with_capacity(self.raw.len());
        let mut points = Points(self.raw);
        // Copy whole runs. Long documents and arguments have few escapes.
        while let Some(at) = memchr::memchr(b'\\', points.0.as_bytes()) {
            let (plain, rest) = points.0.split_at(at);
            text.push_str(plain);
            points.0 = rest;
            text.extend(points.next().map(|c| char::from_u32(c).unwrap_or('\u{fffd}')));
        }
        text.push_str(points.0);
        Cow::Owned(text)
    }

    /// Python's `not text.strip()`. Most texts answer with their first character.
    pub fn blank(&self) -> bool {
        Points(self.raw).all(|c| char::from_u32(c).is_some_and(crate::text::is_space))
    }

    pub fn starts_with(&self, text: &str) -> bool {
        let mut points = Points(self.raw);
        text.chars().all(|c| points.next() == Some(c.into()))
    }

    /// Different for different strings, unpaired surrogates included.
    fn key(&self) -> Cow<'a, [u8]> {
        if !self.escaped {
            return Cow::Borrowed(self.raw.as_bytes());
        }
        let mut key = Vec::with_capacity(self.raw.len());
        for c in Points(self.raw) {
            match char::from_u32(c) {
                Some(c) => key.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                // Never valid UTF-8, so no other string has this key.
                None => key.extend_from_slice(&[0xff, (c >> 8) as u8, c as u8]),
            }
        }
        Cow::Owned(key)
    }

    pub fn is(&self, text: &str) -> bool {
        if self.escaped { *self.key() == *text.as_bytes() } else { self.raw == text }
    }

    pub fn same(&self, other: &Str<'_>) -> bool {
        if self.escaped || other.escaped {
            self.key() == other.key()
        } else {
            self.raw == other.raw
        }
    }
}

impl<'a> Node<'a> {
    pub fn str(&self) -> Option<&Str<'a>> {
        if let Kind::Str(text) = &self.kind { Some(text) } else { None }
    }

    pub fn is(&self, text: &str) -> bool {
        self.str().is_some_and(|s| s.is(text))
    }

    pub fn bool(&self) -> Option<bool> {
        if let Kind::Bool(value) = self.kind { Some(value) } else { None }
    }

    pub fn is_null(&self) -> bool {
        matches!(self.kind, Kind::Null)
    }

    /// The digits of an integer, with a sign only below zero.
    pub fn int(&self) -> Option<&'a str> {
        matches!(self.kind, Kind::Int).then(|| if self.raw == "-0" { "0" } else { self.raw })
    }

    /// An integer or a finite float, as a double.
    pub fn number(&self) -> Option<f64> {
        match self.kind {
            Kind::Int => self.raw.parse().ok(),
            Kind::Float(value) => Some(value),
            _ => None,
        }
    }

    pub fn array(&self) -> Option<&[Node<'a>]> {
        if let Kind::Array(items) = &self.kind { Some(items) } else { None }
    }

    pub fn object(&self) -> Option<&[(Str<'a>, Node<'a>)]> {
        if let Kind::Object(members) = &self.kind { Some(members) } else { None }
    }

    pub fn get(&self, name: &str) -> Option<&Node<'a>> {
        self.object()?.iter().find(|(key, _)| key.is(name)).map(|(_, value)| value)
    }

    pub fn get_mut(&mut self, name: &str) -> Option<&mut Node<'a>> {
        let Kind::Object(members) = &mut self.kind else { return None };
        members.iter_mut().find(|(key, _)| key.is(name)).map(|(_, value)| value)
    }

    /// An object whose names are exactly these.
    pub fn has_only(&self, names: &[&str]) -> bool {
        self.has_within(names) && self.object().is_some_and(|m| m.len() == names.len())
    }

    /// An object that has no other names than these.
    pub fn has_within(&self, names: &[&str]) -> bool {
        self.object()
            .is_some_and(|members| members.iter().all(|(key, _)| names.iter().any(|n| key.is(n))))
    }

    /// Forget the source text after a change below.
    pub fn edited(&mut self) {
        self.raw = "";
    }

    /// Keep only some members. True if any was removed.
    pub fn retain(&mut self, mut keep: impl FnMut(&Str<'a>, &Node<'a>) -> bool) -> bool {
        let Kind::Object(members) = &mut self.kind else { return false };
        let before = members.len();
        members.retain(|(name, value)| keep(name, value));
        let removed = members.len() < before;
        if removed {
            self.edited();
        }
        removed
    }

    /// Change every member. True if any call says that it changed something.
    pub fn each_member<E>(
        &mut self,
        mut change: impl FnMut(&Str<'a>, &mut Node<'a>) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let Kind::Object(members) = &mut self.kind else { return Ok(false) };
        let mut changed = false;
        for (name, value) in members {
            changed |= change(name, value)?;
        }
        if changed {
            self.edited();
        }
        Ok(changed)
    }

    /// Change every element, as [`each_member`](Self::each_member) does.
    pub fn each_item<E>(
        &mut self,
        mut change: impl FnMut(usize, &mut Node<'a>) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let Kind::Array(items) = &mut self.kind else { return Ok(false) };
        let mut changed = false;
        for (index, item) in items.iter_mut().enumerate() {
            changed |= change(index, item)?;
        }
        if changed {
            self.edited();
        }
        Ok(changed)
    }

    /// Python's `bool(value)`.
    pub fn truthy(&self) -> bool {
        match &self.kind {
            Kind::Null => false,
            Kind::Bool(value) => *value,
            Kind::Int | Kind::Float(_) => self.number() != Some(0.0),
            Kind::Str(text) => !text.raw.is_empty(),
            Kind::Array(items) => !items.is_empty(),
            Kind::Object(members) => !members.is_empty(),
        }
    }

    /// Python's `==`: `1`, `1.0` and `True` are equal, and the order of members doesn't count.
    pub fn equals(&self, other: &Node<'_>) -> bool {
        match (&self.kind, &other.kind) {
            (Kind::Null, Kind::Null) => true,
            (Kind::Str(a), Kind::Str(b)) => a.same(b),
            (Kind::Array(a), Kind::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.equals(b))
            }
            (Kind::Object(a), Kind::Object(b)) => {
                a.len() == b.len()
                    && a.iter().all(|(name, value)| {
                        b.iter().any(|(other, found)| name.same(other) && value.equals(found))
                    })
            }
            (Kind::Int, Kind::Int) => self.int() == other.int(),
            _ => match (self.as_number(), other.as_number()) {
                (Some(a), Some(b)) => a == b,
                _ => false,
            },
        }
    }

    /// Whether Python can write the value as UTF-8 JSON: no NaN, infinity or half a pair.
    pub fn encodable(&self) -> bool {
        match &self.kind {
            Kind::Float(value) => value.is_finite(),
            Kind::Str(text) => !text.lone,
            Kind::Array(items) => items.iter().all(Node::encodable),
            Kind::Object(members) => {
                members.iter().all(|(name, value)| !name.lone && value.encodable())
            }
            _ => true,
        }
    }

    fn as_number(&self) -> Option<f64> {
        self.bool().map(|b| f64::from(u8::from(b))).or_else(|| self.number())
    }

    /// Append the value: its source where nothing changed.
    pub fn write(&self, out: &mut Vec<u8>) {
        if !self.raw.is_empty() {
            out.extend_from_slice(self.raw.as_bytes());
            return;
        }
        match &self.kind {
            Kind::Array(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    comma(i, out);
                    item.write(out);
                }
                out.push(b']');
            }
            Kind::Object(members) => {
                out.push(b'{');
                for (i, (name, value)) in members.iter().enumerate() {
                    comma(i, out);
                    name.write(out);
                    out.push(b':');
                    value.write(out);
                }
                out.push(b'}');
            }
            // Only containers lose their source.
            _ => {}
        }
    }

    /// `json.dumps(value)`, which escapes everything beyond ASCII. The value must be finite.
    pub fn dumps(&self, out: &mut String) {
        match &self.kind {
            Kind::Null | Kind::Bool(_) => out.push_str(self.raw),
            Kind::Int => out.push_str(self.int().unwrap_or_default()),
            Kind::Float(value) => out.push_str(&float(*value)),
            Kind::Str(text) => text.dumps(out),
            Kind::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    out.push_str(if i > 0 { ", " } else { "" });
                    item.dumps(out);
                }
                out.push(']');
            }
            Kind::Object(members) => {
                out.push('{');
                for (i, (name, value)) in members.iter().enumerate() {
                    out.push_str(if i > 0 { ", " } else { "" });
                    name.dumps(out);
                    out.push_str(": ");
                    value.dumps(out);
                }
                out.push('}');
            }
        }
    }

    /// Python's `str(value)`.
    pub fn python_str(&self) -> String {
        match self.str() {
            Some(text) => text.text().into_owned(),
            None => {
                let mut out = String::new();
                self.repr(&mut out);
                out
            }
        }
    }

    fn repr(&self, out: &mut String) {
        match &self.kind {
            Kind::Null => out.push_str("None"),
            Kind::Bool(value) => out.push_str(if *value { "True" } else { "False" }),
            Kind::Int => out.push_str(self.int().unwrap_or_default()),
            Kind::Float(value) => out.push_str(&float(*value)),
            Kind::Str(text) => text.repr(out),
            Kind::Array(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    out.push_str(if i > 0 { ", " } else { "" });
                    item.repr(out);
                }
                out.push(']');
            }
            Kind::Object(members) => {
                out.push('{');
                for (i, (name, value)) in members.iter().enumerate() {
                    out.push_str(if i > 0 { ", " } else { "" });
                    name.repr(out);
                    out.push_str(": ");
                    value.repr(out);
                }
                out.push('}');
            }
        }
    }
}

/// Python's `repr` of a float.
fn float(value: f64) -> String {
    match gw_types::Number::from_f64(value) {
        Some(number) => number.as_str().to_owned(),
        None if value.is_nan() => "nan".into(),
        None => if value > 0.0 { "inf" } else { "-inf" }.into(),
    }
}

impl Str<'_> {
    /// Append the string with its quotes.
    pub fn write(&self, out: &mut Vec<u8>) {
        out.push(b'"');
        out.extend_from_slice(self.raw.as_bytes());
        out.push(b'"');
    }

    fn dumps(&self, out: &mut String) {
        out.push('"');
        if !self.escaped && self.raw.bytes().all(|c| c < 0x7f) {
            out.push_str(self.raw);
        } else {
            for c in Points(self.raw) {
                match char::from_u32(c) {
                    Some('"') => out.push_str("\\\""),
                    Some('\\') => out.push_str("\\\\"),
                    Some('\n') => out.push_str("\\n"),
                    Some('\r') => out.push_str("\\r"),
                    Some('\t') => out.push_str("\\t"),
                    Some('\u{8}') => out.push_str("\\b"),
                    Some('\u{c}') => out.push_str("\\f"),
                    Some(c @ ' '..='~') => out.push(c),
                    Some(c) => c.encode_utf16(&mut [0; 2]).iter().for_each(|u| escape(*u, out)),
                    None => escape(c as u16, out),
                }
            }
        }
        out.push('"');
    }

    fn repr(&self, out: &mut String) {
        let has = |quote: char| Points(self.raw).any(|c| c == u32::from(quote));
        let quote = if has('\'') && !has('"') { '"' } else { '\'' };
        out.push(quote);
        for c in Points(self.raw) {
            match char::from_u32(c) {
                Some('\n') => out.push_str("\\n"),
                Some('\r') => out.push_str("\\r"),
                Some('\t') => out.push_str("\\t"),
                Some(c) if c == '\\' || c == quote => out.extend(['\\', c]),
                Some(c) if crate::text::printable(c) => out.push(c),
                _ if c < 0x100 => out.push_str(&format!("\\x{c:02x}")),
                _ if c < 0x10000 => out.push_str(&format!("\\u{c:04x}")),
                _ => out.push_str(&format!("\\U{c:08x}")),
            }
        }
        out.push(quote);
    }
}

fn escape(unit: u16, out: &mut String) {
    out.push_str("\\u");
    for shift in [12, 8, 4, 0] {
        out.push(char::from_digit(u32::from(unit >> shift & 15), 16).unwrap_or('0'));
    }
}

/// A comma before every element but the first.
pub(crate) fn comma(index: usize, out: &mut Vec<u8>) {
    if index > 0 {
        out.push(b',');
    }
}

/// Append `text` as a JSON string.
pub(crate) fn quote(text: &str, out: &mut Vec<u8>) {
    out.push(b'"');
    let mut copied = 0;
    for (i, c) in text.bytes().enumerate() {
        if c >= 0x20 && c != b'"' && c != b'\\' {
            continue;
        }
        out.extend_from_slice(text.as_bytes().get(copied..i).unwrap_or_default());
        copied = i + 1;
        match c {
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', c]),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            _ => out.extend_from_slice(format!("\\u{c:04x}").as_bytes()),
        }
    }
    out.extend_from_slice(text.as_bytes().get(copied..).unwrap_or_default());
    out.push(b'"');
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(text: &str) -> String {
        let mut out = Vec::new();
        parse(text).unwrap().root.write(&mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn repeated_names_keep_the_first_place_and_the_last_value() {
        assert_eq!(written(r#"[ {"a":1, "b":2,"\u0061":3} , 4]"#), r#"[{"a":3,"b":2},4]"#);
        let many: Vec<String> = (0..40).map(|i| format!("\"k{}\":{i}", i % 30)).collect();
        let text = written(&format!("{{{}}}", many.join(",")));
        assert!(text.starts_with(r#"{"k0":30,"k1":31"#) && text.ends_with(r#""k29":29}"#));
        // Two different halves of a pair are two names.
        assert_eq!(parse(r#"{"\ud800":1,"\ud801":2}"#).unwrap().root.object().unwrap().len(), 2);
        assert_eq!(written(r#"{ "a" : 1 }"#), r#"{ "a" : 1 }"#);
    }

    #[test]
    fn python_takes_more_than_strict_json() {
        for (text, odd, lone) in [
            ("NaN", true, false),
            ("[-Infinity,Infinity]", true, false),
            ("1e999", true, false),
            (r#""\ud800x""#, false, true),
            (r#""\udc00\ud800""#, false, true),
            (r#""\ud83d\ude00""#, false, false),
        ] {
            let doc = parse(text).unwrap();
            assert_eq!((doc.odd, doc.lone), (odd, lone), "{text}");
        }
        for bad in
            ["", "01", "1.", ".5", "+1", "\"\t\"", r#""\x""#, "[1,]", "{\"a\" 1}", "1 2", "nul"]
        {
            assert!(parse(bad).is_none(), "{bad}");
        }
        assert!(parse(&"9".repeat(4300)).is_some() && parse(&"9".repeat(4301)).is_none());
        assert!(parse(&format!("{}{}", "[".repeat(512), "]".repeat(512))).is_some());
        assert!(parse(&format!("{}{}", "[".repeat(513), "]".repeat(513))).is_none());
    }

    #[test]
    fn dumps_and_str_like_python() {
        let doc = parse("{\"a\":[1E2,-0,\"é\u{7f}\\/\\ud800\\ud83d\\ude00\"],\"b\":{}}").unwrap();
        let mut out = String::new();
        doc.root.dumps(&mut out);
        assert_eq!(out, r#"{"a": [100.0, 0, "\u00e9\u007f/\ud800\ud83d\ude00"], "b": {}}"#);
        let doc = parse(r#"{"a":[null,true,"it's","\"'\u0001é\u200b"]}"#).unwrap();
        assert_eq!(doc.root.python_str(), r#"{'a': [None, True, "it's", '"\'\x01é\u200b']}"#);
        let mut quoted = Vec::new();
        quote("a\"\\\n\u{1}é", &mut quoted);
        assert_eq!(quoted, "\"a\\\"\\\\\\n\\u0001é\"".as_bytes());
    }

    #[test]
    fn equality_is_python_s() {
        let same = |a: &str, b: &str| parse(a).unwrap().root.equals(&parse(b).unwrap().root);
        assert!(same(r#"{"a":1,"b":true}"#, r#"{"b":1.0,"\u0061":1}"#));
        assert!(same("-0", "0") && same("[]", "[ ]"));
        assert!(!same("[]", "{}") && !same("null", "false") && !same("\"1\"", "1"));
    }
}
