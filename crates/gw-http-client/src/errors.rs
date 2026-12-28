//! Errors that are safe to show. Ports `providers/errors.py` and parts of `gateway_core/errors.py`.

use bytes::Bytes;
use gw_types::{
    ErrorKind, Family, GatewayError, JsonText, Number, Proof, Secret, Sent, Value, mask,
};

/// Longest error body that is read, before and after decompression.
pub const MAX_ERROR_BODY: usize = 64 * 1024;
/// Shown instead of a body that is too long or can't be decoded. A prefix could end inside a
/// credential, where masking can't find it.
pub(crate) const OMITTED: &[u8] = b"Provider error body omitted";
const MAX_MESSAGE: usize = 2000;

/// Why no usable answer arrived. The names are those of httpx, so logs stay searchable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    PoolTimeout,
    ConnectTimeout,
    ConnectError,
    ProxyError,
    LocalProtocolError,
    RemoteProtocolError,
    WriteError,
    ReadError,
    ReadTimeout,
    DecodingError,
    ReplyTooLarge,
    /// The deadline of the whole call.
    TimeoutError,
}

#[derive(Clone, Debug)]
pub(crate) struct Fail {
    pub kind: Kind,
    pub detail: String,
}

impl Fail {
    pub fn new(kind: Kind, detail: impl Into<String>) -> Self {
        Self { kind, detail: detail.into() }
    }

    pub fn deadline() -> Self {
        Self::new(Kind::TimeoutError, "")
    }

    pub fn too_large() -> Self {
        Self::new(Kind::ReplyTooLarge, "Longer than this request allows")
    }

    fn text<'a>(&self, secrets: impl IntoIterator<Item = &'a str>) -> String {
        let name = format!("{:?}", self.kind);
        mask(
            &if self.detail.is_empty() { name } else { format!("{name}: {}", self.detail) },
            secrets,
        )
    }

    /// No 2xx had arrived.
    pub fn unanswered<'a>(
        &self,
        sent: Sent,
        secrets: impl IntoIterator<Item = &'a str>,
    ) -> GatewayError {
        let proof = if sent == Sent::No { Proof::Unsent } else { Proof::Unknown };
        GatewayError { sent, proof, ..GatewayError::transport(self.text(secrets)) }
    }

    /// The provider had accepted the request, so it may bill the lost reply.
    pub fn accepted<'a>(&self, secrets: impl IntoIterator<Item = &'a str>) -> GatewayError {
        GatewayError::reply_rejected(self.text(secrets))
    }
}

/// The provider answered, but not with a 2xx.
///
/// `headers` have lowercase names. `body` is complete and decoded. An error status
/// alone doesn't prove that nothing was billed. See [`too_busy`] for the answers that do.
pub fn provider_error<'a>(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    secrets: impl IntoIterator<Item = &'a str>,
) -> GatewayError {
    let secrets: Vec<&str> = secrets.into_iter().collect();
    let hide = |text: &str| mask(text, secrets.iter().copied());
    let raw = String::from_utf8_lossy(body).into_owned();
    let (message, fields) = error_parts(raw);
    let message: String = hide(&message).chars().take(MAX_MESSAGE).collect();
    let retry_after: Vec<&str> = headers
        .iter()
        .filter(|(name, _)| name == "retry-after")
        .map(|(_, value)| &**value)
        .collect();
    let retry_after = public_retry_after(&hide(&retry_after.join(", ")));
    // The provider knows better than any SDK when another try is useless or paid twice. Its
    // `true` is not passed on, because the gateway can know better still.
    let mut advice = headers.iter().filter(|(name, _)| name == "x-should-retry").peekable();
    let no_retry = advice.peek().is_some() && advice.all(|(_, value)| value == "false");
    if status < 400 {
        let message = format!("provider answered HTTP {status}: {message}");
        return GatewayError { retry_after, no_retry, ..GatewayError::provider(502, message) };
    }
    let field = |name: &str| {
        let value = fields.as_ref()?.get(name)?.as_str()?;
        // A masked credential must not become an identifier.
        (is_identifier(value) && hide(value) == value).then(|| value.to_owned())
    };
    GatewayError {
        code: field("code"),
        provider_type: field("type"),
        retry_after,
        unmetered_429: status == 429 && is_plain_rejection(body),
        no_retry,
        ..GatewayError::provider(status, message)
    }
}

/// Whether a complete error reply says that the provider is too busy and did nothing. Its hold is
/// released. `body` is complete and decoded.
///
/// - 429 and 529 from every provider, with any body.
/// - 503 only with a code that the provider's own documentation gives for this, see
///   [`BUSY_CODES`]. Something in between can answer 503 too, after the provider took the request.
/// - Never with usage in it, or if the body can't be read well enough to rule that out.
pub fn too_busy(family: Family, status: u16, body: &[u8]) -> bool {
    if !matches!(status, 429 | 503 | 529) || body == OMITTED {
        return false;
    }
    // Strict: of a repeated member the other one could be the usage.
    let Ok(json) = JsonText::client(Bytes::copy_from_slice(body)) else {
        let text = body.to_ascii_lowercase();
        let names = [&b"usage"[..], b"tokens\""];
        return status != 503
            && !names.iter().any(|name| text.windows(name.len()).any(|part| part == *name));
    };
    let json = json.value();
    let code = json.get("error").and_then(|error| error.get("code")).and_then(Value::as_str);
    let documented = code.is_some_and(|code| BUSY_CODES.contains(&(family.0, code)));
    !reports_usage(&json) && (status != 503 || documented)
}

/// `error.code` of a 503 that means "too busy", by the provider that was called itself. Add one
/// only from the provider's documentation, never from a message or for a compatible server.
const BUSY_CODES: &[(&str, &str)] = &[
    // The error guide at platform.openai.com, read on 28 December 2026.
    ("openai", "server_is_overloaded"),
];

/// Any counter, at any depth. A name with nothing in it reports nothing.
fn reports_usage(value: &Value) -> bool {
    match value {
        Value::Object(members) => members.iter().any(|(name, value)| {
            let name = name.to_ascii_lowercase();
            let counter = name.contains("usage") || name.ends_with("tokens");
            counter && !value.is_null() || reports_usage(value)
        }),
        Value::Array(items) => items.iter().any(reports_usage),
        _ => false,
    }
}

/// The provider reported a failure inside a 2xx reply, or sent one that can't be decoded.
pub fn stream_error<'a>(
    status: u16,
    detail: &str,
    secrets: impl IntoIterator<Item = &'a str>,
) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Provider,
        ..GatewayError::provider(status, mask(detail, secrets))
    }
}

fn is_identifier(text: &str) -> bool {
    text.len() <= 64
        && text.starts_with(|c: char| c.is_ascii_alphabetic())
        && text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// The message and the nested error object.
fn error_parts(raw: String) -> (String, Option<Value>) {
    let Ok(json) = JsonText::provider(Bytes::from(raw.clone())) else { return (raw, None) };
    let envelope = json.value();
    let error = envelope.get("error").filter(|e| e.as_object().is_some());
    if let Some(message) = error.and_then(|e| e.get("message")).filter(|m| truthy(m)) {
        return (python_str(message, false), error.cloned());
    }
    match envelope.get("message").and_then(Value::as_str) {
        Some(message) => (message.to_owned(), error.cloned()),
        None => (raw, error.cloned()),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// Python's `str(value)`, or `repr(value)` inside a list or dict.
fn python_str(value: &Value, nested: bool) -> String {
    let list =
        |items: Vec<String>, open: &str, close: &str| format!("{open}{}{close}", items.join(", "));
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.as_str() == "-0" => "0".into(),
        Value::Number(n) if n.is_int() => n.as_str().into(),
        Value::Number(n) => {
            Number::from_f64(n.as_f64()).map_or_else(String::new, |n| n.as_str().into())
        }
        Value::String(s) if !nested => s.clone(),
        Value::String(s) => {
            let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
            let mut out = String::from(quote);
            for c in s.chars() {
                match c {
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if c == '\\' || c == quote => out.extend(['\\', c]),
                    c if (c as u32) < 256 && c.is_control() || c == '\u{a0}' || c == '\u{ad}' => {
                        out.push_str(&format!("\\x{:02x}", c as u32));
                    }
                    c => out.push(c),
                }
            }
            out.push(quote);
            out
        }
        Value::Array(a) => list(a.iter().map(|v| python_str(v, true)).collect(), "[", "]"),
        Value::Object(o) => {
            let member = |(k, v): &(String, Value)| {
                format!("{}: {}", python_str(&Value::String(k.clone()), true), python_str(v, true))
            };
            list(o.iter().map(member).collect(), "{", "}")
        }
    }
}

/// Only a plain provider error may lead to a second billable attempt. Unknown fields, nested
/// objects or a mixed reply can carry usage.
fn is_plain_rejection(body: &[u8]) -> bool {
    let Ok(json) = JsonText::client(Bytes::copy_from_slice(body)) else { return false };
    let envelope = json.value();
    let Some(members) = envelope.as_object() else { return false };
    let known = |names: &[&str], members: &[(String, Value)]| {
        members.iter().all(|(k, _)| names.contains(&&**k))
    };
    known(&["type", "error", "request_id"], members)
        && envelope.get("type").is_none_or(|t| t.as_str() == Some("error"))
        && envelope.get("request_id").is_none_or(|id| id.as_str().is_some())
        && envelope.get("error").is_some_and(|error| {
            error.as_object().is_some_and(|members| {
                known(&["type", "message", "code", "param"], members)
                    && members.iter().all(|(_, v)| v.is_null() || v.as_str().is_some())
            }) && error.get("message").and_then(Value::as_str).is_some_and(|m| {
                !m.trim_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c))
                    .is_empty()
            })
        })
}

/// A `Retry-After` that may be shown to a client: up to ten digits, or an HTTP date.
pub fn public_retry_after(value: &str) -> Option<String> {
    let value = value.trim_matches([' ', '\t']);
    let digits = (1..=10).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit());
    (digits || http_date(value).is_some()).then(|| value.to_owned())
}

/// Seconds to wait from `now`, in Unix seconds. `None` if the value is not valid.
pub fn retry_delay(value: &str, now: f64) -> Option<u64> {
    let value = value.trim_matches([' ', '\t']);
    if (1..=10).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit()) {
        return value.parse().ok();
    }
    // Never negative, and a date is far inside the range of both types.
    http_date(value).map(|date| (date as f64 - now).ceil().max(0.0) as u64)
}

/// Unix seconds of the three date forms in RFC 9110. The weekday is not checked, as in Python.
fn http_date(text: &str) -> Option<i64> {
    const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
    const LONG: [&str; 7] =
        ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];
    const MONTHS: [&str; 12] =
        ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    fn number(text: &str, len: usize) -> Option<i64> {
        (text.len() == len && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())?
    }
    let part = |from: usize, to: usize| text.get(from..to);
    let (day, month, year, clock) = if let Some((weekday, rest)) = text.split_once(", ") {
        let rest = rest.strip_suffix(" GMT")?;
        let at = |from: usize, to: usize| rest.get(from..to);
        if DAYS.contains(&weekday) && rest.len() == 20 {
            if at(2, 3)? != " " || at(6, 7)? != " " || at(11, 12)? != " " {
                return None;
            }
            (number(at(0, 2)?, 2)?, at(3, 6)?, number(at(7, 11)?, 4)?, at(12, 20)?)
        } else if LONG.contains(&weekday) && rest.len() == 18 {
            if at(2, 3)? != "-" || at(6, 7)? != "-" || at(9, 10)? != " " {
                return None;
            }
            (number(at(0, 2)?, 2)?, at(3, 6)?, number(at(7, 9)?, 2)?, at(10, 18)?)
        } else {
            return None;
        }
    } else {
        if text.len() != 24
            || !DAYS.contains(&part(0, 3)?)
            || part(3, 4)? != " "
            || part(7, 8)? != " "
        {
            return None;
        }
        if part(10, 11)? != " " || part(19, 20)? != " " {
            return None;
        }
        let day = part(8, 10)?;
        let day = day.strip_prefix(' ').map_or_else(|| number(day, 2), |d| number(d, 1))?;
        (day, part(4, 7)?, number(part(20, 24)?, 4)?, part(11, 19)?)
    };
    let year = match year {
        0..=68 => year + 2000,
        69..=99 => year + 1900,
        _ => year,
    };
    let month = 1 + MONTHS.iter().position(|m| *m == month)? as i64;
    let mut clock = clock.split(':').map(|n| number(n, 2));
    let (hour, minute, second) = (clock.next()??, clock.next()??, clock.next()??);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let last = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if clock.next().is_some()
        || !(1..=last).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    // Days since 1970, counting years from March.
    let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = 365 * y + y / 4 - y / 100 + y / 400 + (153 * m + 2) / 5 + day - 1 - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// Everything to hide for one send.
pub(crate) fn all_secrets(target: &Secret, more: &[Secret]) -> Vec<Secret> {
    let mut all = Vec::with_capacity(more.len() + 1);
    all.push(target.clone());
    all.extend(more.iter().cloned());
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_fields() {
        let body =
            br#"{"error":{"message":"bad k-e-y","type":"invalid","code":"k-e-y","param":"x"}}"#;
        let e = provider_error(429, &[("retry-after".into(), " 7 ".into())], body, ["k-e-y"]);
        assert_eq!((e.status, &*e.message), (Some(429), "bad ***"));
        assert_eq!((e.provider_type.as_deref(), e.code), (Some("invalid"), None));
        assert_eq!((e.retry_after.as_deref(), e.unmetered_429), (Some("7"), true));
        assert_eq!((e.sent, e.proof), (Sent::Maybe, Proof::Unknown));
        let e = provider_error(302, &[], b"moved", []);
        assert_eq!((e.status, &*e.message), (Some(502), "provider answered HTTP 302: moved"));
        assert!(
            !provider_error(429, &[], br#"{"error":{"message":"x"},"usage":{}}"#, []).unmetered_429
        );
    }

    #[test]
    fn only_a_plain_false_is_passed_on() {
        let advice = |values: &[&str], status| {
            let header = |v: &&str| ("x-should-retry".to_owned(), (*v).to_owned());
            let headers: Vec<_> = values.iter().map(header).collect();
            provider_error(status, &headers, b"{}", []).no_retry
        };
        for status in [302, 400, 429, 500, 529] {
            assert!(advice(&["false"], status) && advice(&["false", "false"], status));
            for other in [&[][..], &["true"], &["False"], &["false, true"], &["0"], &[""]] {
                assert!(!advice(other, status), "{other:?}");
            }
            assert!(!advice(&["false", "true"], status));
        }
    }

    #[test]
    fn only_a_busy_provider_did_nothing() {
        const BUSY: &str = r#"{"error":{"message":"no","code":"server_is_overloaded"}}"#;
        let busy = [
            (
                "groq",
                429,
                r#"{"error":{"message":"You used 9 tokens, see your usage","code":429}}"#,
            ),
            ("groq", 429, r#"{"error":{"message":"slow"},"usage":null}"#),
            ("groq", 429, "slow down"),
            ("groq", 429, ""),
            ("anthropic", 529, r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
            ("openai", 503, BUSY),
        ];
        for (family, status, body) in busy {
            assert!(too_busy(Family(family), status, body.as_bytes()), "{family} {status} {body}");
        }
        let open = [
            ("openai", 400, BUSY),
            ("openai", 500, BUSY),
            ("openai", 502, ""),
            // Somebody else's 503, or one that OpenAI doesn't document.
            ("openai_compatible", 503, BUSY),
            ("azure", 503, BUSY),
            ("anthropic", 503, r#"{"type":"error","error":{"type":"overloaded_error"}}"#),
            ("openai", 503, r#"{"error":{"message":"server_is_overloaded","code":null}}"#),
            ("openai", 503, r#"{"error":{"message":"no","code":"Server_is_overloaded"}}"#),
            ("openai", 503, r#"{"error":{"message":"no","type":"server_is_overloaded"}}"#),
            ("openai", 503, r#"{"code":"server_is_overloaded"}"#),
            ("openai", 503, "server_is_overloaded"),
            ("openai", 503, ""),
            // Usage, or a body in which it can't be ruled out.
            ("groq", 429, r#"{"error":{"message":"slow"},"usage":{"input_tokens":3}}"#),
            ("groq", 429, r#"{"error":{"message":"slow","usage":{}}}"#),
            ("groq", 429, r#"{"error":{"message":"slow","details":[{"total_tokens":3}]}}"#),
            (
                "gemini",
                429,
                r#"{"error":{"message":"slow"},"usageMetadata":{"promptTokenCount":3}}"#,
            ),
            ("openai", 429, r#"{"error":{"usage":1},"error":{"message":"slow"}}"#),
            ("openai", 429, "data: {\"usage\":{\"total_tokens\":3}}\n\n"),
            ("openai", 429, r#"{"error":{"message":"slow"},"input_tokens": 3"#),
            ("openai", 503, r#"{"error":{"code":"server_is_overloaded"},"usage":{"n":1}}"#),
            ("openai", 429, "Provider error body omitted"),
        ];
        for (family, status, body) in open {
            assert!(!too_busy(Family(family), status, body.as_bytes()), "{family} {status} {body}");
        }
    }

    #[test]
    fn retry_dates() {
        for date in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(retry_delay(date, 784_111_776.5), Some(1), "{date}");
            assert_eq!(retry_delay(date, 9e9), Some(0));
        }
        for bad in [
            "",
            "-1",
            "12345678901",
            "Sun, 31 Feb 2024 00:00:00 GMT",
            "é, 06 Nov 1994 08:49:37 GMT",
        ] {
            assert_eq!(public_retry_after(bad), None, "{bad}");
        }
    }
}
