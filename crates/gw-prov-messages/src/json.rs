//! JSON as Python reads it: one checking pass that yields a tree of spans.
//!
//! Nothing is decoded or copied until someone asks. The parser accepts what `json.loads`
//! accepts, notes what the strict readers refuse, and reports errors in Python's words, because
//! the client sees them. Text need not be UTF-8: [`strict`] checks that, and the alias rewrite
//! must work without it.

use crate::closing::closing_quote;
use gw_types::Value;
use std::borrow::Cow;
use std::collections::HashMap;

/// As for client JSON.
const MAX_DEPTH: usize = gw_types::MAX_JSON_DEPTH;
/// Python refuses to convert longer integers.
const MAX_INT_DIGITS: usize = 4300;

/// One value and where it was written.
#[derive(Debug)]
pub(crate) struct Node<'a> {
    /// The exact source.
    pub raw: &'a [u8],
    /// Offset of `raw` in the text.
    pub at: usize,
    pub kind: Kind<'a>,
}

#[derive(Debug)]
pub(crate) enum Kind<'a> {
    Null,
    Bool(bool),
    Int,
    Float,
    Text { escaped: bool },
    Array(Vec<Node<'a>>),
    Object(Vec<Member<'a>>),
}

#[derive(Debug)]
pub(crate) struct Member<'a> {
    pub name: Cow<'a, [u8]>,
    /// With its quotes.
    pub raw_name: &'a [u8],
    pub value: Node<'a>,
}

/// A text that `json.loads` accepts.
#[derive(Debug)]
pub(crate) struct Parsed<'a> {
    pub root: Node<'a>,
    /// Some object repeated a name. The last value won.
    pub repeated: bool,
    /// It holds NaN, an infinity or an unpaired surrogate escape, which cannot be written again.
    pub odd: bool,
}

/// Why `json.loads` refuses a text.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Problem {
    At(usize, &'static str),
    LongInteger(usize),
    /// Deeper than any parser of the gateway goes.
    Deep,
}

impl Problem {
    /// `str()` of Python's exception. `text` is what was parsed.
    pub fn message(self, text: &[u8]) -> String {
        match self {
            Self::Deep => "nested too deeply".into(),
            Self::LongInteger(digits) => format!(
                "Exceeds the limit ({MAX_INT_DIGITS} digits) for integer string conversion: value \
                 has {digits} digits; use sys.set_int_max_str_digits() to increase the limit"
            ),
            Self::At(at, what) => {
                let before = text.get(..at).unwrap_or(text);
                // Python counts characters.
                let chars = |b: &[u8]| b.iter().filter(|c| **c & 0xc0 != 0x80).count();
                let lines = memchr::memchr_iter(b'\n', before).count();
                let line = memchr::memrchr(b'\n', before).map_or(before, |i| &before[i + 1..]);
                let (row, column, at) = (lines + 1, chars(line) + 1, chars(before));
                format!("{what}: line {row} column {column} (char {at})")
            }
        }
    }
}

/// Parse a complete text.
pub(crate) fn parse(text: &[u8]) -> Result<Parsed<'_>, Problem> {
    read(Parser { b: text, at: 0, checked: false, repeated: false, odd: false })
}

fn read(mut parser: Parser<'_>) -> Result<Parsed<'_>, Problem> {
    parser.space();
    let root = parser.value(1)?;
    parser.space();
    if parser.at < parser.b.len() {
        return Err(Problem::At(parser.at, "Extra data"));
    }
    Ok(Parsed { root, repeated: parser.repeated, odd: parser.odd })
}

/// Python's `strict_json`: UTF-8, no repeated name, nothing that cannot be written again.
pub(crate) fn strict(text: &[u8]) -> Option<Node<'_>> {
    std::str::from_utf8(text).ok()?;
    parse(text).ok().filter(|p| !p.repeated && !p.odd).map(|p| p.root)
}

/// The tree of a client's body. It is UTF-8 and strict already.
pub(crate) fn client(text: &gw_types::JsonText) -> Option<Node<'_>> {
    let b = text.bytes();
    read(Parser { b, at: 0, checked: true, repeated: false, odd: false }).ok().map(|p| p.root)
}

struct Parser<'a> {
    b: &'a [u8],
    at: usize,
    /// It is strict JSON, so a string only has to be passed over.
    checked: bool,
    repeated: bool,
    odd: bool,
}

/// Index of the first quote, backslash or control byte at or after `at`.
#[inline]
fn special(b: &[u8], mut at: usize) -> usize {
    let stop = |c: u8| (c == b'"') | (c == b'\\') | (c < 0x20);
    while let Some(block) = b.get(at..).and_then(|rest| rest.first_chunk::<16>()) {
        if block.iter().fold(false, |hit, &c| hit | stop(c)) {
            break;
        }
        at += 16;
    }
    while b.get(at).is_some_and(|&c| !stop(c)) {
        at += 1;
    }
    at
}

fn hex4(b: &[u8]) -> Option<u32> {
    b.get(..4)?.iter().try_fold(0, |n, c| Some(n << 4 | char::from(*c).to_digit(16)?))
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

    fn fail<T>(&self, what: &'static str) -> Result<T, Problem> {
        Err(Problem::At(self.at, what))
    }

    fn value(&mut self, depth: usize) -> Result<Node<'a>, Problem> {
        let at = self.at;
        let kind = match self.peek() {
            Some(b'{') => self.object(depth)?,
            Some(b'[') => self.array(depth)?,
            Some(b'"') => Kind::Text { escaped: self.string()? },
            Some(b't') => self.word("true", Kind::Bool(true))?,
            Some(b'f') => self.word("false", Kind::Bool(false))?,
            Some(b'n') => self.word("null", Kind::Null)?,
            Some(b'N') => self.not_finite("NaN")?,
            Some(b'I') => self.not_finite("Infinity")?,
            Some(b'-') if self.b.get(at + 1) == Some(&b'I') => self.not_finite("-Infinity")?,
            _ => self.number()?,
        };
        Ok(Node { raw: &self.b[at..self.at], at, kind })
    }

    fn word(&mut self, word: &str, kind: Kind<'a>) -> Result<Kind<'a>, Problem> {
        if !self.b[self.at..].starts_with(word.as_bytes()) {
            return self.fail("Expecting value");
        }
        self.at += word.len();
        Ok(kind)
    }

    fn not_finite(&mut self, word: &str) -> Result<Kind<'a>, Problem> {
        let kind = self.word(word, Kind::Float)?;
        self.odd = true;
        Ok(kind)
    }

    fn digits(&mut self) -> usize {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        self.at - start
    }

    fn number(&mut self) -> Result<Kind<'a>, Problem> {
        let start = self.at;
        self.at += usize::from(self.peek() == Some(b'-'));
        let digits = if self.peek() == Some(b'0') {
            self.at += 1;
            1
        } else {
            self.digits()
        };
        if digits == 0 {
            return Err(Problem::At(start, "Expecting value"));
        }
        let whole = self.at;
        // A dot or an exponent without digits is not part of the number.
        let digit = |at: usize| self.b.get(at).is_some_and(u8::is_ascii_digit);
        let (point, mut exponent) = (self.peek() == Some(b'.') && digit(self.at + 1), None);
        if point {
            self.at += 1;
            self.digits();
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(self.b.get(self.at + 1), Some(b'+' | b'-')));
            let at = self.at + 1 + sign;
            exponent = self.b.get(at).filter(|c| c.is_ascii_digit()).map(|_| at);
        }
        if let Some(at) = exponent {
            self.at = at;
            self.digits();
        }
        if self.at == whole {
            return if digits > MAX_INT_DIGITS {
                Err(Problem::LongInteger(digits))
            } else {
                Ok(Kind::Int)
            };
        }
        if exponent.is_some() || digits > 300 {
            let text = std::str::from_utf8(&self.b[start..self.at]).unwrap_or_default();
            self.odd |= text.parse::<f64>().is_ok_and(f64::is_infinite);
        }
        Ok(Kind::Float)
    }

    /// Whether the string holds an escape.
    fn string(&mut self) -> Result<bool, Problem> {
        let start = self.at;
        if self.checked
            && let Some(end) = closing_quote(self.b, start + 1)
        {
            self.at = end + 1;
            return Ok(memchr::memchr(b'\\', &self.b[start..end]).is_some());
        }
        let open = Err(Problem::At(start, "Unterminated string starting at"));
        self.at += 1;
        let mut escaped = false;
        loop {
            self.at = special(self.b, self.at);
            match self.peek() {
                None => return open,
                Some(b'"') => {
                    self.at += 1;
                    return Ok(escaped);
                }
                Some(b'\\') => {}
                Some(_) => return self.fail("Invalid control character at"),
            }
            escaped = true;
            match self.b.get(self.at + 1) {
                None => return open,
                Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => self.at += 2,
                Some(b'u') => self.unicode()?,
                Some(_) => return self.fail("Invalid \\escape"),
            }
        }
    }

    fn unicode(&mut self) -> Result<(), Problem> {
        let wrong = |at| Err(Problem::At(at, "Invalid \\uXXXX escape"));
        // Python also wants something after the digits.
        let code = |at: usize| {
            self.b.get(at + 5).and_then(|_| hex4(self.b.get(at + 1..).unwrap_or_default()))
        };
        let u = self.at + 1;
        let Some(first) = code(u) else { return wrong(u) };
        self.at += 6;
        if (0xd800..0xdc00).contains(&first)
            && self.b.get(self.at..self.at + 2) == Some(b"\\u")
            && self.b.len() > self.at + 6
        {
            let Some(second) = code(self.at + 1) else { return wrong(self.at + 1) };
            if (0xdc00..0xe000).contains(&second) {
                self.at += 6;
                return Ok(());
            }
        }
        self.odd |= (0xd800..0xe000).contains(&first);
        Ok(())
    }

    fn array(&mut self, depth: usize) -> Result<Kind<'a>, Problem> {
        if depth > MAX_DEPTH {
            return Err(Problem::Deep);
        }
        self.at += 1;
        self.space();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Ok(Kind::Array(items));
        }
        loop {
            items.push(self.value(depth + 1)?);
            self.space();
            match self.peek() {
                Some(b']') => break,
                Some(b',') => self.at += 1,
                _ => return self.fail("Expecting ',' delimiter"),
            }
            self.space();
        }
        self.at += 1;
        Ok(Kind::Array(items))
    }

    fn object(&mut self, depth: usize) -> Result<Kind<'a>, Problem> {
        if depth > MAX_DEPTH {
            return Err(Problem::Deep);
        }
        self.at += 1;
        self.space();
        let mut members: Vec<Member<'a>> = Vec::new();
        // Only a large object needs an index to find a repeated name.
        let mut index: Option<HashMap<Cow<'a, [u8]>, usize>> = None;
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Ok(Kind::Object(members));
        }
        loop {
            if self.peek() != Some(b'"') {
                return self.fail("Expecting property name enclosed in double quotes");
            }
            let start = self.at;
            let escaped = self.string()?;
            let raw_name = &self.b[start..self.at];
            let name = decode(raw_name, escaped);
            self.space();
            if self.peek() != Some(b':') {
                return self.fail("Expecting ':' delimiter");
            }
            self.at += 1;
            self.space();
            let value = self.value(depth + 1)?;
            if members.len() == 24 && index.is_none() {
                index =
                    Some(members.iter().enumerate().map(|(i, m)| (m.name.clone(), i)).collect());
            }
            let old = match &index {
                Some(index) => index.get(&name).copied(),
                None => members.iter().position(|m| m.name == name),
            };
            match old.and_then(|i| members.get_mut(i)) {
                Some(member) => {
                    self.repeated = true;
                    member.value = value;
                }
                None => {
                    if let Some(index) = &mut index {
                        index.insert(name.clone(), members.len());
                    }
                    members.push(Member { name, raw_name, value });
                }
            }
            self.space();
            match self.peek() {
                Some(b'}') => break,
                Some(b',') => self.at += 1,
                _ => return self.fail("Expecting ',' delimiter"),
            }
            self.space();
        }
        self.at += 1;
        Ok(Kind::Object(members))
    }
}

/// The text of a checked string with its quotes. An unpaired surrogate becomes the three bytes
/// that UTF-8 would use for it.
fn decode(raw: &[u8], escaped: bool) -> Cow<'_, [u8]> {
    let inner = raw.get(1..raw.len().saturating_sub(1)).unwrap_or_default();
    if !escaped {
        return Cow::Borrowed(inner);
    }
    let mut out = Vec::with_capacity(inner.len());
    let mut rest = inner;
    while let Some(at) = memchr::memchr(b'\\', rest) {
        out.extend_from_slice(&rest[..at]);
        let kind = rest.get(at + 1).copied().unwrap_or_default();
        rest = rest.get(at + 2..).unwrap_or_default();
        match kind {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'u' => {
                let mut code = hex4(rest).unwrap_or_default();
                rest = rest.get(4..).unwrap_or_default();
                if (0xd800..0xdc00).contains(&code)
                    && let Some(next) = rest.strip_prefix(b"\\u")
                    && let Some(low @ 0xdc00..0xe000) = hex4(next)
                {
                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                    rest = next.get(4..).unwrap_or_default();
                }
                match char::from_u32(code) {
                    Some(c) => out.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
                    None => out.extend([
                        0xe0 | (code >> 12) as u8,
                        0x80 | (code >> 6 & 0x3f) as u8,
                        0x80 | (code & 0x3f) as u8,
                    ]),
                }
            }
            other => out.push(other),
        }
    }
    out.extend_from_slice(rest);
    Cow::Owned(out)
}

impl<'a> Node<'a> {
    pub fn object(&self) -> Option<&[Member<'a>]> {
        if let Kind::Object(members) = &self.kind { Some(members) } else { None }
    }

    pub fn array(&self) -> Option<&[Node<'a>]> {
        if let Kind::Array(items) = &self.kind { Some(items) } else { None }
    }

    /// `dict.get`. Also `None` for anything that isn't an object.
    pub fn get(&self, name: &str) -> Option<&Node<'a>> {
        self.object()?.iter().find(|m| *m.name == *name.as_bytes()).map(|m| &m.value)
    }

    /// `dict.get`, with an explicit null read as absent.
    pub fn some(&self, name: &str) -> Option<&Node<'a>> {
        self.get(name).filter(|value| !matches!(value.kind, Kind::Null))
    }

    /// The decoded text of a string.
    pub fn text(&self) -> Option<Cow<'a, [u8]>> {
        if let Kind::Text { escaped } = self.kind { Some(decode(self.raw, escaped)) } else { None }
    }

    /// The decoded text of a string in a strict tree.
    pub fn string(&self) -> Option<Cow<'a, str>> {
        match self.text()? {
            Cow::Borrowed(text) => std::str::from_utf8(text).ok().map(Cow::Borrowed),
            Cow::Owned(text) => String::from_utf8(text).ok().map(Cow::Owned),
        }
    }

    /// The source between the quotes of a string.
    pub fn inner(&self) -> &'a [u8] {
        self.raw.get(1..self.raw.len().saturating_sub(1)).unwrap_or_default()
    }

    pub fn is_text(&self) -> bool {
        matches!(self.kind, Kind::Text { .. })
    }

    pub fn is(&self, text: &str) -> bool {
        match self.kind {
            Kind::Text { escaped: false } => self.inner() == text.as_bytes(),
            Kind::Text { escaped: true } => self.text().is_some_and(|t| *t == *text.as_bytes()),
            _ => false,
        }
    }

    /// One of `names`, if this is such a string.
    pub fn one_of(&self, names: &[&'static str]) -> Option<&'static str> {
        names.iter().find(|name| self.is(name)).copied()
    }

    /// `type(x) is int`, from 0 to `u64::MAX`.
    pub fn count(&self) -> Option<u64> {
        let text = std::str::from_utf8(self.raw).ok().filter(|_| matches!(self.kind, Kind::Int))?;
        if text == "-0" { Some(0) } else { text.parse().ok() }
    }

    /// Any number.
    pub fn number(&self) -> Option<f64> {
        let number = matches!(self.kind, Kind::Int | Kind::Float);
        std::str::from_utf8(self.raw).ok().filter(|_| number)?.parse().ok()
    }

    /// `bool(x)`
    pub fn truthy(&self) -> bool {
        match &self.kind {
            Kind::Null => false,
            Kind::Bool(value) => *value,
            Kind::Int | Kind::Float => self.number() != Some(0.0),
            Kind::Text { .. } => self.raw.len() > 2,
            Kind::Array(items) => !items.is_empty(),
            Kind::Object(members) => !members.is_empty(),
        }
    }

    /// Whether every member of this object is one of `names`. False for anything else.
    pub fn only(&self, names: &[&str]) -> bool {
        self.object().is_some_and(|members| {
            members.iter().all(|m| names.iter().any(|name| *m.name == *name.as_bytes()))
        })
    }

    /// Whether this object has exactly these members.
    pub fn exactly(&self, names: &[&str]) -> bool {
        self.only(names) && self.object().is_some_and(|members| members.len() == names.len())
    }

    /// A tree with copies of all texts. `drop` leaves a member out of the copy.
    pub fn value(&self, drop: &dyn Fn(&Node<'_>, &[u8]) -> bool) -> Value {
        match &self.kind {
            Kind::Null => Value::Null,
            Kind::Bool(value) => Value::Bool(*value),
            Kind::Int | Kind::Float => std::str::from_utf8(self.raw)
                .ok()
                .and_then(gw_types::Number::new)
                .map_or(Value::Null, Value::Number),
            Kind::Text { .. } => {
                self.string().map_or(Value::Null, |text| Value::String(text.into_owned()))
            }
            Kind::Array(items) => Value::Array(items.iter().map(|item| item.value(drop)).collect()),
            Kind::Object(members) => {
                let kept = members.iter().filter(|m| !drop(self, &m.name));
                let name = |m: &Member<'_>| String::from_utf8_lossy(&m.name).into_owned();
                Value::Object(kept.map(|m| (name(m), m.value.value(drop))).collect())
            }
        }
    }

    /// Write the value without spaces and with each name once.
    pub fn write(&self, out: &mut Vec<u8>) {
        match &self.kind {
            Kind::Array(items) => {
                out.push(b'[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    item.write(out);
                }
                out.push(b']');
            }
            Kind::Object(members) => {
                out.push(b'{');
                for (i, member) in members.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    out.extend_from_slice(member.raw_name);
                    out.push(b':');
                    member.value.write(out);
                }
                out.push(b'}');
            }
            _ => out.extend_from_slice(self.raw),
        }
    }
}

/// Copy checked JSON without the space between its tokens. A cut between two tokens is fine.
pub(crate) fn compact(raw: &[u8], out: &mut Vec<u8>) {
    let (mut from, mut at) = (0, 0);
    while let Some(c) = raw.get(at) {
        match c {
            b'"' => {
                at = special(raw, at + 1);
                while raw.get(at).is_some_and(|c| *c != b'"') {
                    at = special(raw, at + if raw[at] == b'\\' { 2 } else { 1 });
                }
                at += 1;
            }
            b' ' | b'\n' | b'\r' | b'\t' => {
                out.extend_from_slice(&raw[from..at]);
                at += 1;
                from = at;
            }
            _ => at += 1,
        }
    }
    out.extend_from_slice(raw.get(from..).unwrap_or_default());
}

/// A JSON string as `json.dumps(ensure_ascii=False)` writes it.
pub(crate) fn quoted(text: &str) -> Vec<u8> {
    let value = Value::from(text);
    // Only depth and numbers can make this fail.
    gw_types::py_dumps(&value, gw_types::PyStyle::CompactUnicode).unwrap_or_default().into_bytes()
}

/// `not text.strip()`. Python also strips the four ASCII separators.
pub(crate) fn blank(text: &str) -> bool {
    text.chars().all(is_space)
}

/// `str.isspace` for one character.
pub(crate) fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    #[test]
    fn errors_read_like_python() {
        for (text, want) in [
            ("", "Expecting value: line 1 column 1 (char 0)"),
            ("[1,\n é", "Expecting value: line 2 column 2 (char 5)"),
            ("{\"é\" 1}", "Expecting ':' delimiter: line 1 column 6 (char 5)"),
            ("{,}", "Expecting property name enclosed in double quotes: line 1 column 2 (char 1)"),
            ("[1 2]", "Expecting ',' delimiter: line 1 column 4 (char 3)"),
            ("\"ab", "Unterminated string starting at: line 1 column 1 (char 0)"),
            ("\"a\\x\"", "Invalid \\escape: line 1 column 3 (char 2)"),
            ("\"\\u12\"", "Invalid \\uXXXX escape: line 1 column 3 (char 2)"),
            ("1.x", "Extra data: line 1 column 2 (char 1)"),
            ("-", "Expecting value: line 1 column 1 (char 0)"),
        ] {
            assert_eq!(
                parse(text.as_bytes()).unwrap_err().message(text.as_bytes()),
                want,
                "{text}"
            );
        }
    }

    #[test]
    fn oddities_are_noted() {
        let odd = |text: &str| parse(text.as_bytes()).unwrap().odd;
        for text in ["NaN", "[-Infinity]", "1e999", r#""\ud800""#, r#""\udc00\ud800""#] {
            assert!(odd(text), "{text}");
        }
        for text in ["1e308", r#""\ud83d\ude00""#, "0.5"] {
            assert!(!odd(text), "{text}");
        }
        assert!(parse(br#"{"a":1,"\u0061":2}"#).unwrap().repeated);
        assert!(strict(b"{\"a\":\"\xff\"}").is_none());
    }

    #[test]
    fn depth_is_bounded() {
        let nest = |n: usize| "[".repeat(n) + &"]".repeat(n);
        assert!(strict(nest(MAX_DEPTH).as_bytes()).is_some());
        assert_eq!(parse(nest(MAX_DEPTH + 1).as_bytes()).unwrap_err(), Problem::Deep);
        assert_eq!(parse(nest(1_000_000).as_bytes()).unwrap_err(), Problem::Deep);
    }

    #[test]
    fn compact_and_write_agree() {
        let text = br#" { "a b" : [ 1 , "x \" \\" , { } ] , "c":"\u0020" } "#;
        let (mut a, mut b) = (Vec::new(), Vec::new());
        compact(text, &mut a);
        parse(text).unwrap().root.write(&mut b);
        assert_eq!(a, br#"{"a b":[1,"x \" \\",{}],"c":"\u0020"}"#);
        assert_eq!(a, b);
    }
}
