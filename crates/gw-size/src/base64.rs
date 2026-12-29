//! CPython's `binascii.a2b_base64`, both modes. The two modes accept different texts, and what
//! they accept decides whether a size is known.

const NONE: u8 = 0xFF;
static TABLE: [u8; 256] = {
    let mut table = [NONE; 256];
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut i = 0;
    while i < alphabet.len() {
        table[alphabet[i] as usize] = i as u8;
        i += 1;
    }
    table
};

#[inline]
fn sextet(c: u8) -> u8 {
    TABLE.get(usize::from(c)).copied().unwrap_or(NONE)
}

struct Decoder {
    out: Vec<u8>,
    /// Characters of the current group of four.
    quad: u8,
    /// Bits left over from the last character.
    left: u8,
    pads: u8,
    padding: bool,
    done: bool,
}

impl Decoder {
    fn new(length: usize) -> Self {
        let out = Vec::with_capacity(length / 4 * 3 + 3);
        Self { out, quad: 0, left: 0, pads: 0, padding: false, done: false }
    }

    fn feed(&mut self, text: &[u8], strict: bool) -> Option<()> {
        let mut rest = text;
        while !self.done {
            if self.quad == 0 && (!self.padding || !strict) {
                while let Some((group, after)) = rest.split_first_chunk::<4>() {
                    let [a, b, c, d] = group.map(sextet);
                    if (a | b | c | d) & 0x80 != 0 {
                        break;
                    }
                    self.out.extend_from_slice(&[a << 2 | b >> 4, b << 4 | c >> 2, c << 6 | d]);
                    self.pads = 0;
                    rest = after;
                }
            }
            let Some((&c, after)) = rest.split_first() else { break };
            rest = after;
            if c == b'=' {
                self.padding = true;
                if strict && self.quad == 0 {
                    return None;
                }
                if self.quad >= 2 {
                    self.pads += 1;
                    if self.quad + self.pads >= 4 {
                        if strict && !rest.is_empty() {
                            return None;
                        }
                        self.done = true;
                    }
                }
                continue;
            }
            let v = sextet(c);
            if v == NONE {
                if strict {
                    return None;
                }
                continue;
            }
            if strict && self.padding {
                return None;
            }
            self.pads = 0;
            match self.quad {
                0 => {}
                1 => self.out.push(self.left << 2 | v >> 4),
                2 => self.out.push(self.left << 4 | v >> 2),
                _ => self.out.push(self.left << 6 | v),
            }
            self.left = v;
            self.quad = (self.quad + 1) % 4;
        }
        Some(())
    }

    fn finish(self) -> Option<Vec<u8>> {
        (self.done || self.quad == 0).then_some(self.out)
    }
}

/// `base64.b64decode(text + "=" * (-len(text) % 4))`: characters outside the alphabet are skipped.
/// `None` where Python raises, which includes any non-ASCII text.
pub(crate) fn decode_padded(text: &[u8]) -> Option<Vec<u8>> {
    if !text.is_ascii() {
        return None;
    }
    let mut decoder = Decoder::new(text.len());
    decoder.feed(text, false)?;
    let missing = text.len().wrapping_neg() % 4;
    decoder.feed("===".get(..missing)?.as_bytes(), false)?;
    decoder.finish()
}

/// `base64.b64decode(text, validate=True)`.
pub(crate) fn decode_strict(text: &[u8]) -> Option<Vec<u8>> {
    let mut decoder = Decoder::new(text.len());
    decoder.feed(text, true)?;
    decoder.finish()
}
