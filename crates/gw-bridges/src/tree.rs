//! A borrowed JSON tree. Strings and numbers stay slices of the input, so untouched content
//! is copied once, from the client's text to the provider's.

use gw_types::JsonText;
use gw_wire::text::string_end;
use memchr::memchr2;
use std::borrow::Cow;
use std::collections::HashMap;

/// Which texts are accepted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// Text that [`JsonText::client`](gw_types::JsonText::client) accepted. The rules of
    /// `Strict` hold already and are not checked again.
    Checked,
    /// Python's `strict_json`: no repeated key, no lone surrogate, no number beyond a double.
    Strict,
    /// Python's `json.loads`: the last repeated key wins, and `NaN` and lone surrogates pass.
    /// Whoever writes such a value has to refuse it.
    Python,
}

/// How to read a client's text again.
pub fn mode_of(text: &JsonText) -> Mode {
    // `JsonText::provider` lets repeated keys pass, and then has this mark.
    if text.ambiguous() { Mode::Strict } else { Mode::Checked }
}

/// Why a text has no tree.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Bad {
    /// Not JSON in this mode.
    Syntax,
    /// Python may read it, but this gateway can't represent it.
    Unusable,
}

/// The inside of a JSON string, as written.
#[derive(Clone, Copy, Debug)]
pub struct Raw<'a> {
    pub inner: &'a str,
    pub escaped: bool,
}

#[derive(Clone, Debug)]
pub enum Node<'a> {
    Null,
    Bool(bool),
    /// Source text. In Python mode also `NaN`, `Infinity` and `-Infinity`.
    Num(&'a str),
    Str(Raw<'a>),
    /// Elements and source text.
    Arr(Vec<Node<'a>>, &'a str),
    /// Members and source text. After a repeated key, only the members are right.
    Obj(Vec<(Raw<'a>, Node<'a>)>, &'a str),
}

pub static NULL: Node<'static> = Node::Null;

impl<'a> Raw<'a> {
    /// The decoded text. `None` with a lone surrogate.
    pub fn text(self) -> Option<Cow<'a, str>> {
        if self.escaped { unescape(self.inner).map(Cow::Owned) } else { Some(self.inner.into()) }
    }

    pub fn is(self, text: &str) -> bool {
        if self.escaped { self.text().is_some_and(|t| t == text) } else { self.inner == text }
    }

    fn same(self, other: Raw<'_>) -> bool {
        if !self.escaped && !other.escaped {
            return self.inner == other.inner;
        }
        match (self.text(), other.text()) {
            (Some(a), Some(b)) => a == b,
            // Two lone surrogates in one key. Close enough: nothing here reads such a key.
            _ => self.inner == other.inner,
        }
    }
}

impl<'a> Node<'a> {
    pub fn parse(text: &'a str, mode: Mode) -> Result<Self, Bad> {
        let mut p = Parser { text, b: text.as_bytes(), at: 0, mode };
        p.space();
        let node = p.value(1)?;
        p.space();
        if p.at == p.b.len() { Ok(node) } else { Err(Bad::Syntax) }
    }

    pub fn get(&self, name: &str) -> Option<&Node<'a>> {
        self.members()?.iter().find(|(key, _)| key.is(name)).map(|(_, value)| value)
    }

    /// Python's `value.get(name)`: a missing member is null.
    pub fn at(&self, name: &str) -> &Node<'a> {
        self.get(name).unwrap_or(&NULL)
    }

    pub fn members(&self) -> Option<&[(Raw<'a>, Node<'a>)]> {
        if let Self::Obj(members, _) = self { Some(members) } else { None }
    }

    pub fn items(&self) -> Option<&[Node<'a>]> {
        if let Self::Arr(items, _) = self { Some(items) } else { None }
    }

    pub fn raw(&self) -> Option<Raw<'a>> {
        if let Self::Str(raw) = self { Some(*raw) } else { None }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }

    pub fn is(&self, text: &str) -> bool {
        self.raw().is_some_and(|raw| raw.is(text))
    }

    /// Python's `bool(value)`.
    pub fn truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(value) => *value,
            Self::Num(text) => text.parse() != Ok(0.0),
            Self::Str(raw) => !raw.inner.is_empty(),
            Self::Arr(items, _) => !items.is_empty(),
            Self::Obj(members, _) => !members.is_empty(),
        }
    }

    /// How many lists and objects lie inside each other.
    pub fn depth(&self) -> usize {
        match self {
            Self::Arr(items, _) => 1 + items.iter().map(Self::depth).max().unwrap_or(0),
            Self::Obj(members, _) => 1 + members.iter().map(|(_, v)| v.depth()).max().unwrap_or(0),
            _ => 0,
        }
    }

    /// The source text of a number that is a Python `int`.
    pub fn int(&self) -> Option<&'a str> {
        match self {
            Self::Num(text) if is_int(text) => Some(text),
            _ => None,
        }
    }

    /// An integer from 0. Larger ones than `u128` don't count.
    pub fn count(&self) -> Option<u128> {
        let text = self.int()?;
        if text == "-0" { Some(0) } else { text.parse().ok() }
    }

    /// Python's `==` between two decoded values.
    pub fn equals(&self, other: &Node<'_>) -> bool {
        // Python also calls True and 1 equal.
        let number = |node: &Node<'_>| match node {
            Node::Bool(value) => Some(Cow::Borrowed(if *value { "1" } else { "0" })),
            Node::Num(text) => Some(Cow::Owned((*text).to_owned())),
            _ => None,
        };
        match (self, other) {
            (Self::Null, Node::Null) => true,
            (Self::Str(a), Node::Str(b)) => a.same(*b),
            (Self::Arr(a, x), Node::Arr(b, y)) => {
                x == y || a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.equals(b))
            }
            (Self::Obj(a, x), Node::Obj(b, y)) => {
                if x == y {
                    return true;
                }
                if a.len() != b.len() {
                    return false;
                }
                let decode = |key: Raw<'_>| key.text().unwrap_or_default().into_owned();
                let index: HashMap<_, _> = b.iter().map(|(k, v)| (decode(*k), v)).collect();
                a.iter().all(|(k, v)| index.get(&decode(*k)).is_some_and(|other| v.equals(other)))
            }
            _ => match (number(self), number(other)) {
                (Some(a), Some(b)) => same_number(&a, &b),
                _ => false,
            },
        }
    }
}

pub fn is_int(text: &str) -> bool {
    text.bytes().all(|c| c.is_ascii_digit() || c == b'-')
}

/// Python compares an int and a float exactly.
fn same_number(a: &str, b: &str) -> bool {
    let whole = |text: &str| {
        if is_int(text) {
            return Some(if text == "-0" { "0".to_owned() } else { text.to_owned() });
        }
        let value: f64 = text.parse().ok()?;
        // The exact decimal digits, as int(value) gives them.
        (value.is_finite() && value.fract() == 0.0).then(|| format!("{:.0}", value + 0.0))
    };
    match (is_int(a), is_int(b)) {
        (false, false) => a.parse::<f64>().ok() == b.parse::<f64>().ok(),
        _ => whole(a).is_some_and(|x| Some(x) == whole(b)),
    }
}

fn hex4(b: &[u8], at: usize) -> Option<u32> {
    let digits = b.get(at..at + 4)?;
    digits.iter().try_fold(0, |all, c| Some(all << 4 | char::from(*c).to_digit(16)?))
}

/// The character of a checked `\u` escape whose digits start at `at`, and where it ends. A lone
/// surrogate gives its code.
fn unicode_escape(b: &[u8], at: usize) -> Option<(Result<char, u32>, usize)> {
    let code = hex4(b, at)?;
    let end = at + 4;
    if (0xd800..0xdc00).contains(&code)
        && b.get(end..end + 2) == Some(b"\\u")
        && let Some(low) = hex4(b, end + 2).filter(|low| (0xdc00..0xe000).contains(low))
    {
        let c = char::from_u32(0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00))?;
        return Some((Ok(c), end + 6));
    }
    Some((char::from_u32(code).ok_or(code), end))
}

fn unescape(inner: &str) -> Option<String> {
    let b = inner.as_bytes();
    let mut out = String::with_capacity(inner.len());
    let mut from = 0;
    while let Some(at) = memchr::memchr(b'\\', b.get(from..)?).map(|i| from + i) {
        out.push_str(inner.get(from..at)?);
        from = at + 2;
        out.push(match b.get(at + 1)? {
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let (c, end) = unicode_escape(b, from)?;
                from = end;
                c.ok()?
            }
            c => char::from(*c),
        });
    }
    out.push_str(inner.get(from..)?);
    Some(out)
}

/// The deepest nesting, as in `gw-types`.
const MAX_DEPTH: usize = gw_types::MAX_JSON_DEPTH;
/// The longest integer Python reads.
const MAX_DIGITS: usize = 4300;

struct Parser<'a> {
    text: &'a str,
    b: &'a [u8],
    at: usize,
    mode: Mode,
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

    fn slice(&self, from: usize) -> Result<&'a str, Bad> {
        self.text.get(from..self.at).ok_or(Bad::Syntax)
    }

    fn eat(&mut self, c: u8) -> bool {
        let found = self.peek() == Some(c);
        self.at += usize::from(found);
        found
    }

    fn word(&mut self, word: &str) -> bool {
        let found = self.b.get(self.at..).is_some_and(|rest| rest.starts_with(word.as_bytes()));
        self.at += if found { word.len() } else { 0 };
        found
    }

    fn value(&mut self, depth: usize) -> Result<Node<'a>, Bad> {
        let start = self.at;
        match self.peek().ok_or(Bad::Syntax)? {
            b'"' => self.string().map(Node::Str),
            b'{' => self.object(depth),
            b'[' => self.array(depth),
            b't' if self.word("true") => Ok(Node::Bool(true)),
            b'f' if self.word("false") => Ok(Node::Bool(false)),
            b'n' if self.word("null") => Ok(Node::Null),
            b'-' | b'N' | b'I'
                if self.mode == Mode::Python
                    && (self.word("NaN") || self.word("Infinity") || self.word("-Infinity")) =>
            {
                self.slice(start).map(Node::Num)
            }
            b'-' | b'0'..=b'9' => self.number().map(Node::Num),
            _ => Err(Bad::Syntax),
        }
    }

    fn digits(&mut self) -> Result<(), Bad> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        if self.at > start { Ok(()) } else { Err(Bad::Syntax) }
    }

    fn number(&mut self) -> Result<&'a str, Bad> {
        let start = self.at;
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        let whole = self.at;
        if self.eat(b'.') {
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            let _ = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        let text = self.slice(start)?;
        let fits = if self.at == whole {
            text.trim_start_matches('-').len() <= MAX_DIGITS
        } else {
            self.mode == Mode::Python || text.parse().is_ok_and(f64::is_finite)
        };
        if fits { Ok(text) } else { Err(Bad::Syntax) }
    }

    fn string(&mut self) -> Result<Raw<'a>, Bad> {
        self.at += 1;
        let start = self.at;
        if self.mode == Mode::Checked {
            let end = string_end(self.b, start).ok_or(Bad::Syntax)?;
            self.at = end.quote;
            let inner = self.slice(start)?;
            self.at += 1;
            return Ok(Raw { inner, escaped: end.escaped });
        }
        let mut escaped = false;
        loop {
            let rest = self.b.get(self.at..).ok_or(Bad::Syntax)?;
            self.at += memchr2(b'"', b'\\', rest).ok_or(Bad::Syntax)?;
            if self.peek() == Some(b'"') {
                break;
            }
            escaped = true;
            self.at += 2;
            match self.b.get(self.at - 1) {
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => {}
                Some(b'u') => {
                    let (c, end) = unicode_escape(self.b, self.at).ok_or(Bad::Syntax)?;
                    if c.is_err() && self.mode == Mode::Strict {
                        return Err(Bad::Syntax);
                    }
                    self.at = end;
                }
                _ => return Err(Bad::Syntax),
            }
        }
        let inner = self.slice(start)?;
        self.at += 1;
        // No early exit, so that the compiler can use vector instructions.
        if inner.bytes().fold(false, |bad, c| bad | (c < 0x20)) {
            return Err(Bad::Syntax);
        }
        Ok(Raw { inner, escaped })
    }

    fn array(&mut self, depth: usize) -> Result<Node<'a>, Bad> {
        if depth > MAX_DEPTH {
            return Err(Bad::Unusable);
        }
        let start = self.at;
        self.at += 1;
        self.space();
        let mut items = Vec::new();
        if !self.eat(b']') {
            loop {
                self.space();
                items.push(self.value(depth + 1)?);
                self.space();
                if self.eat(b']') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(Bad::Syntax);
                }
            }
        }
        Ok(Node::Arr(items, self.slice(start)?))
    }

    fn object(&mut self, depth: usize) -> Result<Node<'a>, Bad> {
        if depth > MAX_DEPTH {
            return Err(Bad::Unusable);
        }
        let start = self.at;
        self.at += 1;
        self.space();
        let mut members: Vec<(Raw<'a>, Node<'a>)> = Vec::new();
        // Most objects are small. Only large ones need an index of their keys.
        let mut index: HashMap<Cow<'a, str>, usize> = HashMap::new();
        if !self.eat(b'}') {
            loop {
                self.space();
                if self.peek() != Some(b'"') {
                    return Err(Bad::Syntax);
                }
                let key = self.string()?;
                self.space();
                if !self.eat(b':') {
                    return Err(Bad::Syntax);
                }
                self.space();
                let value = self.value(depth + 1)?;
                let check = self.mode != Mode::Checked;
                if check && members.len() == 16 {
                    index = members.iter().enumerate().map(|(i, (k, _))| (name(*k), i)).collect();
                }
                let old = if !check {
                    None
                } else if members.len() < 16 {
                    members.iter().position(|(k, _)| k.same(key))
                } else {
                    index.insert(name(key), members.len())
                };
                match old.and_then(|i| Some((i, members.get_mut(i)?))) {
                    None => members.push((key, value)),
                    Some(_) if self.mode == Mode::Strict => return Err(Bad::Syntax),
                    Some((i, member)) => {
                        member.1 = value;
                        if !index.is_empty() {
                            index.insert(name(key), i);
                        }
                    }
                }
                self.space();
                if self.eat(b'}') {
                    break;
                }
                if !self.eat(b',') {
                    return Err(Bad::Syntax);
                }
            }
        }
        Ok(Node::Obj(members, self.slice(start)?))
    }
}

fn name(key: Raw<'_>) -> Cow<'_, str> {
    key.text().unwrap_or(Cow::Borrowed(key.inner))
}

/// Writes JSON exactly as one of two Python encoders does.
pub struct Writer {
    pub out: String,
    /// `json.dumps(value)`: ASCII, and a space after each comma and colon. Otherwise compact and
    /// with other characters kept.
    pub ascii: bool,
    /// Something could not be written. The text must not be sent.
    pub failed: bool,
}

impl Writer {
    pub fn new(ascii: bool) -> Self {
        Self { out: String::new(), ascii, failed: false }
    }

    /// Fixed JSON, given with the spaces of `json.dumps`.
    pub fn fixed(&mut self, json: &'static str) {
        if self.ascii {
            self.out.push_str(json);
        } else {
            self.out.extend(json.split(' '));
        }
    }

    pub fn text(&mut self, text: &str) {
        self.out.push('"');
        escape(text, self.ascii, &mut self.out);
        self.out.push('"');
    }

    pub fn count(&mut self, value: u128) {
        self.out.push_str(&value.to_string());
    }

    /// Several strings as one.
    pub fn joined<'r>(&mut self, parts: impl IntoIterator<Item = Raw<'r>>) {
        self.out.push('"');
        for part in parts {
            if !part.escaped {
                escape(part.inner, self.ascii, &mut self.out);
            } else if let Some(text) = part.text() {
                escape(&text, self.ascii, &mut self.out);
            } else if self.ascii {
                lone(part.inner, &mut self.out);
            } else {
                self.failed = true;
            }
        }
        self.out.push('"');
    }

    pub fn node(&mut self, node: &Node<'_>) {
        match node {
            Node::Null => self.out.push_str("null"),
            Node::Bool(value) => self.out.push_str(if *value { "true" } else { "false" }),
            Node::Num(text) => match number(text) {
                Some(text) => self.out.push_str(&text),
                None => self.failed = true,
            },
            Node::Str(raw) => self.joined([*raw]),
            Node::Arr(items, _) => {
                self.out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.fixed(", ");
                    }
                    self.node(item);
                }
                self.out.push(']');
            }
            Node::Obj(members, _) => {
                self.out.push('{');
                for (i, (key, item)) in members.iter().enumerate() {
                    if i > 0 {
                        self.fixed(", ");
                    }
                    self.joined([*key]);
                    self.fixed(": ");
                    self.node(item);
                }
                self.out.push('}');
            }
        }
    }
}

/// `json.dumps` of a value, in ASCII. `None` if it holds a number that JSON can't.
pub fn dumps(node: &Node<'_>) -> Option<String> {
    let mut writer = Writer::new(true);
    writer.node(node);
    (!writer.failed).then_some(writer.out)
}

/// A number as Python prints it. `None` if it isn't finite.
pub fn number(text: &str) -> Option<Cow<'_, str>> {
    if is_int(text) {
        return Some(if text == "-0" { "0".into() } else { text.into() });
    }
    Some(gw_types::Number::from_f64(text.parse().ok()?)?.as_str().to_owned().into())
}

/// Append the escaped form of `text`, without quotes.
pub fn escape(text: &str, ascii: bool, out: &mut String) {
    let plain = |c: u8| c >= 0x20 && c != b'"' && c != b'\\' && (!ascii || c < 0x7f);
    let b = text.as_bytes();
    if b.iter().fold(true, |all, c| all & plain(*c)) {
        out.push_str(text);
        return;
    }
    let mut from = 0;
    for (at, c) in text.char_indices() {
        if u8::try_from(c).map_or(!ascii, |c| c >= 0x80 && !ascii || plain(c)) {
            continue;
        }
        out.push_str(text.get(from..at).unwrap_or_default());
        from = at + c.len_utf8();
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            _ => c.encode_utf16(&mut [0; 2]).iter().for_each(|unit| code(u32::from(*unit), out)),
        }
    }
    out.push_str(text.get(from..).unwrap_or_default());
}

fn code(unit: u32, out: &mut String) {
    out.push_str("\\u");
    for shift in [12, 8, 4, 0] {
        out.push(char::from_digit(unit >> shift & 15, 16).unwrap_or('0'));
    }
}

/// ASCII form of a string with a lone surrogate, which only its escape can express.
fn lone(inner: &str, out: &mut String) {
    let b = inner.as_bytes();
    let mut from = 0;
    while let Some(at) = b.get(from..).and_then(|b| memchr::memchr(b'\\', b)).map(|i| from + i) {
        escape(inner.get(from..at).unwrap_or_default(), true, out);
        from = at + 2;
        if b.get(at + 1) == Some(&b'u')
            && let Some((c, end)) = unicode_escape(b, from)
        {
            from = end;
            match c {
                Ok(c) => escape(c.encode_utf8(&mut [0; 4]), true, out),
                Err(unit) => code(unit, out),
            }
        } else if let Some(text) = inner.get(at..from).and_then(unescape) {
            escape(&text, true, out);
        }
    }
    escape(inner.get(from..).unwrap_or_default(), true, out);
}

/// Python's `str(value)`. `None` for a list or an object, whose text no client can want, and for
/// a lone surrogate.
pub fn python_str(node: &Node<'_>) -> Option<String> {
    Some(match node {
        Node::Null => "None".to_owned(),
        Node::Bool(true) => "True".to_owned(),
        Node::Bool(false) => "False".to_owned(),
        Node::Num(text) => number(text)?.into_owned(),
        Node::Str(raw) => raw.text()?.into_owned(),
        Node::Arr(..) | Node::Obj(..) => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gw_types::JsonText;

    /// Texts with every kind of mistake, by changing single bytes of good ones.
    fn texts() -> Vec<String> {
        let good = [
            r#"{"a":[1,-0,2.5e3,1E30,1e308,-1e-400],"b\u0061":{"c":null,"d":true,"e":false},"x":"\ud83d\ude00é\n\/"}"#,
            r#" [ "\ud800", "\udc00\ud800", {"a":1,"\u0061":2}, NaN, -Infinity ] "#,
            r#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":6,"g":7,"h":8,"i":9,"j":0,"k":1,"l":2,"m":3,"n":4,"o":5,"p":6,"q":7,"r":8,"a":9,"r":10}"#,
        ];
        let mut all: Vec<String> = good.map(str::to_owned).to_vec();
        for text in good {
            for (at, c) in text.char_indices() {
                for new in ["", "\"", "\\", "{", "]", ",", "0", "-", ".", "e", "u", " ", "\n"] {
                    all.push(format!("{}{new}{}", &text[..at], &text[at + c.len_utf8()..]));
                }
                all.push(text[..at].to_owned());
            }
        }
        all
    }

    #[test]
    fn strict_accepts_what_gw_types_accepts() {
        let mut accepted = 0;
        for text in texts() {
            let want = JsonText::client(text.clone().into());
            let got = Node::parse(&text, Mode::Strict);
            assert_eq!(got.is_ok(), want.is_ok(), "{text}");
            if let (Ok(got), Ok(want)) = (got, want) {
                accepted += 1;
                for (ascii, style) in
                    [(true, gw_types::PyStyle::Default), (false, gw_types::PyStyle::CompactUnicode)]
                {
                    let mut writer = Writer::new(ascii);
                    writer.node(&got);
                    assert_eq!(writer.out, gw_types::py_dumps(&want.value(), style).unwrap());
                }
            }
        }
        assert!(accepted > 50, "{accepted}");
    }

    #[test]
    fn lone_surrogates_survive_only_in_ascii() {
        let node = Node::parse(r#""\uD83D\/\n\"é\ud83d\ude00x""#, Mode::Python).unwrap();
        assert_eq!(dumps(&node).unwrap(), r#""\ud83d/\n\"\u00e9\ud83d\ude00x""#);
        let mut writer = Writer::new(false);
        writer.node(&node);
        assert!(writer.failed);
    }

    #[test]
    fn python_mode_keeps_the_last_repeated_member() {
        let text = format!(
            "{{{}\"k3\":\"new\",\"k19\":\"new\",\"k3\":\"newer\"}}",
            (0..20).map(|i| format!("\"k{i}\":{i},")).collect::<String>()
        );
        let node = Node::parse(&text, Mode::Python).unwrap();
        assert_eq!(node.members().unwrap().len(), 20);
        assert!(node.at("k3").is("newer") && node.at("k19").is("new"));
        assert!(Node::parse(&text, Mode::Strict).is_err());
    }

    #[test]
    fn equality_is_pythons() {
        let eq = |a, b| {
            let parse = |t| Node::parse(t, Mode::Strict).unwrap();
            parse(a).equals(&parse(b))
        };
        for (a, b) in [
            ("1", "1.0"),
            ("true", "1"),
            ("0", "-0.0"),
            ("10000000000000000000000", "1e22"),
            (r#"{"a":1,"b":[2]}"#, r#"{ "b":[2.0],"\u0061":1}"#),
        ] {
            assert!(eq(a, b), "{a} {b}");
        }
        for (a, b) in [
            ("9007199254740993", "9007199254740992.0"),
            ("null", "0"),
            ("[]", "{}"),
            ("\"1\"", "1"),
            ("0.5", "0"),
            (r#"{"a":1}"#, r#"{"b":1}"#),
        ] {
            assert!(!eq(a, b), "{a} {b}");
        }
    }

    #[test]
    fn depth_is_bounded() {
        let nest = |n| "[".repeat(n) + &"]".repeat(n);
        assert!(Node::parse(&nest(512), Mode::Strict).is_ok());
        assert_eq!(Node::parse(&nest(513), Mode::Python).unwrap_err(), Bad::Unusable);
    }
}
