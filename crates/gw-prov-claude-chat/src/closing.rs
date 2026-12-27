//! Finds the end of a string in JSON that was already checked.
//!
//! Long texts are full of escaped quotes and line ends. A search that stops at each of them takes
//! longer than everything else together. This one looks at 64 bytes at once and stops only where
//! the string may end.

/// The most bytes of a string that are looked at one word at a time first. Names are short.
const SHORT: usize = 32;

const ONES: u64 = 0x0101_0101_0101_0101;
const HIGH: u64 = 0x8080_8080_8080_8080;

/// The top bit of the first byte that is a quote or a backslash, and perhaps of later ones.
fn marks(word: u64) -> u64 {
    let zero = |x: u64| x.wrapping_sub(ONES) & !x & HIGH;
    zero(word ^ (ONES * u64::from(b'"'))) | zero(word ^ (ONES * u64::from(b'\\')))
}

/// Index of the closing quote of the string whose first byte, after its opening quote, is at
/// `start`. `None` if there is none.
pub(crate) fn closing_quote(b: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    while i < start + SHORT
        && let Some(word) = b.get(i..).and_then(|rest| rest.first_chunk::<8>())
    {
        let found = marks(u64::from_le_bytes(*word));
        if found == 0 {
            i += 8;
            continue;
        }
        i += found.trailing_zeros() as usize / 8;
        if b.get(i) == Some(&b'"') {
            return Some(i);
        }
        i += 2;
    }
    // `i` never stands at an escaped byte.
    loop {
        // After an escaped backslash the test below would take the next byte for escaped.
        while i > start && b.get(i - 1) == Some(&b'\\') {
            match b.get(i)? {
                b'"' => return Some(i),
                b'\\' => i += 2,
                _ => i += 1,
            }
        }
        let block = i.checked_sub(1).and_then(|before| b.get(before..)?.first_chunk::<65>());
        let Some(block) = block else { break };
        if !may_end(block) {
            // A backslash at the end belongs to the next byte.
            i += 64 + usize::from(block[64] == b'\\');
            continue;
        }
        let end = i + 64;
        while i < end {
            i += memchr::memchr2(b'"', b'\\', b.get(i..)?)?;
            if b.get(i) == Some(&b'"') {
                return Some(i);
            }
            i += 2;
        }
    }
    loop {
        i += memchr::memchr2(b'"', b'\\', b.get(i..)?)?;
        if b.get(i) == Some(&b'"') {
            return Some(i);
        }
        i += 2;
    }
}

/// Whether the last 64 bytes hold a quote without a backslash before it, or two backslashes in a
/// row, after which one can't tell. The compiler turns this into vector code.
#[inline]
fn may_end(block: &[u8; 65]) -> bool {
    let (before, bytes) = (&block[..64], &block[1..]);
    before.iter().zip(bytes).fold(0u8, |found, (before, byte)| {
        let slash = *before == b'\\';
        found | u8::from((*byte == b'"') & !slash) | u8::from((*byte == b'\\') & slash)
    }) != 0
}

#[cfg(test)]
mod tests {
    use super::closing_quote;

    fn slow(b: &[u8], mut i: usize) -> Option<usize> {
        loop {
            match b.get(i)? {
                b'"' => return Some(i),
                b'\\' => i += 2,
                _ => i += 1,
            }
        }
    }

    #[test]
    fn agrees_with_the_plain_search() {
        let mut x = 88_172_645_463_325_252_u64;
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        for round in 0..200_000 {
            let size = next(300) as usize;
            let (slashes, quotes) = (next(40) + 1, next(200) + 1);
            let text: Vec<u8> = (0..size)
                .map(|_| match (next(slashes), next(quotes)) {
                    (0, _) => b'\\',
                    (_, 0) => b'"',
                    _ => b"an ,\xc3"[next(5) as usize],
                })
                .collect();
            let start = next(size as u64 + 1) as usize;
            // The byte before a string is always its opening quote.
            let mut text = text;
            if start > 0 {
                text[start - 1] = b'"';
            }
            assert_eq!(closing_quote(&text, start), slow(&text, start), "{round} {start} {text:?}");
        }
    }
}
