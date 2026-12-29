//! Finds the end of a string in JSON that a strict parser has already accepted.
//!
//! The translators read a request again for its structure. Long prompts hold many quotes and
//! escapes, and a search that stops at each of them costs more than the first parse did.

/// Where a string ends.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StringEnd {
    /// Index of the closing quote.
    pub quote: usize,
    /// The string holds a backslash.
    pub escaped: bool,
}

/// The end of the string whose first byte after the opening quote is `from`.
///
/// Only for text that passed `JsonText`: escapes and control characters are not checked. `None`
/// if the string doesn't end.
#[inline]
pub fn string_end(text: &[u8], from: usize) -> Option<StringEnd> {
    let mut at = from;
    // Most strings are names or short values.
    for _ in 0..3 {
        let Some(word) = text.get(at..).and_then(|rest| rest.first_chunk()) else { break };
        let word = u64::from_le_bytes(*word);
        let (quotes, slashes) = (equal(word, b'"'), equal(word, b'\\'));
        if slashes != 0 {
            break;
        }
        if quotes != 0 {
            return Some(StringEnd {
                quote: at + quotes.trailing_zeros() as usize / 8,
                escaped: false,
            });
        }
        at += 8;
    }
    long(text, at)
}

/// The top bit of each byte that is `c`. Exact in every byte.
fn equal(word: u64, c: u8) -> u64 {
    const LOW: u64 = u64::from_ne_bytes([0x7f; 8]);
    let x = word ^ u64::from_ne_bytes([c; 8]);
    !(((x & LOW) + LOW) | x | LOW)
}

/// `at` is not inside an escape, and no backslash came before it.
fn long(text: &[u8], mut at: usize) -> Option<StringEnd> {
    const ODD: u64 = 0xaaaa_aaaa_aaaa_aaaa;
    let mut escaped = false;
    // One if the first byte of the block belongs to an escape.
    let mut carry = 0;
    while let Some(block) = text.get(at..).and_then(|rest| rest.first_chunk::<64>()) {
        let mut quotes = bits(block, b'"');
        let slashes = bits(block, b'\\');
        if slashes | carry != 0 {
            // The bytes after a backslash that isn't itself escaped, without a branch on where
            // they are.
            let starts = slashes & !carry;
            let ends = ((starts << 1) | ODD).wrapping_sub(starts) ^ ODD;
            quotes &= !(ends ^ (slashes | carry));
            carry = (ends & slashes) >> 63;
        }
        if quotes != 0 {
            let first = quotes.trailing_zeros();
            escaped |= slashes & ((1 << first) - 1) != 0;
            return Some(StringEnd { quote: at + first as usize, escaped });
        }
        escaped |= slashes != 0;
        at += 64;
    }
    at += carry as usize;
    loop {
        match text.get(at)? {
            b'"' => return Some(StringEnd { quote: at, escaped }),
            b'\\' => {
                escaped = true;
                at += 2;
            }
            _ => at += 1,
        }
    }
}

/// Bit N tells whether byte N is `c`. Both steps compile to vector instructions.
#[inline(always)]
fn bits(block: &[u8; 64], c: u8) -> u64 {
    let mut marks = [0u8; 64];
    for (i, (mark, byte)) in marks.iter_mut().zip(block).enumerate() {
        *mark = u8::from(*byte == c).wrapping_neg() & (1 << (i & 7));
    }
    let (words, _) = marks.as_chunks::<8>();
    words.iter().enumerate().fold(0, |all, (i, word)| {
        // The product's top byte is the sum of all eight bytes, each of them another bit.
        let sum = u64::from_le_bytes(*word).wrapping_mul(u64::from_ne_bytes([1; 8])) >> 56;
        all | sum << (8 * i)
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn slow(text: &[u8], mut at: usize) -> Option<StringEnd> {
        let mut escaped = false;
        loop {
            match text.get(at)? {
                b'"' => return Some(StringEnd { quote: at, escaped }),
                b'\\' => (escaped, at) = (true, at + 2),
                _ => at += 1,
            }
        }
    }

    #[test]
    fn same_as_one_byte_at_a_time() {
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for round in 0..200_000 {
            let size = next(if round % 4 == 0 { 400 } else { 90 });
            // From rare to dense, with bytes that differ from the two in one bit.
            let dense = 2 + next(60);
            let pick = b"\\\\\"\\\\\\\"#]\x5e\x22\xa2\xdc\x00\xff";
            let text: Vec<u8> = (0..size)
                .map(
                    |_| if next(dense) < 2 { pick[next(pick.len() as u64) as usize] } else { b'a' },
                )
                .collect();
            for from in [0, next(20) as usize] {
                assert_eq!(string_end(&text, from), slow(&text, from), "{text:?} {from}");
            }
        }
    }

    #[test]
    fn runs_of_backslashes_over_every_edge() {
        for before in 0..140 {
            for slashes in 0..140 {
                let mut text = vec![b'a'; before];
                text.extend(vec![b'\\'; slashes]);
                text.extend(b"\"b\"");
                assert_eq!(string_end(&text, 0), slow(&text, 0), "{before} {slashes}");
            }
        }
        assert_eq!(string_end(b"", 0), None);
        assert_eq!(string_end(b"\"", 9), None);
    }
}
