//! Reads parts of JSON that a parser already accepted, without a tree.
//!
//! An embeddings reply can hold millions of numbers. On text that isn't JSON the results are
//! meaningless, but nothing here panics or loops forever.

use std::ops::Range;

/// The members or elements inside one object or array.
pub(super) struct Items<'a> {
    text: &'a [u8],
    at: usize,
}

fn byte(text: &[u8], at: usize) -> u8 {
    text.get(at).copied().unwrap_or(0)
}

fn space(text: &[u8], mut at: usize) -> usize {
    while matches!(byte(text, at), b' ' | b'\t' | b'\n' | b'\r') {
        at += 1;
    }
    at
}

fn string(text: &[u8], mut at: usize) -> usize {
    at += 1;
    while at < text.len() {
        match byte(text, at) {
            b'"' => return at + 1,
            b'\\' => at += 2,
            _ => at += 1,
        }
    }
    text.len()
}

/// The end of the value at `at`.
fn skip(text: &[u8], mut at: usize) -> usize {
    let mut depth = 0usize;
    while at < text.len() {
        match byte(text, at) {
            b'"' => at = string(text, at),
            b'{' | b'[' => {
                depth += 1;
                at += 1;
                continue;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                at += 1;
            }
            b',' | b':' | b' ' | b'\t' | b'\n' | b'\r' => {
                at += 1;
                continue;
            }
            _ => {
                while at < text.len()
                    && !matches!(byte(text, at), b',' | b'}' | b']' | b' ' | b'\t' | b'\n' | b'\r')
                {
                    at += 1;
                }
            }
        }
        if depth == 0 {
            return at;
        }
    }
    text.len()
}

impl<'a> Items<'a> {
    /// `value` is one JSON value without space around it. `None` if it isn't of this kind.
    fn open(value: &'a [u8], bracket: u8) -> Option<Self> {
        (value.first() == Some(&bracket)).then_some(Self { text: value, at: 1 })
    }

    fn next(&mut self) -> Option<Range<usize>> {
        let mut start = space(self.text, self.at);
        if byte(self.text, start) == b',' {
            start = space(self.text, start + 1);
        }
        if start >= self.text.len() || matches!(byte(self.text, start), b'}' | b']') {
            return None;
        }
        let end = skip(self.text, start);
        self.at = end;
        Some(start..end)
    }
}

/// The elements of an array.
pub(super) fn elements(value: &[u8]) -> Option<impl Iterator<Item = &[u8]>> {
    let mut items = Items::open(value, b'[')?;
    Some(std::iter::from_fn(move || items.next().and_then(|span| value.get(span))))
}

/// Quoted names and values of an object. A name with an escape stays escaped, so it won't be
/// recognised and the reply isn't stored.
pub(super) fn members(value: &[u8]) -> Option<impl Iterator<Item = (&[u8], &[u8])>> {
    let mut items = Items::open(value, b'{')?;
    Some(std::iter::from_fn(move || {
        let name = value.get(items.next()?)?;
        let colon = space(value, items.at);
        items.at = colon + 1;
        Some((name, value.get(items.next()?)?))
    }))
}
