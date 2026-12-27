//! Reads JSON the way Python's `json.loads` does, without building a tree.
//!
//! Provider text may repeat keys, hold `NaN`, or carry half of a surrogate pair. Python accepts
//! all of that and the gateway mostly passes it on, so this reader accepts it too and notes it in
//! [`Cursor::seen`]. Errors have the text that Python shows to clients.

use std::borrow::Cow;
use std::ops::Range;

/// The deepest nesting Python 3.12 reads.
const MAX_DEPTH: usize = 9_997;
/// The longest integer Python reads.
const MAX_DIGITS: usize = 4_300;
/// Members compared one by one before a hash set takes over.
const FEW_KEYS: usize = 32;

/// A repeated member name.
pub(crate) const REPEATED: u8 = 1;
/// `NaN`, an infinity, or a float beyond the range of a double.
pub(crate) const NONFINITE: u8 = 2;
/// An unpaired surrogate escape.
pub(crate) const SURROGATE: u8 = 4;
/// A member name with an escape in it.
pub(crate) const ESCAPED_KEY: u8 = 8;
/// A member named `cache_control`. Only noted without `CHECK`, like the next one.
pub(crate) const CACHE_KEY: u8 = 16;
/// A member named `pattern` or `patternProperties`.
pub(crate) const PATTERN_KEY: u8 = 32;

/// Why a text was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Why {
    Value,
    Name,
    Colon,
    Comma,
    Extra,
    Unterminated,
    Control,
    Escape,
    Unicode,
    /// An integer with this many digits.
    Digits(usize),
    Depth {
        object: bool,
    },
    /// The visitor stopped. No text is wrong.
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Fault {
    pub at: usize,
    pub why: Why,
}

impl Fault {
    /// `str()` of the exception Python raises. It never quotes the text.
    pub fn message(self, text: &str) -> String {
        let what = match self.why {
            Why::Value | Why::Stop => "Expecting value",
            Why::Name => "Expecting property name enclosed in double quotes",
            Why::Colon => "Expecting ':' delimiter",
            Why::Comma => "Expecting ',' delimiter",
            Why::Extra => "Extra data",
            Why::Unterminated => "Unterminated string starting at",
            Why::Control => "Invalid control character at",
            Why::Escape => "Invalid \\escape",
            Why::Unicode => "Invalid \\uXXXX escape",
            Why::Digits(count) => {
                return format!(
                    "Exceeds the limit ({MAX_DIGITS} digits) for integer string conversion: \
                     value has {count} digits; use sys.set_int_max_str_digits() to increase the limit"
                );
            }
            Why::Depth { object } => {
                let kind = if object { "object" } else { "array" };
                return format!(
                    "maximum recursion depth exceeded while decoding a JSON {kind} from a unicode \
                     string"
                );
            }
        };
        let before = text.get(..self.at).unwrap_or(text);
        let line = before.bytes().filter(|b| *b == b'\n').count() + 1;
        let column = before.rsplit('\n').next().unwrap_or_default().chars().count() + 1;
        format!("{what}: line {line} column {column} (char {})", before.chars().count())
    }

    pub fn is_depth(self) -> bool {
        matches!(self.why, Why::Depth { .. })
    }
}

pub(crate) type Read<T> = Result<T, Fault>;

/// A string value.
#[derive(Clone, Debug)]
pub(crate) struct Text {
    /// Without the quotes.
    pub inner: Range<usize>,
    /// Without `CHECK`, long strings always say yes.
    pub escaped: bool,
}

/// A member of an object. The cursor stands at its value.
#[derive(Clone, Debug)]
pub(crate) struct Key<'a> {
    /// Its opening quote.
    pub at: usize,
    pub name: Cow<'a, [u8]>,
}

struct Frame<'a> {
    object: bool,
    base: usize,
    many: Option<std::collections::HashSet<Cow<'a, [u8]>>>,
}

/// Reads one text from front to back. With `CHECK = false` the text must be valid JSON already;
/// then strings are only searched for their end and repeated names are not looked for.
pub(crate) struct Cursor<'a, const CHECK: bool> {
    text: &'a str,
    b: &'a [u8],
    pub at: usize,
    /// What was found so far, as a set of the constants above.
    pub seen: u8,
    /// Open containers, and the most there ever were.
    depth: usize,
    pub deepest: usize,
    /// Names in the open objects, each with its length and ends for a quick comparison.
    keys: Vec<(u64, Cow<'a, [u8]>)>,
}

#[inline]
fn tag(name: &[u8]) -> u64 {
    let (first, last) = (name.first().copied(), name.last().copied());
    let byte = |b: Option<u8>| u64::from(b.unwrap_or_default());
    (name.len() as u64) << 16 | byte(first) << 8 | byte(last)
}

const ONES: u64 = 0x0101_0101_0101_0101;
const HIGH: u64 = 0x8080_8080_8080_8080;

/// The top bit of each byte that is a quote, a backslash or a control character. Exact in every
/// byte.
#[inline]
fn odd_bytes(word: u64) -> u64 {
    let low = word & !HIGH;
    let is = |c: u8| !((low ^ (ONES * u64::from(c))) + !HIGH);
    (!(low + ONES * 0x60) | is(b'"') | is(b'\\')) & !word & HIGH
}

/// Index of the first quote, backslash or control byte from `i` on.
#[inline]
fn special(b: &[u8], mut i: usize) -> usize {
    let odd = |c: u8| (c < 0x20) | (c == b'"') | (c == b'\\');
    let mut words = 0;
    while let Some(word) = b.get(i..).and_then(|rest| rest.first_chunk::<8>()) {
        let found = odd_bytes(u64::from_le_bytes(*word));
        if found != 0 {
            return i + found.trailing_zeros() as usize / 8;
        }
        i += 8;
        words += 1;
        if words == 4 {
            // A long run. The compiler turns this into vector code.
            words = 0;
            while let Some(block) = b.get(i..).and_then(|rest| rest.first_chunk::<32>()) {
                if block.iter().fold(false, |any, c| any | odd(*c)) {
                    break;
                }
                i += 32;
            }
        }
    }
    i + b.get(i..).unwrap_or_default().iter().take_while(|c| !odd(**c)).count()
}

fn hex4(b: &[u8], at: usize) -> Option<u32> {
    b.get(at..at + 4)?.iter().try_fold(0, |v, c| Some(v << 4 | char::from(*c).to_digit(16)?))
}

impl<'a, const CHECK: bool> Cursor<'a, CHECK> {
    pub fn new(text: &'a str) -> Self {
        let b = text.as_bytes();
        Self {
            text,
            b,
            at: 0,
            seen: 0,
            depth: 0,
            deepest: 0,
            keys: Vec::with_capacity(if CHECK { 24 } else { 0 }),
        }
    }

    /// Read from `at` on, for a value whose place is known.
    pub fn from(text: &'a str, at: usize) -> Self {
        Self { at, ..Self::new(text) }
    }

    pub fn text(&self) -> &'a str {
        self.text
    }

    fn fail<T>(&self, at: usize, why: Why) -> Read<T> {
        Err(Fault { at, why })
    }

    /// The next byte. 0 at the end, which starts no value.
    #[inline]
    pub fn peek(&self) -> u8 {
        self.b.get(self.at).copied().unwrap_or(0)
    }

    #[inline]
    pub fn space(&mut self) {
        while matches!(self.peek(), b' ' | b'\n' | b'\r' | b'\t') {
            self.at += 1;
        }
    }

    /// Nothing but space may follow.
    pub fn end(&mut self) -> Read<()> {
        self.space();
        if self.at == self.b.len() { Ok(()) } else { self.fail(self.at, Why::Extra) }
    }

    /// The string at the cursor, which stands at its opening quote.
    #[inline]
    pub fn string(&mut self) -> Read<Text> {
        let begin = self.at;
        let start = begin + 1;
        if !CHECK {
            return self.closing_quote(start);
        }
        let (mut i, mut escaped) = (start, false);
        loop {
            i = special(self.b, i);
            match self.b.get(i) {
                Some(b'"') => {
                    self.at = i + 1;
                    return Ok(Text { inner: start..i, escaped });
                }
                Some(b'\\') => {
                    escaped = true;
                    i = self.escape(i, begin)?;
                }
                Some(_) => return self.fail(i, Why::Control),
                None => return self.fail(begin, Why::Unterminated),
            }
        }
    }

    /// The end of a valid string: the first quote that no backslash escapes. Escaped line ends
    /// are frequent in long texts, and this passes over them.
    #[inline]
    fn closing_quote(&mut self, start: usize) -> Read<Text> {
        let rest = self.b.get(start..).unwrap_or_default();
        for i in memchr::memchr_iter(b'"', rest).map(|n| start + n) {
            let before = self.b.get(start..i).unwrap_or_default();
            if before.iter().rev().take_while(|c| **c == b'\\').count() % 2 == 0 {
                self.at = i + 1;
                // Only names are asked about this, and names are short.
                let escaped = before.len() < 256 && before.contains(&b'\\');
                return Ok(Text { inner: start..i, escaped: escaped || before.len() >= 256 });
            }
        }
        self.fail(start - 1, Why::Unterminated)
    }

    fn escape(&mut self, i: usize, begin: usize) -> Read<usize> {
        match self.b.get(i + 1) {
            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => return Ok(i + 2),
            Some(b'u') => {}
            Some(_) => return self.fail(i, Why::Escape),
            None => return self.fail(begin, Why::Unterminated),
        }
        let len = self.b.len();
        let end = i + 6;
        let Some(code) = hex4(self.b, i + 2).filter(|_| end < len) else {
            return self.fail(i + 1, Why::Unicode);
        };
        if !(0xD800..0xE000).contains(&code) {
            return Ok(end);
        }
        if code < 0xDC00 && end + 6 < len && self.b.get(end..end + 2) == Some(b"\\u") {
            let Some(low) = hex4(self.b, end + 2) else {
                return self.fail(end + 1, Why::Unicode);
            };
            if (0xDC00..0xE000).contains(&low) {
                return Ok(end + 6);
            }
        }
        self.seen |= SURROGATE;
        Ok(end)
    }

    /// The decoded string. Half a surrogate pair becomes U+FFFD.
    pub fn decode(&self, text: &Text) -> Cow<'a, str> {
        let raw = self.text.get(text.inner.clone()).unwrap_or_default();
        if text.escaped { Cow::Owned(unescape(raw)) } else { Cow::Borrowed(raw) }
    }

    #[inline]
    fn number(&mut self) -> Read<()> {
        let start = self.at;
        let digits = |i: usize| {
            let rest = self.b.get(i..).unwrap_or_default();
            i + rest.iter().take_while(|c| c.is_ascii_digit()).count()
        };
        let whole = start + usize::from(self.peek() == b'-');
        let mut end = match self.b.get(whole) {
            Some(b'0') => whole + 1,
            Some(b'1'..=b'9') => digits(whole),
            _ => return self.fail(start, Why::Value),
        };
        let count = end - whole;
        let mut float = false;
        if self.b.get(end) == Some(&b'.') && digits(end + 1) > end + 1 {
            (end, float) = (digits(end + 1), true);
        }
        if matches!(self.b.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(self.b.get(end + 1), Some(b'+' | b'-')));
            let last = digits(end + 1 + sign);
            if last > end + 1 + sign {
                (end, float) = (last, true);
            }
        }
        if CHECK && float && (count > 300 || self.b[start..end].iter().any(|c| c | 32 == b'e')) {
            let value = self.text.get(start..end).and_then(|t| t.parse::<f64>().ok());
            if value.is_none_or(f64::is_infinite) {
                self.seen |= NONFINITE;
            }
        }
        if !float && count > MAX_DIGITS {
            return self.fail(start, Why::Digits(count));
        }
        self.at = end;
        Ok(())
    }

    /// A value that is no container.
    fn scalar(&mut self) -> Read<()> {
        let rest = self.b.get(self.at..).unwrap_or_default();
        let (length, finite) = match rest {
            [b'"', ..] => return self.string().map(drop),
            [b't', b'r', b'u', b'e', ..] | [b'n', b'u', b'l', b'l', ..] => (4, true),
            [b'f', b'a', b'l', b's', b'e', ..] => (5, true),
            [b'N', b'a', b'N', ..] => (3, false),
            _ if rest.starts_with(b"Infinity") => (8, false),
            _ if rest.starts_with(b"-Infinity") => (9, false),
            _ => return self.number(),
        };
        if !finite {
            self.seen |= NONFINITE;
        }
        self.at += length;
        Ok(())
    }

    fn open(&mut self, object: bool) -> Read<Frame<'a>> {
        self.depth += 1;
        self.deepest = self.deepest.max(self.depth);
        if self.depth > MAX_DEPTH {
            return self.fail(self.at, Why::Depth { object });
        }
        self.at += 1;
        Ok(Frame { object, base: self.keys.len(), many: None })
    }

    fn close(&mut self, frame: &Frame<'a>) {
        self.keys.truncate(frame.base);
        self.depth -= 1;
        self.at += 1;
    }

    /// The name and the colon of a member.
    #[inline]
    fn key(&mut self, frame: &mut Frame<'a>) -> Read<Key<'a>> {
        let at = self.at;
        if self.peek() != b'"' {
            return self.fail(at, Why::Name);
        }
        let text = self.string()?;
        let name = match self.decode(&text) {
            Cow::Borrowed(name) => Cow::Borrowed(name.as_bytes()),
            Cow::Owned(name) => Cow::Owned(name.into_bytes()),
        };
        if text.escaped {
            self.seen |= ESCAPED_KEY;
        }
        if !CHECK {
            match &*name {
                b"cache_control" => self.seen |= CACHE_KEY,
                b"pattern" | b"patternProperties" => self.seen |= PATTERN_KEY,
                _ => {}
            }
        }
        if CHECK && !self.unique(frame, &name) {
            self.seen |= REPEATED;
        }
        self.space();
        if self.peek() != b':' {
            return self.fail(self.at, Why::Colon);
        }
        self.at += 1;
        self.space();
        Ok(Key { at, name })
    }

    // The set needs the owned form of the name.
    #[allow(clippy::ptr_arg)]
    fn unique(&mut self, frame: &mut Frame<'a>, name: &Cow<'a, [u8]>) -> bool {
        if let Some(many) = &mut frame.many {
            return many.insert(name.clone());
        }
        let open = self.keys.get(frame.base..).unwrap_or_default();
        let tag = tag(name);
        if open.iter().any(|(t, n)| *t == tag && n == name) {
            return false;
        }
        if open.len() == FEW_KEYS {
            let mut many: std::collections::HashSet<_> =
                self.keys.drain(frame.base..).map(|(_, name)| name).collect();
            many.insert(name.clone());
            frame.many = Some(many);
        } else {
            self.keys.push((tag, name.clone()));
        }
        true
    }

    /// Pass over one value of any kind, however deep.
    pub fn skip(&mut self) -> Read<()> {
        if !matches!(self.peek(), b'{' | b'[') {
            return self.scalar();
        }
        let mut open: Vec<Frame<'a>> = Vec::new();
        loop {
            // A value starts here.
            match self.peek() {
                first @ (b'{' | b'[') => {
                    let mut frame = self.open(first == b'{')?;
                    self.space();
                    if self.peek() == first + 2 {
                        self.close(&frame);
                    } else {
                        if frame.object {
                            self.key(&mut frame)?;
                        }
                        open.push(frame);
                        continue;
                    }
                }
                _ => self.scalar()?,
            }
            // A value ended here.
            loop {
                let Some(frame) = open.last_mut() else { return Ok(()) };
                self.space();
                match (frame.object, self.peek()) {
                    (object, b',') => {
                        self.at += 1;
                        self.space();
                        if object {
                            self.key(frame)?;
                        }
                        break;
                    }
                    (true, b'}') | (false, b']') => {
                        if let Some(frame) = open.pop() {
                            self.close(&frame);
                        }
                    }
                    _ => return self.fail(self.at, Why::Comma),
                }
            }
        }
    }

    /// Visit each member of the object at the cursor. `each` must read exactly its value.
    pub fn object(&mut self, mut each: impl FnMut(&mut Self, &Key<'a>) -> Read<()>) -> Read<()> {
        let mut frame = self.open(true)?;
        self.space();
        if self.peek() != b'}' {
            loop {
                let key = self.key(&mut frame)?;
                each(self, &key)?;
                self.space();
                match self.peek() {
                    b'}' => break,
                    b',' => self.at += 1,
                    _ => return self.fail(self.at, Why::Comma),
                }
                self.space();
            }
        }
        self.close(&frame);
        Ok(())
    }

    /// Visit each element of the array at the cursor. `each` must read exactly one value.
    pub fn array(&mut self, mut each: impl FnMut(&mut Self) -> Read<()>) -> Read<()> {
        let frame = self.open(false)?;
        self.space();
        if self.peek() != b']' {
            loop {
                each(self)?;
                self.space();
                match self.peek() {
                    b']' => break,
                    b',' => self.at += 1,
                    _ => return self.fail(self.at, Why::Comma),
                }
                self.space();
            }
        }
        self.close(&frame);
        Ok(())
    }

    /// Pass over one value and give its span.
    pub fn span(&mut self) -> Read<Range<usize>> {
        let start = self.at;
        self.skip()?;
        Ok(start..self.at)
    }

    /// Pass over one value and tell Python's truth value of it.
    pub fn truthy(&mut self) -> Read<bool> {
        let start = self.at;
        let first = self.peek();
        self.skip()?;
        let raw = self.text.get(start..self.at).unwrap_or_default();
        Ok(match first {
            b'n' | b'f' => false,
            b'"' => raw.len() > 2,
            b'{' | b'[' => {
                raw.bytes().skip(1).find(|c| !c.is_ascii_whitespace()) != Some(first + 2)
            }
            b'-' | b'0'..=b'9' => raw.parse::<f64>() != Ok(0.0),
            _ => true,
        })
    }

    /// For a visitor that has seen enough.
    pub fn stop<T>(&self) -> Read<T> {
        self.fail(self.at, Why::Stop)
    }
}

/// Decode the inside of a valid JSON string.
fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(i) = memchr::memchr(b'\\', rest.as_bytes()) {
        let (plain, tail) = rest.split_at(i);
        out.push_str(plain);
        let b = tail.as_bytes();
        let mut used = 2;
        out.push(match b.get(1) {
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            Some(b'u') => {
                used = 6;
                let mut code = hex4(b, 2).unwrap_or(0xFFFD);
                if (0xD800..0xDC00).contains(&code)
                    && b.get(6..8) == Some(b"\\u")
                    && let Some(low @ 0xDC00..0xE000) = hex4(b, 8)
                {
                    code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                    used = 12;
                }
                char::from_u32(code).unwrap_or('\u{FFFD}')
            }
            Some(c) => char::from(*c),
            None => break,
        });
        rest = tail.get(used..).unwrap_or_default();
    }
    out.push_str(rest);
    out
}

/// `str()` of the `UnicodeDecodeError` that Python raises for these bytes.
pub(crate) fn utf8_message(bytes: &[u8]) -> String {
    let Err(error) = std::str::from_utf8(bytes) else { return String::new() };
    let start = error.valid_up_to();
    let first = bytes.get(start).copied().unwrap_or_default();
    let (length, reason) = match error.error_len() {
        None => (bytes.len() - start, "unexpected end of data"),
        Some(n) if matches!(first, 0x80..=0xC1 | 0xF5..) => (n, "invalid start byte"),
        Some(n) => (n, "invalid continuation byte"),
    };
    if length > 1 {
        let last = start + length - 1;
        return format!("'utf-8' codec can't decode bytes in position {start}-{last}: {reason}");
    }
    format!("'utf-8' codec can't decode byte 0x{first:02x} in position {start}: {reason}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(text: &str) -> Result<u8, String> {
        let mut c = Cursor::<true>::new(text);
        c.space();
        match c.skip().and_then(|()| c.end()) {
            Ok(()) => Ok(c.seen),
            Err(fault) => Err(fault.message(text)),
        }
    }

    #[test]
    fn notes_what_strict_parsers_refuse() {
        assert_eq!(check(r#" {"a":[1,-0.5e3,true,null,{}],"b":"\ud83c\udf0d"} "#), Ok(0));
        assert_eq!(check(r#"{"a":1,"\u0061":2}"#), Ok(REPEATED | ESCAPED_KEY));
        assert_eq!(check(r#"[NaN,-Infinity,1e999]"#), Ok(NONFINITE));
        assert_eq!(check(r#"["\ud800"]"#), Ok(SURROGATE));
        assert_eq!(check(r#"[{"a":1},{"a":1}]"#), Ok(0));
        let many: Vec<String> = (0..100).map(|i| format!("\"k{i}\":0")).collect();
        assert_eq!(check(&format!("{{{}}}", many.join(","))), Ok(0));
        assert_eq!(check(&format!("{{{},\"k99\":1}}", many.join(","))), Ok(REPEATED));
    }

    #[test]
    fn errors_read_like_python() {
        for (text, want) in [
            ("", "Expecting value: line 1 column 1 (char 0)"),
            (
                "{\"é\":1,\n}",
                "Expecting property name enclosed in double quotes: line 2 column 1 (char 8)",
            ),
            ("[1 2]", "Expecting ',' delimiter: line 1 column 4 (char 3)"),
            ("{\"a\" 1}", "Expecting ':' delimiter: line 1 column 6 (char 5)"),
            ("[\"a", "Unterminated string starting at: line 1 column 2 (char 1)"),
            ("01", "Extra data: line 1 column 2 (char 1)"),
            ("[-]", "Expecting value: line 1 column 2 (char 1)"),
        ] {
            assert_eq!(check(text), Err(want.into()), "{text}");
        }
        let deep = "[".repeat(9_998) + &"]".repeat(9_998);
        assert!(check(&deep).is_err_and(|m| m.contains("recursion")));
        assert_eq!(check(deep.get(1..deep.len() - 1).unwrap()), Ok(0));
    }

    #[test]
    fn special_bytes_are_found_everywhere() {
        for at in 0..100 {
            for c in 0..=255u8 {
                let mut text = [b'\xe9'; 100];
                text[at] = c;
                let odd = c < 0x20 || c == b'"' || c == b'\\';
                assert_eq!(special(&text, 0), if odd { at } else { 100 });
                let mut text = [b'a'; 100];
                text[at] = c;
                assert_eq!(special(&text, at / 2), if odd { at } else { 100 });
            }
        }
    }

    #[test]
    fn truth_is_pythons() {
        for (text, want) in [
            ("[ ]", false),
            ("{}", false),
            ("\"\"", false),
            ("0.0", false),
            ("-0", false),
            ("null", false),
            ("[0]", true),
            ("\"0\"", true),
            ("1e-9", true),
            ("true", true),
        ] {
            assert_eq!(Cursor::<true>::new(text).truthy(), Ok(want), "{text}");
        }
    }
}
