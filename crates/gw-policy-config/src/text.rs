//! Python's rules for text and numbers, where Rust's differ.

use crate::json::Text;
use crate::tables::unicode;
use std::time::Duration;

/// A longer timeout is stored as this. It keeps deadline arithmetic from overflowing.
pub(crate) const LONGEST: Duration = Duration::from_secs(10 * 365 * 86_400);

fn within(ranges: &[(u32, u32)], c: char) -> bool {
    let code = c as u32;
    let after = ranges.partition_point(|&(first, _)| first <= code);
    after.checked_sub(1).and_then(|i| ranges.get(i)).is_some_and(|&(_, last)| code <= last)
}

/// `str.isspace` for one character.
pub(crate) fn is_space(c: char) -> bool {
    within(&unicode().space, c)
}

/// `str.strip`.
pub(crate) fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// `str.isprintable`.
pub(crate) fn is_printable(text: &str) -> bool {
    !text.chars().any(|c| within(&unicode().unprintable, c))
}

/// True if urllib refuses this character in a host name.
pub(crate) fn hides_delimiter(c: char) -> bool {
    within(&unicode().nfkc_delimiters, c)
}

/// `[!-~]+`
pub(crate) fn is_visible_ascii(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_graphic())
}

/// Non-empty, without NUL, and encodable as UTF-8.
pub(crate) fn is_text(text: &Text) -> bool {
    text.valid && !text.text.is_empty() && !text.text.contains('\0')
}

/// Text with something other than white space.
pub(crate) fn is_identifier(text: &Text) -> bool {
    is_text(text) && !strip(&text.text).is_empty()
}

/// The form in which Python's `int` and `float` read text: white space around it, any decimal
/// digits, and single underscores between digits. U+001C to U+001F don't count as space here.
fn number(raw: &str) -> Option<String> {
    let digits = &unicode().decimal;
    let mut out = String::with_capacity(raw.len());
    let mut last = None;
    let space = |c: char| if c.is_ascii() { matches!(c, '\t'..='\r' | ' ') } else { is_space(c) };
    let mut chars = raw
        .trim_matches(space)
        .chars()
        .map(|c| {
            if c.is_ascii() {
                return c;
            }
            let block = digits.iter().find(|(first, end)| (*first..=*end).contains(&(c as u32)));
            block
                .and_then(|(first, _)| char::from_digit((c as u32 - first) % 10, 10))
                .unwrap_or('?')
        })
        .peekable();
    while let Some(c) = chars.next() {
        if c == '_' {
            let between = last.is_some_and(|c: char| c.is_ascii_digit())
                && chars.peek().is_some_and(char::is_ascii_digit);
            if !between {
                return None;
            }
        } else {
            out.push(c);
        }
        last = Some(c);
    }
    Some(out)
}

/// `float(raw)`, or `None` for a `ValueError`.
pub(crate) fn float(raw: &str) -> Option<f64> {
    number(raw)?.parse().ok()
}

/// `int(raw)`, or `None` for a `ValueError`. Values outside `i64` become its nearest bound.
pub(crate) fn int(raw: &str) -> Option<i64> {
    let text = number(raw)?;
    let digits = text.strip_prefix(['+', '-']).unwrap_or(&text);
    if digits.is_empty() || digits.len() > 4300 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let bound = if text.starts_with('-') { i64::MIN } else { i64::MAX };
    Some(text.parse().unwrap_or(bound))
}

/// `seconds` must be positive.
pub(crate) fn duration(seconds: f64) -> Duration {
    let value = Duration::try_from_secs_f64(seconds).unwrap_or(LONGEST);
    value.clamp(Duration::from_nanos(1), LONGEST)
}

/// Bytes that all satisfy `inner`, with `edge` at both ends and a length in `length`.
fn shaped(
    text: &str,
    length: std::ops::RangeInclusive<usize>,
    edge: fn(u8) -> bool,
    inner: fn(u8) -> bool,
) -> bool {
    let bytes = text.as_bytes();
    length.contains(&bytes.len())
        && bytes.iter().all(|&b| inner(b))
        && bytes.first().is_some_and(|&b| edge(b))
        && bytes.last().is_some_and(|&b| edge(b))
}

fn alphanumeric(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

fn lower_or_digit(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

/// `[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]`
pub(crate) fn is_azure_resource(text: &str) -> bool {
    shaped(text, 2..=63, alphanumeric, |b| alphanumeric(b) || b == b'-')
}

/// The resource in a replica list. Lowercase, because it names an environment variable.
pub(crate) fn is_replica_resource(text: &str) -> bool {
    shaped(text, 2..=63, lower_or_digit, |b| lower_or_digit(b) || b == b'-')
}

/// `[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}`: Azure deployments and routing tags.
pub(crate) fn is_name(text: &str) -> bool {
    text.len() <= 64
        && text.starts_with(|c: char| c.is_ascii_alphanumeric())
        && text.bytes().all(|b| alphanumeric(b) || b"_.-".contains(&b))
}

/// `[a-zA-Z0-9_-][a-zA-Z0-9_:.-]{0,127}`
pub(crate) fn is_namespace(text: &str) -> bool {
    text.len() <= 128
        && text.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && text.bytes().all(|b| alphanumeric(b) || b"_:.-".contains(&b))
}

/// `[A-Za-z0-9_-]{1,64}`
pub(crate) fn is_function_name(text: &str) -> bool {
    (1..=64).contains(&text.len())
        && text.bytes().all(|b| alphanumeric(b) || b == b'_' || b == b'-')
}

/// `FORGEBENCH_DEPLOYMENT_KEY_[A-Z0-9_]{1,64}`
pub(crate) fn is_key_env(text: &str) -> bool {
    text.strip_prefix("FORGEBENCH_DEPLOYMENT_KEY_").is_some_and(|rest| {
        (1..=64).contains(&rest.len())
            && rest.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    })
}

fn letters(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_lowercase())
}

/// `[a-z]{2}(?:-[a-z]+){1,3}-[0-9]+`
pub(crate) fn is_mantle_region(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    match parts.as_slice() {
        [country, middle @ .., number] => {
            country.len() == 2
                && letters(country)
                && (1..=3).contains(&middle.len())
                && middle.iter().all(|part| letters(part))
                && !number.is_empty()
                && number.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

/// `[a-z]{2}(?:-gov)?-[a-z]{1,20}-[1-9]`
pub(crate) fn is_bedrock_region(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    match parts.as_slice() {
        [country, area, number] | [country, "gov", area, number] => {
            country.len() == 2
                && letters(country)
                && letters(area)
                && area.len() <= 20
                && matches!(number.as_bytes(), [b'1'..=b'9'])
        }
        _ => false,
    }
}

/// `[a-z]+-[a-z]+[1-9][0-9]*`
pub(crate) fn is_vertex_location(text: &str) -> bool {
    let Some((area, rest)) = text.split_once('-') else { return false };
    let number = rest.trim_start_matches(|c: char| c.is_ascii_lowercase());
    letters(area)
        && number.len() < rest.len()
        && number.starts_with(|c: char| ('1'..='9').contains(&c))
        && number.bytes().all(|b| b.is_ascii_digit())
}

/// A project ID of 6 to 30 characters, or a project number.
pub(crate) fn is_vertex_project(text: &str) -> bool {
    let id = text.starts_with(|c: char| c.is_ascii_lowercase())
        && shaped(text, 6..=30, lower_or_digit, |b| lower_or_digit(b) || b == b'-');
    let number = (1..=19).contains(&text.len())
        && !text.starts_with('0')
        && text.bytes().all(|b| b.is_ascii_digit());
    id || number
}

/// A DNS name with at least two labels. The last one starts with a letter.
pub(crate) fn is_host(text: &str) -> bool {
    let label = |part: &str, shortest| {
        shaped(part, shortest..=63, alphanumeric, |b| alphanumeric(b) || b == b'-')
    };
    let Some((rest, last)) = text.rsplit_once('.') else { return false };
    text.len() <= 253
        && last.starts_with(|c: char| c.is_ascii_alphabetic())
        && label(last, 2)
        && rest.split('.').all(|part| label(part, 1))
}

/// 32 lowercase hexadecimal digits.
pub(crate) fn is_ledger_id(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The shape of a Fernet key: `[A-Za-z0-9_-]{43}=`.
pub(crate) fn is_fernet_key(text: &str) -> bool {
    text.len() == 44
        && text
            .strip_suffix('=')
            .is_some_and(|rest| rest.bytes().all(|b| alphanumeric(b) || b == b'_' || b == b'-'))
}

/// `MODEL-YYYY-MM-DD`
pub(crate) fn is_snapshot(text: &str, model: &str) -> bool {
    text.strip_prefix(model).is_some_and(|date| {
        date.len() == 11
            && date
                .bytes()
                .enumerate()
                .all(|(i, b)| if matches!(i, 0 | 5 | 8) { b == b'-' } else { b.is_ascii_digit() })
    })
}
