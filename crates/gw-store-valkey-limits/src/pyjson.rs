//! `json.dumps(..., separators=(",", ":"))` with Python's text for every value.
//!
//! A stand-in for `gw_json::py_dumps`. Policies and fingerprints are compared as digests of
//! this text, so one different character would split the two gateways.
use std::fmt::Write;

#[derive(Clone, PartialEq, Debug)]
pub enum Value {
    Null,
    Bool(bool),
    /// The number's source text, valid JSON.
    Number(String),
    String(String),
    Array(Vec<Value>),
    Object(Vec<(String, Value)>),
}

impl Value {
    pub fn text(text: &str) -> Self {
        Self::String(text.to_owned())
    }
    pub fn int(value: u64) -> Self {
        Self::Number(value.to_string())
    }
}

/// A number JSON text cannot hold, such as `1e999`. Python answers 400.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NotFinite;

/// The canonical text of a replay fingerprint: compact, ASCII, `sort_keys`, no NaN.
pub fn canonical(value: &Value) -> Result<String, NotFinite> {
    let mut out = String::new();
    write_value(&mut out, value, true)?;
    Ok(out)
}

/// The same without sorting.
pub fn compact(value: &Value) -> Result<String, NotFinite> {
    let mut out = String::new();
    write_value(&mut out, value, false)?;
    Ok(out)
}

fn write_value(out: &mut String, value: &Value, sort: bool) -> Result<(), NotFinite> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(text) => write_number(out, text)?,
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_value(out, item, sort)?;
            }
            out.push(']');
        }
        Value::Object(members) => {
            let mut members: Vec<_> = members.iter().collect();
            if sort {
                // UTF-8 order is code point order, as in Python.
                members.sort_by(|a, b| a.0.cmp(&b.0));
            }
            out.push('{');
            for (i, (key, item)) in members.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_string(out, key);
                out.push(':');
                write_value(out, item, sort)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{unit:04x}");
                }
            }
        }
    }
    out.push('"');
}

fn write_number(out: &mut String, text: &str) -> Result<(), NotFinite> {
    if !text.contains(['.', 'e', 'E']) {
        // An integer of any size. Python has no negative zero here.
        out.push_str(if text == "-0" { "0" } else { text });
        return Ok(());
    }
    let value: f64 = text.parse().map_err(|_| NotFinite)?;
    if !value.is_finite() {
        return Err(NotFinite);
    }
    // Rust finds the fewest digits that read back equal, as repr() does. When two such texts
    // are equally near, Rust takes the larger and Python the even one: 2**-25 ends in 2, not 3.
    // Rounding to the same length is exact and ties to even, but may miss at a power of two.
    let shortest = format!("{value:e}");
    let places = shortest.bytes().take_while(|b| *b != b'e').filter(u8::is_ascii_digit).count();
    let rounded = format!("{value:.*e}", places.saturating_sub(1));
    let science = if rounded.parse() == Ok(value) { rounded } else { shortest };
    let (digits, exponent) = science.split_once('e').ok_or(NotFinite)?;
    let exponent: i32 = exponent.parse().map_err(|_| NotFinite)?;
    if (-4..16).contains(&exponent) {
        let (sign, digits) = digits.strip_prefix('-').map_or(("", digits), |rest| ("-", rest));
        let digits = digits.replace('.', "");
        // Digits before the point.
        let whole = usize::try_from(exponent + 1).unwrap_or(0);
        out.push_str(sign);
        if whole == 0 {
            let _ = write!(out, "0.{:0>1$}", "", exponent.unsigned_abs() as usize - 1);
            out.push_str(&digits);
        } else if digits.len() > whole {
            let _ = write!(out, "{}.{}", &digits[..whole], &digits[whole..]);
        } else {
            let _ = write!(out, "{digits:0<whole$}.0");
        }
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        let _ = write!(out, "{digits}e{sign}{:02}", exponent.unsigned_abs());
    }
    Ok(())
}
