//! Check a request and size it in one pass over its bytes.
//!
//! This is the fast path for plain text requests. It accepts a request only if every number is
//! the one [`token_sizes`](crate::token_sizes) gives for the parsed body. Anything it doesn't
//! know, attachments first of all, is [`ScanError::Unsupported`]: parse the body and size that.

use crate::json_size::{ascii_size, float_len};
use crate::masks::masks;
use crate::prompt::{
    Bound, OUTPUT_LIMITS, RENDERED, Sizes, TOOL_FIELDS, TOOLS_OVERHEAD, completion,
};
use crate::text::Wide;
use std::collections::HashSet;
use std::ops::Range;

/// What the body is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Api {
    /// Chat Completions. Every message counts.
    Chat,
    /// Anthropic Messages in the reduced view that prices calls: the system text, user text and
    /// tool results. Assistant turns are left out, as in Python.
    Messages,
}

/// Why there is no result.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScanError {
    /// Not strict JSON. No parser of this gateway takes it.
    Invalid {
        /// Byte offset.
        at: usize,
        /// Reason, without any of the text.
        what: &'static str,
    },
    /// Perhaps fine, but not for this path.
    Unsupported {
        /// Byte offset.
        at: usize,
        /// Reason, without any of the text.
        what: &'static str,
    },
}

/// One top-level member. Spans of strings leave the quotes out of `name` and in `value`.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Member {
    /// Never holds an escape.
    pub name: Range<usize>,
    /// The whole value.
    pub value: Range<usize>,
}

/// A checked and sized request.
#[derive(Clone, PartialEq, Debug)]
pub struct Scanned {
    /// The numbers of a `Call`.
    pub sizes: Sizes,
    /// Top-level members in order, for splicing.
    pub members: Vec<Member>,
    /// `"content": null` in Chat messages, each with one comma, ready to cut out.
    pub null_contents: Vec<Range<usize>>,
    /// Elements of `tools`.
    pub tools: usize,
}

impl Scanned {
    /// The span of a top-level value. `body` is the text that was scanned.
    #[must_use]
    pub fn member(&self, body: &[u8], name: &str) -> Option<Range<usize>> {
        let named = |m: &&Member| body.get(m.name.clone()) == Some(name.as_bytes());
        self.members.iter().find(named).map(|m| m.value.clone())
    }
}

/// Check and size a request.
///
/// # Errors
/// If the body isn't JSON, or not a plain request.
pub fn scan_request(body: &[u8], api: Api) -> Result<Scanned, ScanError> {
    let mut scanner = Scanner {
        d: body,
        depth: 0,
        cache: false,
        keys: Vec::with_capacity(64),
        usage: 0,
        bound: 0,
        extra: 0,
        null_contents: Vec::new(),
    };
    scanner.request(api)
}

/// The deepest nesting any parser of the gateway takes.
const MAX_DEPTH: usize = gw_types::MAX_JSON_DEPTH;
/// Python refuses to convert longer integers.
const MAX_DIGITS: usize = 4300;
/// Members compared one by one before a hash set takes over.
const FEW_KEYS: usize = 32;

type Scan<T> = Result<T, ScanError>;

fn invalid<T>(at: usize, what: &'static str) -> Scan<T> {
    Err(ScanError::Invalid { at, what })
}
fn unsupported<T>(at: usize, what: &'static str) -> Scan<T> {
    Err(ScanError::Unsupported { at, what })
}

/// The size of one or more texts. `raw` counts source bytes, the next three how much less there
/// is after decoding, so plain runs need one addition.
#[derive(Clone, Copy, Default)]
struct Acc {
    raw: u64,
    /// Source bytes minus characters.
    chars: u64,
    /// Source bytes minus UTF-8 bytes.
    bytes: u64,
    /// Source bytes minus characters as `json.dumps` writes them.
    rendered: u64,
    deletes: u64,
    wide: Wide,
}

impl Acc {
    fn tokens(&self) -> u64 {
        self.wide.tokens(self.raw - self.chars)
    }
    fn utf8(&self) -> u64 {
        self.raw - self.bytes
    }
    /// The estimate of the JSON text and the length of its ASCII form.
    fn json(&self) -> (u64, u64) {
        let length = self.raw - self.rendered;
        (self.wide.tokens(length), ascii_size(length, self.deletes, &self.wide))
    }
    fn add(&mut self, other: &Self) {
        self.raw += other.raw;
        self.chars += other.chars;
        self.bytes += other.bytes;
        self.wide.add(&other.wide);
    }
}

/// Texts that the Messages view joins with line breaks. Empty ones are left out.
#[derive(Default)]
struct View {
    text: Acc,
    parts: u64,
}

impl View {
    fn join(&mut self, text: &Acc) {
        if text.raw > 0 {
            self.text.raw += u64::from(self.parts > 0);
            self.parts += 1;
            self.text.add(text);
        }
    }
}

/// The members of an open object.
struct Members<'a> {
    base: usize,
    seen: u64,
    many: Option<HashSet<&'a [u8]>>,
    /// Of the current member: the comma before it or its quote, and its name.
    before: usize,
    name: Range<usize>,
    count: u64,
}

struct Scanner<'a> {
    d: &'a [u8],
    depth: usize,
    cache: bool,
    /// Hash and name of each member of each open object.
    keys: Vec<(u64, &'a [u8])>,
    usage: u64,
    bound: u64,
    extra: u64,
    null_contents: Vec<Range<usize>>,
}

const ONES: u64 = 0x0101_0101_0101_0101;
const HIGH: u64 = 0x8080_8080_8080_8080;

/// The top bit of each byte that isn't plain text: quotes, backslashes, controls, DEL and
/// everything beyond ASCII. Exact in every byte.
#[inline]
fn special(word: u64) -> u64 {
    let low = word & !HIGH;
    let is = |c: u8| !((low ^ (ONES * u64::from(c))) + !HIGH);
    (word | !(low + ONES * 0x60) | (low + ONES) | is(b'"') | is(b'\\')) & HIGH
}

static HEX: [u8; 256] = {
    let mut table = [0xFF; 256];
    let mut c = 0;
    while c < 256 {
        table[c] = match c as u8 {
            c @ b'0'..=b'9' => c - b'0',
            c @ b'a'..=b'f' => c - b'a' + 10,
            c @ b'A'..=b'F' => c - b'A' + 10,
            _ => 0xFF,
        };
        c += 1;
    }
    table
};

fn hash(name: &[u8]) -> u64 {
    let word = |part: &[u8]| part.iter().fold(0u64, |w, b| w << 8 | u64::from(*b));
    let (a, b) = match (name.first_chunk::<8>(), name.last_chunk::<8>()) {
        (Some(a), Some(b)) => (u64::from_le_bytes(*a), u64::from_le_bytes(*b)),
        _ => (word(name), 0),
    };
    let a = (a ^ name.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let a = (a ^ a >> 32 ^ b).wrapping_mul(0xD6E8_FEB8_6659_FD93);
    a ^ a >> 32
}

impl<'a> Scanner<'a> {
    #[inline]
    fn byte(&self, i: usize) -> Option<u8> {
        self.d.get(i).copied()
    }

    #[inline]
    fn space(&self, mut i: usize) -> usize {
        while matches!(self.byte(i), Some(b' ' | b'\n' | b'\r' | b'\t')) {
            i += 1;
        }
        i
    }

    fn expect(&self, i: usize, text: &[u8]) -> Scan<usize> {
        let end = i + text.len();
        if self.d.get(i..end) == Some(text) { Ok(end) } else { invalid(i, "expected a value") }
    }

    fn open(&mut self, i: usize) -> Scan<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH { unsupported(i, "nested too deeply") } else { Ok(()) }
    }

    /// Measure a string. `i` follows its opening quote, the result its closing one.
    fn string(&self, start: usize, a: &mut Acc) -> Scan<usize> {
        let mut i = start;
        loop {
            while let Some(block) = self.d.get(i..).and_then(|rest| rest.first_chunk::<64>()) {
                let m = masks(block);
                // The characters after a backslash that isn't itself escaped. No branch depends
                // on where they are: a processor can't predict that.
                let odd = 0xAAAA_AAAA_AAAA_AAAA_u64;
                let ends = (((m.slash << 1) | odd).wrapping_sub(m.slash)) ^ odd;
                let escaped = ends ^ m.slash;
                let end = m.quote & !escaped;
                let inside = (end & end.wrapping_neg()).wrapping_sub(1);
                if (m.rare | (escaped & !m.short)) & inside != 0 {
                    break;
                }
                let escapes = u64::from((escaped & inside).count_ones());
                a.chars += escapes;
                a.bytes += escapes;
                a.rendered += u64::from((escaped & m.solidus & inside).count_ones());
                if end != 0 {
                    i += end.trailing_zeros() as usize;
                    a.raw += (i - start) as u64;
                    return Ok(i + 1);
                }
                i += 64;
                if ends & m.slash & (1 << 63) != 0 {
                    // An open backslash at the end. This stays a branch on purpose: as arithmetic
                    // on `i`, every block would wait for the masks of the one before.
                    i = self.escape(i - 1, a)?;
                }
            }
            // Something is near. Look at words until it is behind us.
            for _ in 0..8 {
                if let Some(word) = self.d.get(i..).and_then(|rest| rest.first_chunk::<8>()) {
                    let found = special(u64::from_le_bytes(*word));
                    if found == 0 {
                        i += 8;
                        continue;
                    }
                    i += found.trailing_zeros() as usize / 8;
                }
                match self.byte(i) {
                    Some(b'"') => {
                        a.raw += (i - start) as u64;
                        return Ok(i + 1);
                    }
                    Some(b'\\') => i = self.escape(i, a)?,
                    Some(0x7F) => {
                        a.deletes += 1;
                        i += 1;
                    }
                    Some(0x80..) => i = self.wide(i, a)?,
                    Some(b' '..) => i += 1,
                    Some(_) => return invalid(i, "control character in a string"),
                    None => return invalid(i, "string does not end"),
                }
            }
        }
    }

    /// Words of another script and the few ASCII characters between them.
    fn wide(&self, mut i: usize, a: &mut Acc) -> Scan<usize> {
        loop {
            let rest = self.d.get(i..).unwrap_or_default();
            let Some((size, chars)) = a.wide.run(rest) else {
                return invalid(i, "invalid UTF-8");
            };
            a.chars += size as u64 - chars;
            a.rendered += size as u64 - chars;
            i += size;
            let between = rest.get(size..).unwrap_or_default().iter().take(4);
            i += between
                .take_while(|c| matches!(c, b' '..=b'~') && !matches!(c, b'"' | b'\\'))
                .count();
            if !matches!(self.byte(i), Some(0x80..)) {
                return Ok(i);
            }
        }
    }

    #[inline]
    fn escape(&self, i: usize, a: &mut Acc) -> Scan<usize> {
        match self.byte(i + 1) {
            Some(b'"' | b'\\' | b'b' | b'f' | b'n' | b'r' | b't') => {}
            Some(b'/') => a.rendered += 1,
            Some(b'u') => {
                // They come in runs.
                let mut i = self.unicode_escape(i, a)?;
                while self.d.get(i..i + 2) == Some(b"\\u") {
                    i = self.unicode_escape(i, a)?;
                }
                return Ok(i);
            }
            _ => return invalid(i, "invalid escape"),
        }
        a.chars += 1;
        a.bytes += 1;
        Ok(i + 2)
    }

    fn hex4(&self, i: usize) -> Scan<u32> {
        let digits = self.d.get(i..).and_then(|rest| rest.first_chunk::<4>());
        let Some(digits) = digits else { return invalid(i, "invalid escape") };
        let hex = |c: u8| u32::from(HEX.get(usize::from(c)).copied().unwrap_or(0xFF));
        let [a, b, c, d] = digits.map(hex);
        if (a | b | c | d) > 15 {
            return invalid(i, "invalid escape");
        }
        Ok(a << 12 | b << 8 | c << 4 | d)
    }

    fn unicode_escape(&self, i: usize, a: &mut Acc) -> Scan<usize> {
        let mut c = self.hex4(i + 2)?;
        let mut size = 6;
        if (0xD800..0xE000).contains(&c) {
            if c >= 0xDC00 || self.d.get(i + 6..i + 8) != Some(b"\\u") {
                return invalid(i, "unpaired surrogate escape");
            }
            let low = self.hex4(i + 8)?;
            if !(0xDC00..0xE000).contains(&low) {
                return invalid(i, "unpaired surrogate escape");
            }
            c = 0x10000 + ((c - 0xD800) << 10) + (low - 0xDC00);
            size = 12;
        }
        a.chars += size - 1;
        a.bytes +=
            size - (1 + u64::from(c >= 0x80) + u64::from(c >= 0x800) + u64::from(c >= 0x10000));
        // As json.dumps writes it: short escapes, six bytes for other controls, else itself.
        a.rendered += size
            - match c {
                8 | 9 | 10 | 12 | 13 | 0x22 | 0x5C => 2,
                0..0x20 => 6,
                _ => 1,
            };
        if c >= 0x80 {
            a.wide.add_char(c);
        } else if c == 0x7F {
            a.deletes += 1;
        }
        Ok(i + size as usize)
    }

    fn begin(&mut self, i: usize) -> Scan<Members<'a>> {
        self.open(i)?;
        Ok(Members { base: self.keys.len(), seen: 0, many: None, before: i, name: 0..0, count: 0 })
    }

    /// `i` follows the brace or a value. The start of the next member's value, or `None` and the
    /// end of the object in `m.before`.
    fn next(&mut self, m: &mut Members<'a>, i: usize, a: Option<&mut Acc>) -> Scan<Option<usize>> {
        let mut i = self.space(i);
        m.before = i;
        match self.byte(i) {
            Some(b'}') => {
                self.keys.truncate(m.base);
                self.depth -= 1;
                m.before = i + 1;
                return Ok(None);
            }
            Some(b',') if m.count > 0 => i = self.space(i + 1),
            _ if m.count > 0 => return invalid(i, "expected a comma or a closing bracket"),
            _ => {}
        }
        if self.byte(i) != Some(b'"') {
            return invalid(i, "expected a member name");
        }
        let mut name = Acc::default();
        // Names are short. Only an unusual one is worth the vectors.
        let rest = self.d.get(i + 1..).unwrap_or_default();
        let short = rest
            .iter()
            .take(48)
            .take_while(|c| matches!(c, b' '..=b'~') && !matches!(c, b'"' | b'\\'));
        let short = i + 1 + short.count();
        let end = if self.byte(short) == Some(b'"') {
            name.raw = (short - i - 1) as u64;
            short + 1
        } else {
            self.string(i + 1, &mut name)?
        };
        if name.bytes > 0 {
            return unsupported(i, "escape in a member name");
        }
        m.name = i + 1..end - 1;
        let key = self.d.get(m.name.clone()).unwrap_or_default();
        if !self.unique(m, key) {
            return invalid(i, "repeated member name");
        }
        m.count += 1;
        if let Some(a) = a {
            // Two quotes, a colon and a space, and a comma and a space before all but the first.
            a.raw += name.raw + if m.count > 1 { 6 } else { 4 };
            a.rendered += name.rendered;
            a.deletes += name.deletes;
            a.wide.add(&name.wide);
        }
        i = self.space(end);
        if self.byte(i) != Some(b':') {
            return invalid(i, "expected a colon");
        }
        Ok(Some(self.space(i + 1)))
    }

    fn unique(&mut self, m: &mut Members<'a>, key: &'a [u8]) -> bool {
        if let Some(many) = &mut m.many {
            return many.insert(key);
        }
        let hash = hash(key);
        let bit = 1 << (hash >> 58);
        let open = self.keys.get(m.base..).unwrap_or_default();
        if m.seen & bit != 0 && open.iter().any(|(h, k)| *h == hash && *k == key) {
            return false;
        }
        if open.len() == FEW_KEYS {
            let mut many: HashSet<_> = open.iter().map(|(_, k)| *k).collect();
            let new = many.insert(key);
            m.many = Some(many);
            return new;
        }
        m.seen |= bit;
        self.keys.push((hash, key));
        true
    }

    fn is(&self, m: &Members<'_>, name: &str) -> bool {
        self.d.get(m.name.clone()) == Some(name.as_bytes())
    }

    fn one_of(&self, m: &Members<'_>, names: &[&str]) -> bool {
        names.iter().any(|name| self.is(m, name))
    }

    /// `i` is the bracket or the end of an element. The next element, or `None` and the end of
    /// the array in `end`.
    fn element(&mut self, i: usize, first: bool, end: &mut usize) -> Scan<Option<usize>> {
        let i = self.space(if first { i + 1 } else { i });
        match self.byte(i) {
            Some(b']') => {
                self.depth -= 1;
                *end = i + 1;
                Ok(None)
            }
            _ if first => Ok(Some(i)),
            Some(b',') => Ok(Some(self.space(i + 1))),
            _ => invalid(i, "expected a comma or a closing bracket"),
        }
    }

    /// Call `each` for every element of the array at `i`.
    fn elements(
        &mut self,
        i: usize,
        mut each: impl FnMut(&mut Self, usize, bool) -> Scan<usize>,
    ) -> Scan<usize> {
        self.open(i)?;
        let (mut at, mut first, mut end) = (i, true, i);
        while let Some(next) = self.element(at, first, &mut end)? {
            at = each(self, next, first)?;
            first = false;
        }
        Ok(end)
    }

    /// Any value. With `MEASURE`, also how `json.dumps` writes it.
    fn value<const MEASURE: bool>(&mut self, i: usize, a: &mut Acc) -> Scan<usize> {
        match self.byte(i) {
            Some(b'"') => {
                a.raw += 2;
                self.string(i + 1, a)
            }
            Some(b'{') => {
                a.raw += 2;
                let mut m = self.begin(i)?;
                let mut at = i + 1;
                while let Some(next) = self.next(&mut m, at, MEASURE.then_some(&mut *a))? {
                    self.cache |= self.is(&m, "cache_control");
                    at = self.value::<MEASURE>(next, a)?;
                }
                Ok(m.before)
            }
            Some(b'[') => {
                a.raw += 2;
                self.elements(i, |s, i, first| {
                    a.raw += if first { 0 } else { 2 };
                    s.value::<MEASURE>(i, a)
                })
            }
            Some(b't') => {
                a.raw += 4;
                self.expect(i, b"true")
            }
            Some(b'f') => {
                a.raw += 5;
                self.expect(i, b"false")
            }
            Some(b'n') => {
                a.raw += 4;
                self.expect(i, b"null")
            }
            _ => self.number::<MEASURE>(i, a),
        }
    }

    fn number<const MEASURE: bool>(&self, start: usize, a: &mut Acc) -> Scan<usize> {
        let digits = |i: usize| {
            let rest = self.d.get(i..).unwrap_or_default();
            i + rest.iter().take_while(|c| c.is_ascii_digit()).count()
        };
        let whole = start + usize::from(self.byte(start) == Some(b'-'));
        let mut end = digits(whole);
        if end == whole || (self.byte(whole) == Some(b'0') && end - whole > 1) {
            return invalid(start, "expected a value");
        }
        let mut is_int = true;
        let mut exponent = false;
        if self.byte(end) == Some(b'.') {
            is_int = false;
            let places = end + 1;
            end = digits(places);
            if end == places {
                return invalid(start, "invalid number");
            }
        }
        if matches!(self.byte(end), Some(b'e' | b'E')) {
            (is_int, exponent) = (false, true);
            let from = end + 1 + usize::from(matches!(self.byte(end + 1), Some(b'+' | b'-')));
            end = digits(from);
            if end == from {
                return invalid(start, "invalid number");
            }
        }
        let length = end - whole;
        if is_int {
            if length > MAX_DIGITS {
                return unsupported(start, "integer has too many digits");
            }
            let zero = self.byte(whole) == Some(b'0');
            a.raw += if zero { 1 } else { (end - start) as u64 };
        } else if MEASURE || exponent || length > 300 {
            let text = self.d.get(start..end).and_then(|t| std::str::from_utf8(t).ok());
            let value = text.and_then(|t| t.parse::<f64>().ok()).filter(|v| v.is_finite());
            let Some(value) = value else { return invalid(start, "number out of range") };
            a.raw += float_len(value);
        }
        Ok(end)
    }

    fn skip(&mut self, i: usize) -> Scan<usize> {
        self.value::<false>(i, &mut Acc::default())
    }

    /// A value whose JSON text is part of the prompt.
    fn rendered(&mut self, i: usize) -> Scan<usize> {
        let mut a = Acc::default();
        let end = self.value::<true>(i, &mut a)?;
        let (tokens, size) = a.json();
        self.extra += tokens;
        self.bound += size;
        Ok(end)
    }

    fn quoted(&self, i: usize, a: &mut Acc) -> Scan<usize> {
        if self.byte(i) == Some(b'"') {
            self.string(i + 1, a)
        } else {
            unsupported(i, "expected a string")
        }
    }

    /// A string without escapes.
    fn word(&self, i: usize) -> Scan<(&'a [u8], usize)> {
        let mut a = Acc::default();
        let end = self.quoted(i, &mut a)?;
        if a.bytes > 0 {
            return unsupported(i, "escape in a keyword");
        }
        Ok((self.d.get(i + 1..end - 1).unwrap_or_default(), end))
    }

    /// `{"type": "text", "text": ...}`. Other members only matter for `cache_control`.
    fn text_part(&mut self, i: usize, a: &mut Acc) -> Scan<usize> {
        if self.byte(i) != Some(b'{') {
            return unsupported(i, "content part is not an object");
        }
        let mut m = self.begin(i)?;
        let (mut at, mut kind, mut text) = (i + 1, false, false);
        while let Some(next) = self.next(&mut m, at, None)? {
            if self.is(&m, "type") {
                let (word, end) = self.word(next)?;
                if word != b"text" {
                    return unsupported(next, "content part is not text");
                }
                (at, kind) = (end, true);
            } else if self.is(&m, "text") {
                (at, text) = (self.quoted(next, a)?, true);
            } else if self.is(&m, "content") {
                return unsupported(next, "nested content");
            } else {
                self.cache |= self.is(&m, "cache_control");
                at = self.skip(next)?;
            }
        }
        if kind && text { Ok(m.before) } else { unsupported(i, "content part is not text") }
    }

    fn chat_message(&mut self, i: usize) -> Scan<usize> {
        if self.byte(i) != Some(b'{') {
            return unsupported(i, "message is not an object");
        }
        self.bound += 32;
        let mut m = self.begin(i)?;
        let mut at = i + 1;
        while let Some(next) = self.next(&mut m, at, None)? {
            self.cache |= self.is(&m, "cache_control");
            let content = self.is(&m, "content");
            match self.byte(next) {
                Some(b'"') => {
                    let mut a = Acc::default();
                    at = self.string(next + 1, &mut a)?;
                    self.bound += a.utf8();
                    if content {
                        self.usage += a.tokens();
                    }
                }
                Some(b'n') => {
                    at = self.expect(next, b"null")?;
                    if content {
                        let comma = self.space(at);
                        // The comma before it, or the one after the first member.
                        let cut = if self.byte(m.before) == Some(b',') {
                            m.before..at
                        } else if self.byte(comma) == Some(b',') {
                            m.before..self.space(comma + 1)
                        } else {
                            m.before..at
                        };
                        self.null_contents.push(cut);
                    }
                }
                Some(b'[') if content => {
                    at = self.elements(next, |s, i, _| {
                        let mut a = Acc::default();
                        let end = s.text_part(i, &mut a)?;
                        s.usage += a.tokens();
                        s.bound += a.utf8();
                        Ok(end)
                    })?;
                }
                _ => {
                    let counted = self.one_of(&m, &["tool_calls", "function_call"]);
                    let before = self.extra;
                    at = self.rendered(next)?;
                    if !counted {
                        self.extra = before;
                    }
                }
            }
        }
        Ok(m.before)
    }

    /// A string or an array of text parts.
    fn texts(&mut self, i: usize, view: &mut View) -> Scan<usize> {
        if self.byte(i) == Some(b'[') {
            return self.elements(i, |s, i, _| {
                let mut a = Acc::default();
                let end = s.text_part(i, &mut a)?;
                view.join(&a);
                Ok(end)
            });
        }
        let mut a = Acc::default();
        let end = self.quoted(i, &mut a)?;
        view.join(&a);
        Ok(end)
    }

    fn count_view(&mut self, view: &View, role: &str) {
        if view.parts > 0 {
            self.usage += view.text.tokens();
            self.bound += 32 + role.len() as u64 + view.text.utf8();
        }
    }

    fn claude_block(&mut self, i: usize, user: &mut View, results: &mut Vec<View>) -> Scan<usize> {
        if self.byte(i) != Some(b'{') {
            return unsupported(i, "content block is not an object");
        }
        let mut m = self.begin(i)?;
        let mut at = i + 1;
        let (mut kind, mut text, mut content): (&[u8], _, _) = (b"", None, None);
        while let Some(next) = self.next(&mut m, at, None)? {
            at = if self.is(&m, "type") {
                let (word, end) = self.word(next)?;
                kind = word;
                end
            } else if self.is(&m, "text") {
                self.quoted(next, text.insert(Acc::default()))?
            } else if self.is(&m, "content") {
                self.texts(next, content.insert(View::default()))?
            } else {
                self.skip(next)?
            };
        }
        // The parts can come before the type, so check at the end which ones belong.
        let known = match kind {
            b"text" => text.is_some() && content.is_none(),
            b"tool_result" => text.is_none(),
            b"tool_use" | b"thinking" | b"redacted_thinking" => text.is_none() && content.is_none(),
            _ => false,
        };
        if !known {
            return unsupported(i, "content block is not plain");
        }
        if let Some(text) = text {
            user.join(&text);
        }
        results.extend(content);
        Ok(m.before)
    }

    fn claude_message(&mut self, i: usize) -> Scan<usize> {
        if self.byte(i) != Some(b'{') {
            return unsupported(i, "message is not an object");
        }
        let mut m = self.begin(i)?;
        let mut at = i + 1;
        let mut role: &[u8] = b"";
        let (mut user, mut results) = (View::default(), Vec::new());
        while let Some(next) = self.next(&mut m, at, None)? {
            if self.is(&m, "role") {
                (role, at) = self.word(next)?;
            } else if !self.is(&m, "content") {
                return unsupported(next, "unknown message field");
            } else if self.byte(next) == Some(b'[') {
                at = self.elements(next, |s, i, _| s.claude_block(i, &mut user, &mut results))?;
            } else {
                at = self.texts(next, &mut user)?;
            }
        }
        match role {
            b"user" => {
                self.count_view(&user, "user");
                for result in &results {
                    self.count_view(result, "tool");
                }
            }
            b"assistant" => {}
            _ => return unsupported(i, "unknown role"),
        }
        Ok(m.before)
    }

    /// An integer above zero, or `None`. Beyond 64 bits it is the largest one.
    fn positive(&mut self, i: usize) -> Scan<(Option<u64>, usize)> {
        let end = self.skip(i)?;
        let digits = self.d.get(i..end).unwrap_or_default();
        if !digits.iter().all(u8::is_ascii_digit) {
            return Ok((None, end));
        }
        let value = digits.iter().fold(0u64, |v, c| {
            v.saturating_mul(10).saturating_add(u64::from(c.wrapping_sub(b'0')))
        });
        Ok((Some(value).filter(|v| *v > 0), end))
    }

    fn request(&mut self, api: Api) -> Scan<Scanned> {
        let start = self.space(0);
        if self.byte(start) != Some(b'{') {
            return unsupported(start, "not an object");
        }
        let mut m = self.begin(start)?;
        let mut at = start + 1;
        let mut members = Vec::with_capacity(16);
        let (mut limit, mut choices, mut tools) = (None, None, 0);
        let (mut overhead, mut found) = (false, false);
        while let Some(next) = self.next(&mut m, at, None)? {
            let null = self.byte(next) == Some(b'n');
            self.cache |= self.is(&m, "cache_control");
            at = if null {
                self.expect(next, b"null")?
            } else if self.is(&m, "messages") {
                if self.byte(next) != Some(b'[') {
                    return unsupported(next, "messages is not an array");
                }
                found = true;
                let cache = self.cache;
                let end = self.elements(next, |s, i, _| match api {
                    Api::Chat => s.chat_message(i),
                    Api::Messages => s.claude_message(i),
                })?;
                if api == Api::Messages {
                    // The view that is priced holds no cache marks of the messages.
                    self.cache = cache;
                }
                end
            } else if self.one_of(&m, &RENDERED) {
                overhead |= self.one_of(&m, &TOOL_FIELDS);
                if self.is(&m, "tools") && self.byte(next) == Some(b'[') {
                    let mut a = Acc { raw: 2, ..Acc::default() };
                    let end = self.elements(next, |s, i, first| {
                        a.raw += if first { 0 } else { 2 };
                        tools += 1;
                        s.value::<true>(i, &mut a)
                    })?;
                    let (tokens, size) = a.json();
                    self.extra += tokens;
                    self.bound += size;
                    end
                } else {
                    self.rendered(next)?
                }
            } else if self.is(&m, "system") && api == Api::Messages {
                let mut view = View::default();
                let end = self.texts(next, &mut view)?;
                self.count_view(&view, "system");
                end
            } else if self.is(&m, "modalities") {
                return unsupported(next, "modalities");
            } else if self.is(&m, "n") {
                let (value, end) = self.positive(next)?;
                choices = value;
                end
            } else if self.one_of(&m, &OUTPUT_LIMITS) {
                let (value, end) = self.positive(next)?;
                limit = limit.max(value);
                end
            } else {
                self.skip(next)?
            };
            members.push(Member { name: m.name.clone(), value: next..at });
        }
        let end = self.space(m.before);
        if end != self.d.len() {
            return invalid(end, "data after the end");
        }
        if !found {
            return unsupported(start, "no messages");
        }
        let prompt = self.usage + self.extra;
        let sizes = Sizes {
            prompt,
            completion: completion(prompt, limit, choices),
            bound: Bound {
                text: self.bound + if overhead { TOOLS_OVERHEAD } else { 0 },
                cache_writes: self.cache,
                extra_text_tokens: self.extra,
                ..Bound::default()
            },
        };
        let null_contents = std::mem::take(&mut self.null_contents);
        Ok(Scanned { sizes, members, null_contents, tools })
    }
}
