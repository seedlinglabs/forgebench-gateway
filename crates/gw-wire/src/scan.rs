//! One validating pass over provider JSON that builds only the members someone asked for.
//!
//! It accepts what Python's `json.loads` accepts: NaN and infinities, unpaired surrogates
//! (read as U+FFFD), repeated keys (the last one wins), any nesting. Bytes that are not UTF-8
//! count as U+FFFD, like `bytes.decode(errors="replace")`.

use gw_types::{Number, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;

/// Python refuses to convert longer integers.
const MAX_INT_DIGITS: usize = 4300;
/// Containers below this level of a [`Want::All`] value are checked but replaced by `false`.
const MAX_TREE: u32 = 512;

/// What to build from a value. Everything is validated in any case.
pub(crate) enum Want {
    /// The complete value.
    All,
    /// Scalars. A container becomes a [`stub`](Scan::stub).
    Leaf,
    /// `null`, the truth value, or an object or array that is empty exactly if the original is.
    Stub,
    /// These members of an object. If it has others, one member named `""` stands for them.
    Of(&'static [(&'static str, Want)]),
    /// The same for each element of an array.
    Each(&'static Want),
}

/// `None` if `text` is not exactly one JSON value.
pub(crate) fn project(text: &[u8], want: &Want) -> Option<Value> {
    let mut scan = Scan { b: text, at: 0 };
    scan.space();
    let value = scan.build(want, 0)?;
    scan.space();
    (scan.at == text.len()).then_some(value)
}

struct Scan<'a> {
    b: &'a [u8],
    at: usize,
}

struct Text {
    range: Range<usize>,
    escaped: bool,
}

/// Index of the first quote, backslash or control byte at or after `at`.
#[inline]
fn special(b: &[u8], mut at: usize) -> usize {
    let stop = |c: u8| (c == b'"') | (c == b'\\') | (c < 0x20);
    // The compiler turns the inner fold into one vector comparison.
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

/// The kinds of the open containers, 64 to a word.
#[derive(Default)]
struct Open {
    top: u64,
    depth: usize,
    below: Vec<u64>,
}

impl Open {
    fn push(&mut self, object: bool) {
        if self.depth > 0 && self.depth.is_multiple_of(64) {
            self.below.push(self.top);
        }
        self.top = self.top << 1 | u64::from(object);
        self.depth += 1;
    }

    fn pop(&mut self) {
        self.depth -= 1;
        self.top >>= 1;
        if self.depth > 0 && self.depth.is_multiple_of(64) {
            self.top = self.below.pop().unwrap_or_default();
        }
    }

    fn object(&self) -> bool {
        self.top & 1 == 1
    }
}

impl<'a> Scan<'a> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        let hit = self.peek() == Some(c);
        self.at += usize::from(hit);
        hit
    }

    fn string(&mut self) -> Option<Text> {
        if !self.eat(b'"') {
            return None;
        }
        let (start, mut escaped) = (self.at, false);
        loop {
            self.at = special(self.b, self.at);
            match self.b.get(self.at..)? {
                [b'"', ..] => {
                    self.at += 1;
                    return Some(Text { range: start..self.at - 1, escaped });
                }
                [b'\\', b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't', ..] => self.at += 2,
                [b'\\', b'u', hex @ ..] => {
                    if !hex.get(..4)?.iter().all(u8::is_ascii_hexdigit) {
                        return None;
                    }
                    self.at += 6;
                }
                _ => return None,
            }
            escaped = true;
        }
    }

    fn decode(&self, text: &Text) -> Cow<'a, str> {
        let raw = self.b.get(text.range.clone()).unwrap_or_default();
        if !text.escaped {
            return String::from_utf8_lossy(raw);
        }
        let mut out = String::with_capacity(raw.len());
        let mut rest = raw;
        while let Some(at) = memchr::memchr(b'\\', rest) {
            out.push_str(&String::from_utf8_lossy(&rest[..at]));
            // `string` has checked that every escape is complete.
            let kind = rest.get(at + 1).copied().unwrap_or_default();
            rest = rest.get(at + 2..).unwrap_or_default();
            out.push(match kind {
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let mut code = hex4(rest);
                    rest = rest.get(4..).unwrap_or_default();
                    if (0xd800..0xdc00).contains(&code)
                        && let Some(next) = rest.strip_prefix(b"\\u")
                        && let low @ 0xdc00..0xe000 = hex4(next)
                    {
                        code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                        rest = next.get(4..).unwrap_or_default();
                    }
                    char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER)
                }
                other => char::from(other),
            });
        }
        out.push_str(&String::from_utf8_lossy(rest));
        Cow::Owned(out)
    }

    fn digits(&mut self) -> Option<usize> {
        let start = self.at;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.at += 1;
        }
        (self.at > start).then_some(self.at - start)
    }

    fn number(&mut self) -> Option<&'a str> {
        let start = self.at;
        self.eat(b'-');
        let digits = if self.eat(b'0') { 1 } else { self.digits()? };
        let mut int = true;
        if self.eat(b'.') {
            int = false;
            self.digits()?;
        }
        if self.eat(b'e') || self.eat(b'E') {
            int = false;
            let _signed = self.eat(b'+') || self.eat(b'-');
            self.digits()?;
        }
        if int && digits > MAX_INT_DIGITS {
            return None;
        }
        std::str::from_utf8(self.b.get(start..self.at)?).ok()
    }

    fn word(&mut self, word: &str) -> Option<()> {
        self.b.get(self.at..)?.starts_with(word.as_bytes()).then(|| self.at += word.len())
    }

    /// Any value that is not a container. Strings are built only if `keep` is set.
    fn scalar(&mut self, keep: bool) -> Option<Value> {
        // A number without a finite double. Stand in something that is true and that no
        // check for a count or a text accepts.
        let odd = || Value::Array(vec![Value::Null]);
        Some(match self.peek()? {
            b'"' => {
                let text = self.string()?;
                if keep {
                    Value::String(self.decode(&text).into_owned())
                } else {
                    Value::Bool(!text.range.is_empty())
                }
            }
            b't' => self.word("true").map(|()| Value::Bool(true))?,
            b'f' => self.word("false").map(|()| Value::Bool(false))?,
            b'n' => self.word("null").map(|()| Value::Null)?,
            b'N' => self.word("NaN").map(|()| odd())?,
            b'I' => self.word("Infinity").map(|()| odd())?,
            b'-' if self.b.get(self.at + 1) == Some(&b'I') => {
                self.word("-Infinity").map(|()| odd())?
            }
            _ => {
                let text = self.number()?;
                if keep {
                    Number::new(text).map_or_else(odd, Value::Number)
                } else {
                    // Only the digits before an exponent can make it zero, or underflow.
                    Value::Bool(text.parse() != Ok(0.0))
                }
            }
        })
    }

    fn check_scalar(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => self.string().map(drop),
            b'0'..=b'9' => self.number().map(drop),
            _ => self.scalar(false).map(drop),
        }
    }

    fn key(&mut self) -> Option<Text> {
        let key = self.string()?;
        self.space();
        if !self.eat(b':') {
            return None;
        }
        self.space();
        Some(key)
    }

    fn at_container(&self) -> bool {
        matches!(self.peek(), Some(b'{' | b'['))
    }

    /// Check one value of any depth without recursion.
    fn skip(&mut self) -> Option<()> {
        if !self.at_container() {
            return self.check_scalar();
        }
        let mut open = Open::default();
        'open: loop {
            open.push(self.peek() == Some(b'{'));
            self.at += 1;
            self.space();
            if self.eat(if open.object() { b'}' } else { b']' }) {
                open.pop();
            } else {
                if open.object() {
                    self.key()?;
                }
                if self.at_container() {
                    continue 'open;
                }
                self.check_scalar()?;
            }
            while open.depth > 0 {
                self.space();
                if self.eat(b',') {
                    self.space();
                    if open.object() {
                        self.key()?;
                    }
                    if self.at_container() {
                        continue 'open;
                    }
                    self.check_scalar()?;
                } else if self.eat(if open.object() { b'}' } else { b']' }) {
                    open.pop();
                } else {
                    return None;
                }
            }
            return Some(());
        }
    }

    fn stub(&mut self) -> Option<Value> {
        if !self.at_container() {
            return self.scalar(false);
        }
        let start = self.at;
        self.skip()?;
        let inside = self.b.get(start + 1..self.at - 1)?;
        let empty = inside.iter().all(|c| matches!(c, b' ' | b'\n' | b'\r' | b'\t'));
        Some(if self.b.get(start) == Some(&b'{') {
            Value::Object(if empty { Vec::new() } else { vec![(String::new(), Value::Null)] })
        } else {
            Value::Array(if empty { Vec::new() } else { vec![Value::Null] })
        })
    }

    fn build(&mut self, want: &Want, depth: u32) -> Option<Value> {
        match (self.peek()?, want) {
            (b'{' | b'[', Want::All) if depth >= MAX_TREE => {
                self.skip().map(|()| Value::Bool(false))
            }
            (b'{', Want::All) => self.object(depth),
            (b'{', Want::Of(names)) => self.members(names, depth),
            (b'[', Want::All) => self.array(&Want::All, depth),
            (b'[', Want::Each(want)) => self.array(want, depth),
            (b'{' | b'[', _) | (_, Want::Stub) => self.stub(),
            _ => self.scalar(true),
        }
    }

    /// Visit the members of an object. `each` must consume the value.
    fn each_member(
        &mut self,
        mut each: impl FnMut(&mut Self, Cow<'a, str>) -> Option<()>,
    ) -> Option<()> {
        self.at += 1;
        self.space();
        if self.eat(b'}') {
            return Some(());
        }
        loop {
            let key = self.key()?;
            let key = self.decode(&key);
            each(self, key)?;
            self.space();
            if self.eat(b'}') {
                return Some(());
            }
            if !self.eat(b',') {
                return None;
            }
            self.space();
        }
    }

    fn object(&mut self, depth: u32) -> Option<Value> {
        let mut members: Vec<(String, Value)> = Vec::new();
        // Only a large object needs an index to find its repeated keys.
        let mut index: Option<HashMap<String, usize>> = None;
        self.each_member(|scan, key| {
            let value = scan.build(&Want::All, depth + 1)?;
            if members.len() == 32 && index.is_none() {
                index = Some(members.iter().enumerate().map(|(i, m)| (m.0.clone(), i)).collect());
            }
            let old = match &index {
                Some(index) => index.get(&*key).copied(),
                None => members.iter().position(|(name, _)| *name == key),
            };
            match old.and_then(|at| members.get_mut(at)) {
                Some(member) => member.1 = value,
                None => {
                    if let Some(index) = &mut index {
                        index.insert(key.clone().into_owned(), members.len());
                    }
                    members.push((key.into_owned(), value));
                }
            }
            Some(())
        })?;
        Some(Value::Object(members))
    }

    fn members(&mut self, names: &'static [(&'static str, Want)], depth: u32) -> Option<Value> {
        let mut out = Value::Object(Vec::new());
        self.each_member(|scan, key| {
            match names.iter().find(|(name, _)| *name == key) {
                Some((name, want)) => {
                    let value = scan.build(want, depth + 1)?;
                    out.set(name, value);
                }
                None => {
                    scan.skip()?;
                    out.set("", Value::Null);
                }
            }
            Some(())
        })?;
        Some(out)
    }

    fn array(&mut self, want: &Want, depth: u32) -> Option<Value> {
        self.at += 1;
        self.space();
        let mut out = Vec::new();
        if self.eat(b']') {
            return Some(Value::Array(out));
        }
        loop {
            out.push(self.build(want, depth + 1)?);
            self.space();
            if self.eat(b']') {
                return Some(Value::Array(out));
            }
            if !self.eat(b',') {
                return None;
            }
            self.space();
        }
    }
}

fn hex4(b: &[u8]) -> u32 {
    let digit = |c: &u8| char::from(*c).to_digit(16).unwrap_or_default();
    b.iter().take(4).fold(0, |n, c| n << 4 | digit(c))
}

/// Python's `bool(value)`.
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

/// A value that is present and not `null`.
pub(crate) fn some(value: Option<&Value>) -> Option<&Value> {
    value.filter(|v| !v.is_null())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(text: &str) -> Option<Value> {
        project(text.as_bytes(), &Want::All)
    }

    #[test]
    fn deep_nesting_uses_no_stack() {
        for n in [1, 63, 64, 65, 128, 129, 1_000_000] {
            let text = format!("{}1{}", "[{\"a\":".repeat(n), "}]".repeat(n));
            assert!(project(text.as_bytes(), &Want::Stub).is_some(), "{n}");
            assert!(project(&text.as_bytes()[..text.len() - 1], &Want::Stub).is_none());
            assert!(all(&text).is_some());
            let wrong = text.replacen("1}]", "1]]", 1);
            assert!(project(wrong.as_bytes(), &Want::Stub).is_none());
        }
    }

    #[test]
    fn projections_keep_what_was_asked() {
        const WANT: Want = Want::Of(&[("a", Want::Leaf), ("b", Want::Stub), ("c", Want::All)]);
        let get = |text: &str| project(text.as_bytes(), &WANT);
        let value = get(r#"{"b":[1],"a":1,"\u0061":2,"c":{"x":[1e2]},"z":0}"#).unwrap();
        assert_eq!(value.get("a").unwrap().as_u64(), Some(2));
        assert_eq!(value.get("b"), Some(&Value::Array(vec![Value::Null])));
        assert_eq!(value.get("c"), all(r#"{"x":[1e2]}"#).as_ref());
        assert!(value.get("").is_some());
        assert_eq!(get("{ }"), Some(Value::Object(vec![])));
        assert_eq!(get(r#"{"b":[ ]}"#).unwrap().get("b"), Some(&Value::Array(vec![])));
        for (text, want) in [("0", false), ("-0.0", false), ("1e-999", false), ("NaN", true)] {
            let value = get(&format!("{{\"b\":{text}}}")).unwrap();
            assert_eq!(truthy(value.get("b")), want, "{text}");
        }
    }

    #[test]
    fn repeated_keys_of_large_objects_keep_the_last_value() {
        let text: Vec<_> = (0..200).map(|i| format!("\"k{}\":{i}", i % 100)).collect();
        let value = all(&format!("{{{}}}", text.join(","))).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 100);
        assert_eq!(value.get("k7").unwrap().as_u64(), Some(107));
    }
}
