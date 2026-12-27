//! Lengths of values as Python would print them, without printing them.

use crate::text::{Wide, count};
use gw_types::{Number, Value};

/// A text that `json.dumps(value, ensure_ascii=False)` would write.
#[derive(Default)]
struct Rendered {
    /// Characters.
    length: u64,
    wide: Wide,
    /// Copies of U+007F, which only the ASCII form escapes.
    deletes: u64,
}

/// Python's `json_tokens_and_ascii_size(render_json(value))`: the estimate for the readable form
/// and the length of the ASCII form.
pub(crate) fn json_tokens_and_ascii_size(value: &Value) -> (u64, u64) {
    let mut r = Rendered::default();
    r.value(value);
    (r.wide.tokens(r.length), ascii_size(r.length, r.deletes, &r.wide))
}

/// Six bytes for DEL and each character beyond ASCII, twelve above U+FFFF.
pub(crate) fn ascii_size(length: u64, deletes: u64, wide: &Wide) -> u64 {
    length + 5 * (deletes + wide.chars) + 6 * wide.supplementary
}

impl Rendered {
    fn value(&mut self, value: &Value) {
        match value {
            Value::Null | Value::Bool(true) => self.length += 4,
            Value::Bool(false) => self.length += 5,
            Value::Number(number) => self.length += number_len(number),
            Value::String(text) => self.string(text),
            Value::Array(items) => {
                self.length += 2 + 2 * (items.len() as u64).saturating_sub(1);
                for item in items {
                    self.value(item);
                }
            }
            Value::Object(members) => {
                self.length +=
                    2 + 2 * (members.len() as u64).saturating_sub(1) + 2 * members.len() as u64;
                for (key, member) in members {
                    self.string(key);
                    self.value(member);
                }
            }
        }
    }

    fn string(&mut self, text: &str) {
        let (chars, wide) = count(text);
        self.wide.add(&wide);
        let mut extra = 0;
        // Short blocks, so that the sums fit into bytes and the loops can use vectors.
        for block in text.as_bytes().chunks(32) {
            let (mut two, mut six, mut deletes) = (0u8, 0u8, 0u8);
            for &b in block {
                let short = matches!(b, b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12);
                two += u8::from(short);
                six += u8::from((b < 0x20) & !short);
                deletes += u8::from(b == 0x7f);
            }
            extra += u64::from(two) + 5 * u64::from(six);
            self.deletes += u64::from(deletes);
        }
        self.length += chars + 2 + extra;
    }
}

/// Characters of `repr` for an int or a float.
pub(crate) fn number_len(number: &Number) -> u64 {
    if number.is_int() {
        return if number.as_str() == "-0" { 1 } else { number.as_str().len() as u64 };
    }
    float_len(number.as_f64())
}

pub(crate) fn float_len(value: f64) -> u64 {
    // `Infinity` can't come from a parser that accepts what Python accepts.
    Number::from_f64(value).map_or(8, |n| n.as_str().len() as u64)
}

/// UTF-8 bytes of Python's `str(value)`.
pub(crate) fn str_len(value: &Value) -> u64 {
    match value {
        Value::String(text) => text.len() as u64,
        _ => repr_len(value),
    }
}

fn repr_len(value: &Value) -> u64 {
    match value {
        Value::Null | Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(number) => number_len(number),
        Value::String(text) => repr_str_len(text),
        Value::Array(items) => {
            2 + 2 * (items.len() as u64).saturating_sub(1) + items.iter().map(repr_len).sum::<u64>()
        }
        Value::Object(members) => {
            2 + 2 * (members.len() as u64).saturating_sub(1)
                + members.iter().map(|(k, v)| repr_str_len(k) + 2 + repr_len(v)).sum::<u64>()
        }
    }
}

fn repr_str_len(text: &str) -> u64 {
    let double = text.contains('\'') && !text.contains('"');
    2 + text
        .chars()
        .map(|c| match c {
            '\'' if !double => 2,
            '\\' | '\n' | '\r' | '\t' => 2,
            _ if crate::unicode::is_printable(c) => c.len_utf8() as u64,
            '\0'..='\u{ff}' => 4,
            '\0'..='\u{ffff}' => 6,
            _ => 10,
        })
        .sum::<u64>()
}

/// Python's truth value.
pub(crate) fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        // An integer beyond the range of a double gives an infinity here, which isn't zero.
        Value::Number(n) => n.as_f64() != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}
