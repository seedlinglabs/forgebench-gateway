use crate::scan::Scanner;
use std::fmt::{self, Write};

/// A JSON number as its source wrote it.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Number(Box<str>);

impl Number {
    /// `text` must already be a valid JSON number.
    pub(crate) fn checked(text: &str) -> Self {
        Self(text.into())
    }

    /// None unless all of `text` is one JSON number that a client may send: `1e999` is not.
    pub fn new(text: &str) -> Option<Self> {
        let end = Scanner::new(text.as_bytes()).number(0, true).ok()?;
        (end == text.len()).then(|| Self::checked(text))
    }

    /// The same as [`new`](Self::new).
    pub fn parse(text: &str) -> Option<Self> {
        Self::new(text)
    }

    /// The number as `repr` prints it. None for infinities and NaN.
    pub fn from_f64(value: f64) -> Option<Self> {
        let mut out = String::new();
        repr(value, &mut out).then(|| Self(out.into()))
    }

    /// The source text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True only for Python's `type(x) is int`: no dot, no exponent.
    pub fn is_int(&self) -> bool {
        !self.0.bytes().any(|c| matches!(c, b'.' | b'e' | b'E'))
    }

    /// The value of an integer from 0 to `u64::MAX`. `1.0` is not an integer.
    pub fn as_u64(&self) -> Option<u64> {
        if &*self.0 == "-0" { Some(0) } else { self.0.parse().ok() }
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.0.parse().ok()
    }

    /// The nearest double. Infinite when the number is too large for one.
    pub fn as_f64(&self) -> f64 {
        self.0.parse().unwrap_or(f64::NAN)
    }

    /// Appends what `json.dumps` prints. False if the number is infinite.
    pub(crate) fn dump(&self, out: &mut String) -> bool {
        if !self.is_int() {
            return repr(self.as_f64(), out);
        }
        out.push_str(if &*self.0 == "-0" { "0" } else { &self.0 });
        true
    }
}

macro_rules! from_integer {
    ($($t:ty)*) => {$(
        impl From<$t> for Number {
            fn from(value: $t) -> Self { Self(value.to_string().into()) }
        }
    )*};
}
from_integer!(u64 i64);

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Appends Python's `repr(value)`: the shortest digits that read back as the same double, the
/// closest of those, and on a tie the even one. Ryu picks the same digits. The standard library
/// does not: it prints 1148236556132831.25 with a final 3 instead of 2. Only the layout differs.
/// False if not finite.
fn repr(value: f64, out: &mut String) -> bool {
    if !value.is_finite() {
        return false;
    }
    if value.is_sign_negative() {
        out.push('-');
    }
    if value == 0.0 {
        out.push_str("0.0");
        return true;
    }
    let mut buffer = ryu::Buffer::new();
    let text = buffer.format_finite(value.abs());
    let (mantissa, exponent) = text.split_once('e').unwrap_or((text, "0"));
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let joined = [whole, fraction].concat();
    let digits = joined.trim_start_matches('0');
    // The power of ten of the first digit.
    let zeros = joined.len() - digits.len();
    let exponent = exponent.parse().unwrap_or(0) + whole.len() as i32 - 1 - zeros as i32;
    let (first, rest) = digits.trim_end_matches('0').split_at(1);
    match exponent {
        -4..0 => {
            out.push_str("0.");
            out.extend(std::iter::repeat_n('0', exponent.unsigned_abs() as usize - 1));
            out.push_str(first);
            out.push_str(rest);
        }
        0..16 => {
            let whole = exponent as usize;
            out.push_str(first);
            if rest.len() > whole {
                let (a, b) = rest.split_at(whole);
                out.push_str(a);
                out.push('.');
                out.push_str(b);
            } else {
                out.push_str(rest);
                out.extend(std::iter::repeat_n('0', whole - rest.len()));
                out.push_str(".0");
            }
        }
        _ => {
            out.push_str(first);
            if !rest.is_empty() {
                out.push('.');
                out.push_str(rest);
            }
            let sign = if exponent < 0 { '-' } else { '+' };
            let _ = write!(out, "e{sign}{:02}", exponent.unsigned_abs());
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_as_repr_does() {
        for (value, want) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.1, "0.1"),
            (123.456, "123.456"),
            (1e-4, "0.0001"),
            (1e-5, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1234567890123456.7, "1234567890123456.8"),
            (12345678901234567.0, "1.2345678901234568e+16"),
            (1e22, "1e+22"),
            (1e100, "1e+100"),
            (5e-324, "5e-324"),
            // Halfway between two shortest forms.
            (2f64.powi(-25), "2.9802322387695312e-08"),
            (4592946224531325.0 / 4.0, "1148236556132831.2"),
            (4592946224531327.0 / 4.0, "1148236556132831.8"),
            (f64::MAX, "1.7976931348623157e+308"),
        ] {
            assert_eq!(Number::from_f64(value).unwrap().as_str(), want);
        }
        assert_eq!(Number::from_f64(f64::NAN), None);
        assert_eq!(Number::from_f64(f64::INFINITY), None);
    }

    #[test]
    fn numbers_keep_their_kind() {
        let n = |t: &str| Number::parse(t).unwrap();
        assert!(n("1").is_int() && !n("1.0").is_int() && !n("1e0").is_int());
        assert_eq!((n("-0").as_u64(), n("-1").as_u64(), n("1.0").as_u64()), (Some(0), None, None));
        assert_eq!(
            (n("-7").as_i64(), n("18446744073709551615").as_u64()),
            (Some(-7), Some(u64::MAX))
        );
        assert_eq!(n("18446744073709551616").as_u64(), None);
        assert_eq!(Number::from(7u64), n("7"));
        for bad in ["", "-", "01", "1.", ".5", "+1", "1e", " 1", "1 ", "NaN", "inf", "1e999"] {
            assert_eq!(Number::parse(bad), None, "{bad}");
        }
    }
}
