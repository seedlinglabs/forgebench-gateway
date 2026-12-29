//! The client's own timeout and retry headers. They can only tighten the operator's settings.

use bytes::Bytes;

/// What a client asked for in LiteLLM's headers.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct ClientHints {
    /// Seconds for the whole call. Longer than the configured limit has no effect.
    pub timeout: Option<f64>,
    /// `x-litellm-num-retries: 0`. No second send and no second connection.
    pub no_retries: bool,
}

impl ClientHints {
    /// Read the headers. An invalid or repeated one is ignored, as in Python.
    pub fn read(headers: &[(String, Bytes)], stream: bool) -> Self {
        let own = stream.then(|| timeout(headers, "x-litellm-stream-timeout")).flatten();
        Self {
            timeout: own.or_else(|| timeout(headers, "x-litellm-timeout")),
            no_retries: single(headers, "x-litellm-num-retries").is_some_and(zero),
        }
    }
}

fn single<'a>(headers: &'a [(String, Bytes)], name: &str) -> Option<&'a str> {
    let mut found = headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name));
    let (_, value) = found.next()?;
    if found.next().is_some() {
        return None;
    }
    std::str::from_utf8(value).ok().map(|text| text.trim_matches([' ', '\t']))
}

fn unsigned(text: &str) -> &str {
    text.strip_prefix(['+', '-']).unwrap_or(text)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit())
}

fn zero(text: &str) -> bool {
    let text = unsigned(text);
    !text.is_empty() && text.bytes().all(|b| b == b'0')
}

/// Decimal seconds with an optional exponent. Python's `float` takes more, and refuses it here.
fn timeout(headers: &[(String, Bytes)], name: &str) -> Option<f64> {
    let text = single(headers, name)?;
    let (number, exponent) = match text.split_once(['e', 'E']) {
        Some((number, exponent)) => (number, Some(exponent)),
        None => (text, None),
    };
    let number = unsigned(number);
    let fine = match number.split_once('.') {
        None => digits(number),
        Some((whole, "")) => digits(whole),
        Some((whole, part)) => (whole.is_empty() || digits(whole)) && digits(part),
    };
    if !fine || !exponent.is_none_or(|exponent| digits(unsigned(exponent))) {
        return None;
    }
    text.parse::<f64>().ok().filter(|seconds| seconds.is_finite() && *seconds > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(pairs: &[(&str, &'static str)], stream: bool) -> ClientHints {
        let headers: Vec<_> = pairs
            .iter()
            .map(|(n, v)| ((*n).to_owned(), Bytes::from_static(v.as_bytes())))
            .collect();
        ClientHints::read(&headers, stream)
    }

    #[test]
    fn only_plain_positive_decimals_count() {
        for (text, want) in [
            ("5", Some(5.0)),
            (" +2.5\t", Some(2.5)),
            (".5e1", Some(5.0)),
            ("3.", Some(3.0)),
            ("0", None),
            ("-1", None),
            ("1e999", None),
            ("inf", None),
            ("nan", None),
            ("1_0", None),
            (".", None),
            ("1e", None),
            ("", None),
        ] {
            assert_eq!(read(&[("X-LiteLLM-Timeout", text)], false).timeout, want, "{text:?}");
        }
        assert_eq!(
            read(&[("x-litellm-timeout", "1"), ("x-litellm-timeout", "1")], false).timeout,
            None
        );
    }

    #[test]
    fn a_stream_falls_back_to_the_general_timeout() {
        let both = [("x-litellm-timeout", "9"), ("x-litellm-stream-timeout", "4")];
        assert_eq!(read(&both, true).timeout, Some(4.0));
        assert_eq!(read(&both, false).timeout, Some(9.0));
        let bad = [("x-litellm-timeout", "9"), ("x-litellm-stream-timeout", "x")];
        assert_eq!(read(&bad, true).timeout, Some(9.0));
    }

    #[test]
    fn only_zero_turns_retries_off() {
        for (text, want) in
            [("0", true), (" -00 ", true), ("1", false), ("", false), ("0.0", false)]
        {
            assert_eq!(
                read(&[("x-litellm-num-retries", text)], false).no_retries,
                want,
                "{text:?}"
            );
        }
    }
}
