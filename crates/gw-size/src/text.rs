//! Script-aware token estimates (`gateway_core/tokens.py`).

/// Accented Latin, six scripts, emoji and everything else.
pub(crate) const CLASSES: usize = 9;
/// Tokens per character of classes 1 to 8, in the order Python adds them.
const RATES: [f64; CLASSES - 1] = [0.818, 0.782, 0.274, 0.370, 0.358, 0.429, 1.781, 0.818];
const OTHER: u8 = 8;

/// Inclusive code point ranges and their class. Everything else is [`OTHER`].
const RANGES: [(u32, u32, u8); 22] = [
    (0x0080, 0x024F, 0),
    (0x1E00, 0x1EFF, 0),
    (0x3000, 0x30FF, 1),
    (0x3400, 0x4DBF, 1),
    (0x4E00, 0x9FFF, 1),
    (0xFF00, 0xFFEF, 1),
    (0x20000, 0x2FFFF, 1),
    (0x1100, 0x11FF, 2),
    (0x3130, 0x318F, 2),
    (0xAC00, 0xD7AF, 2),
    (0x0400, 0x052F, 3),
    (0x0600, 0x06FF, 4),
    (0x0750, 0x077F, 4),
    (0xFB50, 0xFDFF, 4),
    (0xFE70, 0xFEFF, 4),
    (0x0900, 0x097F, 5),
    (0x0E00, 0x0E7F, 6),
    (0x1F000, 0x1FAFF, 7),
    (0x2600, 0x27BF, 7),
    (0x2B00, 0x2BFF, 7),
    (0xFE0F, 0xFE0F, 7),
    (0x200D, 0x200D, 7),
];

fn slow_class(c: u32) -> u8 {
    let found = RANGES.iter().find(|(low, high, _)| (*low..=*high).contains(&c));
    found.map_or(OTHER, |(_, _, class)| *class)
}

/// The class of each block of 64 code points below U+10000, or [`MIXED`].
const MIXED: u8 = 255;
static BLOCKS: [u8; 1024] = {
    let mut table = [OTHER; 1024];
    let mut i = 0;
    while i < RANGES.len() {
        let (low, high, class) = RANGES[i];
        let mut block = low >> 6;
        while block <= high >> 6 && block < 1024 {
            let whole = low <= block << 6 && high >= (block << 6) + 63;
            table[block as usize] = if whole { class } else { MIXED };
            block += 1;
        }
        i += 1;
    }
    table
};

#[inline]
fn class_of(c: u32) -> u8 {
    match BLOCKS.get((c >> 6) as usize) {
        Some(&MIXED) | None => slow_class(c),
        Some(&class) => class,
    }
}

/// Non-ASCII characters by class.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub(crate) struct Wide {
    pub classes: [u64; CLASSES],
    /// Their sum.
    pub chars: u64,
    /// How many of them are above U+FFFF.
    pub supplementary: u64,
}

impl Wide {
    #[inline]
    pub fn add_char(&mut self, c: u32) {
        self.add_run(class_of(c), 1);
        self.supplementary += u64::from(c > 0xFFFF);
    }

    #[inline]
    fn add_run(&mut self, class: u8, count: u64) {
        if let Some(n) = self.classes.get_mut(usize::from(class)) {
            *n += count;
        }
        self.chars += count;
    }

    pub fn add(&mut self, other: &Self) {
        if other.chars > 0 {
            for (a, b) in self.classes.iter_mut().zip(other.classes) {
                *a += b;
            }
            self.chars += other.chars;
            self.supplementary += other.supplementary;
        }
    }

    /// Count the run of non-ASCII characters at the start of `text`. Returns its bytes and
    /// characters, or `None` if it isn't valid UTF-8.
    #[inline]
    pub fn run(&mut self, text: &[u8]) -> Option<(usize, u64)> {
        let (mut at, mut chars, before) = (0, 0, self.chars);
        // Text stays in one script for a while. Keep its count in a register.
        let mut class = OTHER;
        let mut rest = text;
        loop {
            let (c, size) = match *rest {
                [a @ 0xE0..=0xEF, b, c, ..] if (b & 0xC0) == 0x80 && (c & 0xC0) == 0x80 => {
                    let u = u32::from(a & 15) << 12 | u32::from(b & 63) << 6 | u32::from(c & 63);
                    if u < 0x800 || (0xD800..0xE000).contains(&u) {
                        return None;
                    }
                    (u, 3)
                }
                [a @ 0xC2..=0xDF, b, ..] if (b & 0xC0) == 0x80 => {
                    (u32::from(a & 31) << 6 | u32::from(b & 63), 2)
                }
                [a @ 0xF0..=0xF4, b, c, d, ..]
                    if (b & 0xC0) == 0x80 && (c & 0xC0) == 0x80 && (d & 0xC0) == 0x80 =>
                {
                    let u = u32::from(a & 7) << 18
                        | u32::from(b & 63) << 12
                        | u32::from(c & 63) << 6
                        | u32::from(d & 63);
                    if !(0x10000..0x11_0000).contains(&u) {
                        return None;
                    }
                    self.supplementary += 1;
                    (u, 4)
                }
                [0x80..=0xFF, ..] => return None,
                _ => break,
            };
            let next = class_of(c);
            if next != class {
                self.add_run(class, chars);
                (class, chars) = (next, 0);
            }
            chars += 1;
            at += size;
            rest = rest.get(size..)?;
        }
        self.add_run(class, chars);
        Some((at, self.chars - before))
    }

    /// The estimate for a text of `length` characters that holds these. The terms are added in
    /// Python's order, so both round alike.
    pub fn tokens(&self, length: u64) -> u64 {
        if self.chars == 0 {
            return ascii_tokens(length);
        }
        let mut total = (length - self.chars) as f64 / 4.5;
        let [latin, others @ ..] = self.classes;
        total += latin as f64 / 4.5;
        for (n, rate) in others.into_iter().zip(RATES) {
            total += n as f64 * rate;
        }
        (total.ceil() as u64).max(1)
    }
}

/// `ceil(length / 4.5)`.
#[inline]
pub(crate) fn ascii_tokens(length: u64) -> u64 {
    length.saturating_mul(2).div_ceil(9)
}

/// Characters of a text, and the non-ASCII ones by class.
pub(crate) fn count(text: &str) -> (u64, Wide) {
    let mut wide = Wide::default();
    if text.is_ascii() {
        return (text.len() as u64, wide);
    }
    let bytes = text.as_bytes();
    let (mut at, mut ascii) = (0, 0);
    while let Some(rest) = bytes.get(at..).filter(|rest| !rest.is_empty()) {
        let run = ascii_run(rest);
        ascii += run;
        // Always valid: the text is a `str`.
        let (size, _) = wide.run(rest.get(run..).unwrap_or_default()).unwrap_or_default();
        if run + size == 0 {
            break;
        }
        at += run + size;
    }
    (ascii as u64 + wide.chars, wide)
}

/// Bytes before the first non-ASCII one.
#[inline]
fn ascii_run(bytes: &[u8]) -> usize {
    let mut at = 0;
    while let Some(word) = bytes.get(at..).and_then(|rest| rest.first_chunk::<8>()) {
        let high = u64::from_le_bytes(*word) & 0x8080_8080_8080_8080;
        if high != 0 {
            return at + high.trailing_zeros() as usize / 8;
        }
        at += 8;
    }
    let rest = bytes.get(at..).unwrap_or_default();
    at + rest.iter().position(|b| *b >= 0x80).unwrap_or(rest.len())
}

/// Estimates a text that comes in pieces, without keeping it.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct PieceCount {
    length: u64,
    wide: Wide,
}

impl PieceCount {
    /// Add the next piece.
    pub fn add(&mut self, piece: &str) {
        let (length, wide) = count(piece);
        self.length += length;
        self.wide.add(&wide);
    }

    /// No fewer than the UTF-8 bytes of all pieces.
    #[must_use]
    pub fn bytes(&self) -> u64 {
        self.length + self.wide.chars * 3
    }

    /// [`estimate_tokens`] of all pieces together.
    #[must_use]
    pub fn tokens(&self) -> u64 {
        if self.length == 0 { 0 } else { self.wide.tokens(self.length) }
    }

    /// The same, with four ASCII characters to a token instead of four and a half, as OpenAI
    /// and others describe their own tokens. For what was written, not for what is held.
    #[must_use]
    pub fn written_tokens(&self) -> u64 {
        let ascii = self.length - self.wide.chars;
        // 1/4 - 1/4.5 = 1/36
        self.tokens() + ascii / 36
    }
}

/// Estimate the tokens of a text. Not a ceiling: that is the UTF-8 length. 0 only for "".
///
/// Python's `estimate_tokens`.
#[must_use]
pub fn estimate_tokens(text: &str) -> u64 {
    let (length, wide) = count(text);
    wide.tokens(length)
}

/// Python's `estimate_tokens_and_bytes`. The second number is the ceiling.
#[must_use]
pub fn estimate_tokens_and_bytes(text: &str) -> (u64, u64) {
    (estimate_tokens(text), text.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_agree_with_ranges() {
        for c in 0x80..0x11_0000 {
            assert_eq!(class_of(c), slow_class(c), "{c:x}");
        }
    }

    #[test]
    fn invalid_utf8_is_refused_like_std() {
        let mut x = 0x2545_F491_4F6C_DD1D_u64;
        for _ in 0..200_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let mut bytes = x.to_le_bytes();
            for b in &mut bytes {
                *b |= 0x80;
            }
            let size = 1 + (x >> 60) as usize % 5;
            let text = bytes.get(..size).unwrap_or_default();
            let ours = Wide::default().run(text).map(|(n, chars)| (n, chars as usize));
            let std = std::str::from_utf8(text).ok().map(|s| (s.len(), s.chars().count()));
            assert_eq!(ours, std, "{text:x?}");
        }
    }

    #[test]
    fn pieces_count_like_the_whole() {
        let text = "Der Hafen öffnet um 6 Uhr. 漢字 и русский 🙂 end".repeat(9);
        let mut pieces = PieceCount::default();
        assert_eq!((pieces.tokens(), pieces.written_tokens()), (0, 0));
        text.split_inclusive(' ').for_each(|piece| pieces.add(piece));
        assert_eq!(pieces.tokens(), estimate_tokens(&text));
        let mut plain = PieceCount::default();
        (0..400).for_each(|_| plain.add("a"));
        assert_eq!(plain.written_tokens(), 100);
    }

    #[test]
    fn small_texts() {
        for (text, tokens) in [("", 0), ("a", 1), ("hello world", 3), ("é", 1), ("漢字", 2)] {
            assert_eq!(estimate_tokens(text), tokens, "{text}");
        }
    }
}
