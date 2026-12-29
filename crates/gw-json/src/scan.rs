//! One strict pass over a JSON text, without recursion and without a tree.
//!
//! Strings are read through cached 64-byte masks. A block is classified once, however many short
//! strings it holds, and escapes are checked with bit arithmetic instead of one by one.
use crate::masks::{Masks, masks};
use crate::{JsonError, MAX_JSON_DEPTH, MAX_TEXT, what};
use std::borrow::Cow;
use std::hash::{BuildHasher, RandomState};
use std::sync::OnceLock;

pub type Res<T> = Result<T, JsonError>;

/// CPython refuses longer integers (`sys.get_int_max_str_digits`), so both sides refuse them here.
const MAX_INT_DIGITS: usize = 4300;

#[cold]
pub fn fail<T>(at: usize, what: &'static str) -> Res<T> {
    Err(JsonError { at, what })
}

/// A string's closing quote and whether its text has escapes.
#[derive(Clone, Copy)]
pub struct Str {
    pub end: usize,
    pub escaped: bool,
}

/// A member of the outermost object. The key's range leaves out its quotes.
#[derive(Clone)]
pub struct Member {
    pub key: u32,
    pub key_end: u32,
    /// The key's text, if the source has an escape in it.
    pub decoded: Option<Box<str>>,
    pub from: u32,
    pub to: u32,
}

pub struct Report {
    pub members: Vec<Member>,
    /// Values in the whole text, containers included.
    pub values: usize,
    pub repeated: bool,
}

pub struct Scanner<'a> {
    pub b: &'a [u8],
    /// Start of the block that `m` describes.
    base: usize,
    m: Masks,
    /// Start of the first block with a byte above 0x7f.
    wide: usize,
}

const NONE: usize = usize::MAX;
const ODD: u64 = 0xaaaa_aaaa_aaaa_aaaa;

const HEX: [u8; 256] = {
    let mut t = [255u8; 256];
    let mut i = 0;
    while i < 10 {
        t[b'0' as usize + i] = i as u8;
        i += 1;
    }
    let mut i = 0;
    while i < 6 {
        t[b'a' as usize + i] = 10 + i as u8;
        t[b'A' as usize + i] = 10 + i as u8;
        i += 1;
    }
    t
};

pub fn hex4(b: &[u8], at: usize) -> Option<u32> {
    let d = b.get(at..)?.first_chunk::<4>()?.map(|c| HEX[c as usize]);
    if d.contains(&255) {
        return None;
    }
    Some(d.iter().fold(0, |v, &x| v << 4 | u32::from(x)))
}

fn word(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(*b.get(at..)?.first_chunk::<8>()?))
}

impl<'a> Scanner<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, base: NONE, m: Masks::default(), wide: NONE }
    }

    #[inline(always)]
    pub fn at(&self, i: usize) -> u8 {
        self.b.get(i).copied().unwrap_or(0)
    }

    #[inline(always)]
    pub fn space(&self, i: usize) -> usize {
        if self.at(i) > b' ' { i } else { self.long_space(i) }
    }

    fn long_space(&self, mut i: usize) -> usize {
        loop {
            while word(self.b, i) == Some(0x2020_2020_2020_2020) {
                i += 8;
            }
            if !matches!(self.b.get(i), Some(b' ' | b'\n' | b'\r' | b'\t')) {
                return i;
            }
            i += 1;
        }
    }

    #[inline(always)]
    fn load(&mut self, base: usize) -> Res<()> {
        let Some(rest) = self.b.get(base..).filter(|r| !r.is_empty()) else {
            return fail(self.b.len(), what::UNTERMINATED);
        };
        self.m = match rest.first_chunk::<64>() {
            Some(block) => masks(block),
            None => {
                // The zeros after the end are control bytes, so every scan stops there.
                let mut block = [0; 64];
                block[..rest.len()].copy_from_slice(rest);
                masks(&block)
            }
        };
        self.base = base;
        if self.m.wide && self.wide == NONE {
            self.wide = base;
        }
        Ok(())
    }

    /// Reads the string whose first byte after the opening quote is `i`.
    #[inline]
    pub fn string(&mut self, mut i: usize) -> Res<Str> {
        let mut escaped = false;
        loop {
            let base = i & !63;
            if base != self.base {
                self.load(base)?;
            }
            let live = !0u64 << (i & 63);
            let (stop, slash) = (self.m.stop & live, self.m.slash & live);
            let mut real = stop;
            if slash != 0 {
                // Bytes after an unescaped backslash. `i` is never inside an escape.
                let ends = ((slash << 1) | ODD).wrapping_sub(slash) ^ ODD;
                let after = ends ^ slash;
                real = stop & !slash & !after;
                let inside = after & real.wrapping_sub(1) & !real;
                escaped |= inside != 0;
                let odd = inside & !self.m.simple;
                if odd != 0 {
                    // A `\u` or an error. Everything before it is fine.
                    i = self.escape(base + odd.trailing_zeros() as usize - 1)?;
                    continue;
                }
                if real == 0 && (ends & slash) >> 63 != 0 {
                    escaped = true;
                    i = self.escape(base + 63)?;
                    continue;
                }
            }
            if real == 0 {
                i = base + 64;
                continue;
            }
            let end = base + real.trailing_zeros() as usize;
            return match self.b.get(end) {
                Some(b'"') => Ok(Str { end, escaped }),
                Some(_) => fail(end, what::CONTROL),
                None => fail(self.b.len(), what::UNTERMINATED),
            };
        }
    }

    /// Checks the escape whose backslash is at `i` and returns the offset after it.
    fn escape(&self, i: usize) -> Res<usize> {
        match self.b.get(i + 1) {
            Some(b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't') => Ok(i + 2),
            Some(b'u') => match hex4(self.b, i + 2) {
                None => fail(i, what::ESCAPE),
                Some(0xd800..0xdc00) => {
                    let pair = self.at(i + 6) == b'\\' && self.at(i + 7) == b'u';
                    match hex4(self.b, i + 8) {
                        Some(0xdc00..0xe000) if pair => Ok(i + 12),
                        _ => fail(i, what::SURROGATE),
                    }
                }
                Some(0xdc00..0xe000) => fail(i, what::SURROGATE),
                Some(_) => Ok(i + 6),
            },
            Some(_) => fail(i, what::ESCAPE),
            None => fail(self.b.len(), what::UNTERMINATED),
        }
    }

    #[inline(always)]
    fn digits(&self, mut i: usize) -> usize {
        while let Some(w) = word(self.b, i) {
            const TOP: u64 = 0xf0f0_f0f0_f0f0_f0f0;
            const ZEROS: u64 = 0x3030_3030_3030_3030;
            let past_nine = w.wrapping_add(0x0606_0606_0606_0606);
            if w & TOP != ZEROS || past_nine & TOP != ZEROS {
                break;
            }
            i += 8;
        }
        while self.at(i).is_ascii_digit() {
            i += 1;
        }
        i
    }

    /// End of the number at `start`. `finite` refuses floats that overflow, as `strict_json` does.
    #[inline]
    pub fn number(&self, start: usize, finite: bool) -> Res<usize> {
        let whole = start + usize::from(self.at(start) == b'-');
        let mut i = if self.at(whole) == b'0' { whole + 1 } else { self.digits(whole) };
        if i == whole {
            return fail(start, if whole == start { what::VALUE } else { what::NUMBER });
        }
        let mut next = self.at(i);
        if next != b'.' && next | 32 != b'e' {
            if i - whole > MAX_INT_DIGITS {
                return fail(start, what::LONG_INTEGER);
            }
            return Ok(i);
        }
        if next == b'.' {
            let from = i + 1;
            i = self.digits(from);
            if i == from {
                return fail(start, what::NUMBER);
            }
            next = self.at(i);
        }
        let mut large = false;
        if next | 32 == b'e' {
            i += 1;
            i += usize::from(matches!(self.at(i), b'+' | b'-'));
            let from = i;
            i = self.digits(from);
            if i == from {
                return fail(start, what::NUMBER);
            }
            large = i - from > 2;
        }
        // f64::MAX has 309 digits, so with an exponent below 100 it takes at least 210 to pass it.
        large |= i - start > 200;
        if finite && large && !self.is_finite(start, i) {
            return fail(start, what::INFINITE);
        }
        Ok(i)
    }

    #[cold]
    fn is_finite(&self, from: usize, to: usize) -> bool {
        let text = self.b.get(from..to).and_then(|t| std::str::from_utf8(t).ok());
        text.and_then(|t| t.parse::<f64>().ok()).is_some_and(f64::is_finite)
    }

    /// End of `true`, `false`, `null` or a number at `i`.
    #[inline]
    pub fn scalar(&self, i: usize, finite: bool) -> Res<usize> {
        let word: &[u8] = match self.at(i) {
            b't' => b"true",
            b'f' => b"false",
            b'n' => b"null",
            _ => return self.number(i, finite),
        };
        match self.b.get(i..i + word.len()) {
            Some(w) if w == word => Ok(i + word.len()),
            _ => fail(i, what::VALUE),
        }
    }

    /// Checks UTF-8 from the first block that needs it. All bytes before it were seen to be ASCII.
    pub fn utf8(&self) -> Res<()> {
        let Some(rest) = self.b.get(self.wide..) else { return Ok(()) };
        if simdutf8::basic::from_utf8(rest).is_ok() {
            return Ok(());
        }
        let good = std::str::from_utf8(rest).map_or_else(|e| e.valid_up_to(), str::len);
        fail(self.wide + good, what::UTF8)
    }
}

/// `b` must be the inside of a string that passed [`Scanner::string`].
pub fn unescape(text: &str, escaped: bool) -> Cow<'_, str> {
    if !escaped {
        return Cow::Borrowed(text);
    }
    let b = text.as_bytes();
    let mut out = String::with_capacity(b.len());
    let mut from = 0;
    while let Some(n) = memchr::memchr(b'\\', b.get(from..).unwrap_or_default()) {
        let at = from + n;
        out.push_str(text.get(from..at).unwrap_or_default());
        from = at + 2;
        out.push(match b.get(at + 1) {
            Some(b'b') => '\u{8}',
            Some(b'f') => '\u{c}',
            Some(b'n') => '\n',
            Some(b'r') => '\r',
            Some(b't') => '\t',
            Some(b'u') => {
                let mut c = hex4(b, at + 2).unwrap_or(0xfffd);
                from = at + 6;
                if let 0xd800..0xdc00 = c {
                    let low = hex4(b, at + 8).unwrap_or(0xdc00) & 0x3ff;
                    c = 0x10000 + ((c & 0x3ff) << 10) + low;
                    from = at + 12;
                }
                char::from_u32(c).unwrap_or(char::REPLACEMENT_CHARACTER)
            }
            Some(&c) => char::from(c),
            None => char::REPLACEMENT_CHARACTER,
        });
    }
    out.push_str(text.get(from..).unwrap_or_default());
    Cow::Owned(out)
}

#[derive(Clone, Copy)]
struct Key {
    hash: u64,
    from: u32,
    /// Twice the length, plus one if the key has an escape.
    size: u32,
}

/// Finds repeated keys. Hashes are seeded per process so that nobody can prepare collisions.
struct Keys<'a> {
    b: &'a [u8],
    seed: u64,
    list: Vec<Key>,
    table: Vec<u32>,
}

#[inline(always)]
fn fold(a: u64, b: u64) -> u64 {
    let x = u128::from(a) * u128::from(b);
    x as u64 ^ (x >> 64) as u64
}

#[inline(always)]
fn hash(seed: u64, k: &[u8]) -> u64 {
    let n = k.len();
    let mut h = seed ^ 0xa076_1d64_78bd_642f;
    let (lo, hi) = if n > 16 {
        let mut i = 0;
        while n - i > 16 {
            let pair = (word(k, i).unwrap_or(0), word(k, i + 8).unwrap_or(0));
            h = fold(pair.0 ^ h, pair.1 ^ 0xe703_7ed1_a0b4_28db);
            i += 16;
        }
        (word(k, n - 16).unwrap_or(0), word(k, n - 8).unwrap_or(0))
    } else if let (Some(a), Some(b)) = (k.first_chunk::<8>(), k.last_chunk::<8>()) {
        (u64::from_le_bytes(*a), u64::from_le_bytes(*b))
    } else if let (Some(a), Some(b)) = (k.first_chunk::<4>(), k.last_chunk::<4>()) {
        (u32::from_le_bytes(*a).into(), u32::from_le_bytes(*b).into())
    } else {
        (k.iter().fold(0, |v, &c| v << 8 | u64::from(c)), 0)
    };
    fold(fold(lo ^ h, hi ^ 0x8ebc_6af0_9c88_c6e3), n as u64 ^ seed ^ 0x5899_65cc_7537_4cc3)
}

fn process_seed() -> u64 {
    static SEED: OnceLock<u64> = OnceLock::new();
    *SEED.get_or_init(|| RandomState::new().hash_one(0u8))
}

impl<'a> Keys<'a> {
    fn text(&self, k: Key) -> Cow<'a, [u8]> {
        let from = k.from as usize;
        key_text(self.b, from, from + (k.size >> 1) as usize, k.size & 1 != 0)
    }

    #[inline(always)]
    fn push(&mut self, from: usize, s: Str) {
        let raw = self.b.get(from..s.end).unwrap_or_default();
        let hash = if s.escaped {
            hash(self.seed, &key_text(self.b, from, s.end, true))
        } else {
            hash(self.seed, raw)
        };
        self.list.push(Key {
            hash,
            from: from as u32,
            size: (raw.len() * 2) as u32 + u32::from(s.escaped),
        });
    }

    /// Forgets the keys from `base` on. Returns the offset of one that repeats another.
    #[inline(always)]
    fn close(&mut self, base: usize) -> Option<usize> {
        let n = self.list.len() - base;
        let found = match n {
            0 | 1 => None,
            2..=12 => self.few(base),
            _ => self.many(base),
        };
        self.list.truncate(base);
        found
    }

    #[inline]
    fn few(&self, base: usize) -> Option<usize> {
        let keys = self.list.get(base..)?;
        for (i, k) in keys.iter().enumerate() {
            for other in &keys[..i] {
                if other.hash == k.hash && self.text(*other) == self.text(*k) {
                    return Some(k.from as usize - 1);
                }
            }
        }
        None
    }

    #[inline(never)]
    fn many(&mut self, base: usize) -> Option<usize> {
        let n = self.list.len() - base;
        let size = (n * 2).next_power_of_two();
        self.table.clear();
        self.table.resize(size, 0);
        for i in 0..n {
            let k = self.list[base + i];
            let mut at = k.hash as usize & (size - 1);
            while self.table[at] != 0 {
                let other = self.list[base + self.table[at] as usize - 1];
                if other.hash == k.hash && self.text(other) == self.text(k) {
                    return Some(k.from as usize - 1);
                }
                at = (at + 1) & (size - 1);
            }
            self.table[at] = i as u32 + 1;
        }
        None
    }
}

/// The bytes a key stands for. Not yet known to be UTF-8, so a bad key compares by its raw bytes.
fn key_text(b: &[u8], from: usize, to: usize, escaped: bool) -> Cow<'_, [u8]> {
    let raw = b.get(from..to).unwrap_or_default();
    if !escaped {
        return Cow::Borrowed(raw);
    }
    match std::str::from_utf8(raw) {
        Ok(text) => Cow::Owned(unescape(text, true).into_owned().into_bytes()),
        Err(_) => Cow::Borrowed(raw),
    }
}

fn decode_names(b: &[u8], members: &mut [Member]) {
    for m in members {
        let raw = b.get(m.key as usize..m.key_end as usize).unwrap_or_default();
        if memchr::memchr(b'\\', raw).is_some() {
            m.decoded = std::str::from_utf8(raw).ok().map(|name| unescape(name, true).into());
        }
    }
}

#[derive(Clone, Copy)]
struct Frame {
    keys: u32,
    list: bool,
}

/// Checks the whole text. `strict` is the client's rule: no repeated key, no infinite number.
/// Stops at the value after the first `most`, before it takes memory for the rest.
pub fn check(b: &[u8], strict: bool, most: usize) -> Res<Report> {
    if b.len() > MAX_TEXT {
        return fail(MAX_TEXT, what::TOO_LARGE);
    }
    let mut s = Scanner::new(b);
    let mut keys =
        Keys { b, seed: process_seed(), list: Vec::with_capacity(32), table: Vec::new() };
    let mut out = Report { members: Vec::new(), values: 0, repeated: false };
    // The containers around the current one, which `list` and `base` describe.
    let mut outer: Vec<Frame> = Vec::with_capacity(16);
    let (mut list, mut base) = (true, 0usize);
    let mut depth = 0usize;
    let mut escaped_names = false;
    let mut i = s.space(0);
    'value: loop {
        // A value starts at `i`.
        if out.values == most {
            return fail(i, what::TOO_MANY);
        }
        out.values += 1;
        let c = s.at(i);
        let mut opened = false;
        if c == b'"' {
            i = s.string(i + 1)?.end + 1;
        } else if c == b'{' || c == b'[' {
            if depth == MAX_JSON_DEPTH {
                return fail(i, what::DEPTH);
            }
            outer.push(Frame { keys: base as u32, list });
            depth += 1;
            list = c == b'[';
            base = keys.list.len();
            i = s.space(i + 1);
            opened = true;
        } else {
            i = s.scalar(i, strict)?;
        }
        // A value ended before `i`, or a container was just opened.
        loop {
            if !opened {
                if depth == 1
                    && let Some(m) = out.members.last_mut()
                {
                    m.to = i as u32;
                }
                i = s.space(i);
                if depth == 0 {
                    if i != b.len() {
                        return fail(i, what::TRAILING);
                    }
                    s.utf8()?;
                    if escaped_names {
                        decode_names(b, &mut out.members);
                    }
                    return Ok(out);
                }
            }
            let c = s.at(i);
            if c == if list { b']' } else { b'}' } {
                i += 1;
                if !list && let Some(at) = keys.close(base) {
                    if strict {
                        return fail(at, what::REPEATED);
                    }
                    out.repeated = true;
                }
                depth -= 1;
                if let Some(f) = outer.pop() {
                    (list, base) = (f.list, f.keys as usize);
                }
                opened = false;
                continue;
            }
            if !opened {
                if c != b',' {
                    return fail(
                        i,
                        if list { what::COMMA_IN_ARRAY } else { what::COMMA_IN_OBJECT },
                    );
                }
                i = s.space(i + 1);
            }
            if list {
                continue 'value;
            }
            if s.at(i) != b'"' {
                return fail(i, what::KEY);
            }
            let from = i + 1;
            let key = s.string(from)?;
            keys.push(from, key);
            i = s.space(key.end + 1);
            if s.at(i) != b':' {
                return fail(i, what::COLON);
            }
            i = s.space(i + 1);
            if depth == 1 {
                let (key_end, at) = (key.end as u32, i as u32);
                escaped_names |= key.escaped;
                out.members.push(Member {
                    key: from as u32,
                    key_end,
                    decoded: None,
                    from: at,
                    to: at,
                });
            }
            continue 'value;
        }
    }
}
