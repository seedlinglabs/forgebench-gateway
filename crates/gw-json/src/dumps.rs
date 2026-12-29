use crate::masks::masks;
use crate::scan::fail;
use crate::value::Value;
use crate::{JsonError, MAX_JSON_DEPTH, what};

/// Exact copies of json.dumps. Floats print as repr() prints them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PyStyle {
    /// separators=(",", ":"), ASCII, sort_keys. Replay fingerprints, slot policies.
    CanonicalSorted,
    /// separators=(",", ":"), non-ASCII kept, sort_keys. Stored function digests.
    CanonicalSortedUnicode,
    /// separators=(",", ":"), ASCII. Scope names, terms, minute policies.
    Compact,
    /// Default separators ", " and ": ", ASCII. SQLite minute policy, key grants, tool arguments.
    Default,
    /// Default separators, non-ASCII kept. Prompt sizing.
    DefaultUnicode,
    /// separators=(",", ":"), non-ASCII kept. Provider bodies.
    CompactUnicode,
}

/// Room for a parsed value inside the envelopes that stores add.
const DUMP_DEPTH: usize = 2 * MAX_JSON_DEPTH;

struct Out {
    text: String,
    ascii: bool,
    sort: bool,
    comma: &'static str,
    colon: &'static str,
}

/// Fails for a number that overflows a double, as `allow_nan=False` does, and past 1,024 levels.
/// An object that repeats a key prints it twice. Parsed values never do.
pub fn py_dumps(value: &Value, style: PyStyle) -> Result<String, JsonError> {
    use PyStyle::*;
    let spaced = matches!(style, Default | DefaultUnicode);
    let mut out = Out {
        text: String::new(),
        ascii: matches!(style, CanonicalSorted | Compact | Default),
        sort: matches!(style, CanonicalSorted | CanonicalSortedUnicode),
        comma: if spaced { ", " } else { "," },
        colon: if spaced { ": " } else { ":" },
    };
    out.value(value, 1)?;
    Ok(out.text)
}

impl Out {
    fn value(&mut self, value: &Value, depth: usize) -> Result<(), JsonError> {
        if depth > DUMP_DEPTH && matches!(value, Value::Array(_) | Value::Object(_)) {
            return fail(0, what::DEPTH);
        }
        match value {
            Value::Null => self.text.push_str("null"),
            Value::Bool(true) => self.text.push_str("true"),
            Value::Bool(false) => self.text.push_str("false"),
            Value::Number(n) => {
                if !n.dump(&mut self.text) {
                    return fail(0, what::INFINITE);
                }
            }
            Value::String(text) => self.string(text),
            Value::Array(items) => {
                self.text.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.text.push_str(self.comma);
                    }
                    self.value(item, depth + 1)?;
                }
                self.text.push(']');
            }
            Value::Object(members) => {
                if self.sort {
                    // UTF-8 sorts by code point, as Python strings do.
                    let mut sorted: Vec<_> = members.iter().collect();
                    sorted.sort_by(|a, b| a.0.cmp(&b.0));
                    self.object(sorted.into_iter(), depth)?;
                } else {
                    self.object(members.iter(), depth)?;
                }
            }
        }
        Ok(())
    }

    fn object<'v>(
        &mut self,
        members: impl Iterator<Item = &'v (String, Value)>,
        depth: usize,
    ) -> Result<(), JsonError> {
        self.text.push('{');
        for (i, (key, value)) in members.enumerate() {
            if i > 0 {
                self.text.push_str(self.comma);
            }
            self.string(key);
            self.text.push_str(self.colon);
            self.value(value, depth + 1)?;
        }
        self.text.push('}');
        Ok(())
    }

    fn string(&mut self, text: &str) {
        let b = text.as_bytes();
        self.text.reserve(b.len() + 2);
        self.text.push('"');
        let mut from = 0;
        while from < b.len() {
            let at = next_special(b, from, self.ascii);
            self.text.push_str(text.get(from..at).unwrap_or_default());
            let Some(c) = text.get(at..).and_then(|t| t.chars().next()) else { break };
            from = at + c.len_utf8();
            match c {
                '"' => self.text.push_str("\\\""),
                '\\' => self.text.push_str("\\\\"),
                '\n' => self.text.push_str("\\n"),
                '\r' => self.text.push_str("\\r"),
                '\t' => self.text.push_str("\\t"),
                '\u{8}' => self.text.push_str("\\b"),
                '\u{c}' => self.text.push_str("\\f"),
                _ => {
                    for &mut unit in c.encode_utf16(&mut [0; 2]) {
                        self.text.push_str("\\u");
                        for shift in [12, 8, 4, 0] {
                            let digit = b"0123456789abcdef"[usize::from(unit >> shift & 15)];
                            self.text.push(char::from(digit));
                        }
                    }
                }
            }
        }
        self.text.push('"');
    }
}

/// Offset of the next byte that needs an escape, or the length.
fn next_special(b: &[u8], mut i: usize, ascii: bool) -> usize {
    if !ascii {
        while let Some(block) = b.get(i..).and_then(|rest| rest.first_chunk::<64>()) {
            let stop = masks(block).stop;
            if stop != 0 {
                return i + stop.trailing_zeros() as usize;
            }
            i += 64;
        }
    }
    let plain = |&c: &u8| c >= 0x20 && c != b'"' && c != b'\\' && (c < 0x7f || !ascii);
    let rest = b.get(i..).unwrap_or_default();
    i + rest.iter().position(|c| !plain(c)).unwrap_or(rest.len())
}
