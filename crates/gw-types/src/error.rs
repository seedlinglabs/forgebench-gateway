//! Section 10: one error type from the first check to the last byte.

use crate::{Dialect, Proof, PyStyle, Sent, Value, py_dumps};
use bytes::Bytes;
use std::fmt;

/// Where an error comes from. With the status, it decides the shape of the reply.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum ErrorKind {
    /// Bad input, refused locally by the server or the pipeline.
    Request,
    /// Refused by a translator before the send. Python shows only the message of these.
    Unsupported,
    /// No valid credential. With status 503: the key store can't answer.
    Auth,
    /// A grant is missing.
    Permission,
    /// Unknown route, alias or object.
    NotFound,
    /// Budget, minute, slot or pool limit, whether 403 or 429. `code` says which.
    Limit,
    /// A store or setting is unavailable.
    Unavailable,
    /// The provider answered with an error status.
    Provider,
    /// No usable answer: connect, read, deadline or a broken stream.
    Transport,
    /// A 2xx reply we can't pass on. It may already be billed.
    ReplyRejected,
}

/// A failed call.
///
/// Start from a constructor such as [`GatewayError::request`] and set the other fields.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct GatewayError {
    /// Source.
    pub kind: ErrorKind,
    /// `None` only for [`ErrorKind::Transport`]. Rendered as 502.
    pub status: Option<u16>,
    /// Safe to show. Already masked.
    pub message: String,
    /// The gateway's own code, or the provider's `code`, already checked against the
    /// allowed pattern.
    pub code: Option<String>,
    /// The request field at fault.
    pub param: Option<&'static str>,
    /// The provider's own `type`, already checked against the allowed pattern.
    pub provider_type: Option<String>,
    /// Already checked: seconds or an HTTP date.
    pub retry_after: Option<String>,
    /// Whether the provider can have seen the request.
    pub sent: Sent,
    /// What settlement may charge.
    pub proof: Proof,
    /// A plain JSON 429 without usage. The only error a pool may retry.
    pub unmetered_429: bool,
    /// The client must not send again: it could pay twice. Shown as `x-should-retry: false`, which
    /// the SDKs of OpenAI and Anthropic obey. [`ErrorKind::ReplyRejected`] always means it.
    pub no_retry: bool,
    /// The provider's own request ID, as [`AttemptCx::upstream_id`](crate::AttemptCx::upstream_id)
    /// gives it. Shown as `x-upstream-request-id`.
    pub upstream_id: Option<Box<str>>,
}

impl GatewayError {
    /// A local error before any send: `Sent::No` and `Proof::Unsent`.
    pub fn local(kind: ErrorKind, status: u16, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: Some(status),
            message: message.into(),
            code: None,
            param: None,
            provider_type: None,
            retry_after: None,
            sent: Sent::No,
            proof: Proof::Unsent,
            unmetered_429: false,
            no_retry: false,
            upstream_id: None,
        }
    }

    /// An error after a possible send: `Sent::Maybe` and `Proof::Unknown`.
    fn remote(kind: ErrorKind, status: Option<u16>, message: impl Into<String>) -> Self {
        Self { status, sent: Sent::Maybe, proof: Proof::Unknown, ..Self::local(kind, 0, message) }
    }

    /// 400: the request can't be served as it is.
    pub fn request(message: impl Into<String>) -> Self {
        Self::local(ErrorKind::Request, 400, message)
    }

    /// 400 from a translator: the provider can't serve this request.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::local(ErrorKind::Unsupported, 400, message)
    }

    /// 401 with the code `invalid_api_key`.
    pub fn auth(message: impl Into<String>) -> Self {
        Self { code: Some("invalid_api_key".into()), ..Self::local(ErrorKind::Auth, 401, message) }
    }

    /// 403.
    pub fn permission(message: impl Into<String>) -> Self {
        Self::local(ErrorKind::Permission, 403, message)
    }

    /// 404.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::local(ErrorKind::NotFound, 404, message)
    }

    /// 429 from one of the gateway's own limits.
    pub fn limit(code: &str, message: impl Into<String>) -> Self {
        Self { code: Some(code.into()), ..Self::local(ErrorKind::Limit, 429, message) }
    }

    /// Status 503. `sent` and `proof` start as unknown, because releasing money needs proof. Change
    /// them if it is certain that nothing was sent.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::remote(ErrorKind::Unavailable, Some(503), message)
    }

    /// The provider answered with this error status.
    pub fn provider(status: u16, message: impl Into<String>) -> Self {
        Self::remote(ErrorKind::Provider, Some(status), message)
    }

    /// No usable answer. Set `sent` and `proof` if it is certain that nothing was sent.
    pub fn transport(message: impl Into<String>) -> Self {
        Self::remote(ErrorKind::Transport, None, message)
    }

    /// A 2xx reply that can't be passed on. 502.
    pub fn reply_rejected(message: impl Into<String>) -> Self {
        Self::remote(ErrorKind::ReplyRejected, Some(502), message)
    }

    /// The status the client gets.
    pub fn http_status(&self) -> u16 {
        self.status.unwrap_or(502)
    }
}

impl fmt::Display for GatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "gateway HTTP {status}: {}", self.message),
            None => write!(f, "gateway unreachable: {}", self.message),
        }
    }
}
impl std::error::Error for GatewayError {}

/// A complete error response.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Rendered {
    /// Status.
    pub status: u16,
    /// Without `content-length`.
    pub headers: Vec<(&'static str, String)>,
    /// JSON.
    pub body: Bytes,
}

/// The reply for an error, in the client's dialect. It gives the same JSON as Python.
///
/// | Kind | Body |
/// | --- | --- |
/// | `Request`, `Auth`, `Permission`, `NotFound` | Error object with a type, plus `detail` |
/// | `Limit`, `Unavailable` | Error object with a type |
/// | `Unsupported` | Message only. For Anthropic clients an error object with a type |
/// | `Transport`, `ReplyRejected` | Message only |
/// | `Provider` | Message, and the provider's `code` and `type` if it sent them |
/// | code `tool_response_blocked` | Code and message, plus a type for Anthropic clients |
///
/// Google clients see only the text of local refusals. All else reads
/// "Gateway request failed".
pub fn render(error: &GatewayError, dialect: Dialect) -> Rendered {
    let status = error.http_status();
    let mut headers = Vec::new();
    // A key or a grant that isn't there now won't be there in a second. Some clients go on asking
    // for minutes. A store that can't be read (503) and limits are another matter.
    let refused =
        matches!((error.kind, status), (ErrorKind::Auth, 401) | (ErrorKind::Permission, 403));
    if error.no_retry || refused || error.kind == ErrorKind::ReplyRejected {
        headers.push(("x-should-retry", "false".to_owned()));
    }
    if matches!(error.kind, ErrorKind::Limit | ErrorKind::Unavailable | ErrorKind::Provider)
        && let Some(value) = &error.retry_after
    {
        headers.push(("retry-after", value.clone()));
    }
    if let Some(id) = &error.upstream_id {
        headers.push(("x-upstream-request-id", id.to_string()));
    }
    let body = match dialect {
        Dialect::Google => google_body(error, status),
        Dialect::OpenAi => body(error, status, false),
        Dialect::Anthropic => body(error, status, true),
    };
    // It can't fail: the tree is shallow and its only number is an integer.
    let text = py_dumps(&body, PyStyle::CompactUnicode).unwrap_or_default();
    Rendered { status, headers, body: text.into() }
}

/// Code of a reply that asked for a tool the caller may not use.
pub const TOOL_RESPONSE_BLOCKED: &str = "tool_response_blocked";

fn object<const N: usize>(members: [(&str, Value); N]) -> Value {
    Value::Object(members.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

fn body(error: &GatewayError, status: u16, anthropic: bool) -> Value {
    let message = Value::from(&*error.message);
    let code = error.code.as_deref().map(Value::from);
    let wrap = |inner| {
        if anthropic {
            object([("type", "error".into()), ("error", inner)])
        } else {
            object([("error", inner)])
        }
    };
    match error.kind {
        ErrorKind::ReplyRejected if error.code.as_deref() == Some(TOOL_RESPONSE_BLOCKED) => {
            let mut inner = object([("code", TOOL_RESPONSE_BLOCKED.into()), ("message", message)]);
            if anthropic {
                inner.set("type", "api_error".into());
            }
            wrap(inner)
        }
        // The SDK of Anthropic looks for both types.
        ErrorKind::Unsupported if anthropic => {
            wrap(object([("type", kind_of(status).into()), ("message", message)]))
        }
        ErrorKind::Unsupported | ErrorKind::Transport | ErrorKind::ReplyRejected => {
            object([("error", object([("message", message)]))])
        }
        ErrorKind::Provider => {
            let mut inner = object([("message", message)]);
            if let Some(code) = code {
                inner.set("code", code);
            }
            if let Some(kind) = &error.provider_type {
                inner.set("type", (&**kind).into());
            }
            // The SDK of Anthropic looks for the outer type before it reads the error.
            wrap(inner)
        }
        ErrorKind::Limit | ErrorKind::Unavailable => {
            let mut inner = refusal(error, status, message, anthropic);
            // Unlike other refusals, these show their code to Anthropic clients too.
            if let Some(code) = code {
                inner.set("code", code);
            }
            wrap(inner)
        }
        ErrorKind::Request | ErrorKind::Auth | ErrorKind::Permission | ErrorKind::NotFound => {
            let mut body = wrap(refusal(error, status, message.clone(), anthropic));
            body.set("detail", message);
            body
        }
    }
}

/// The type of an error of our own.
fn kind_of(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        0..500 => "invalid_request_error",
        _ => "api_error",
    }
}

fn refusal(error: &GatewayError, status: u16, message: Value, anthropic: bool) -> Value {
    let kind = kind_of(status);
    if anthropic {
        return object([("message", message), ("type", kind.into())]);
    }
    object([
        ("message", message),
        ("type", kind.into()),
        ("param", error.param.map_or(Value::Null, Value::from)),
        ("code", error.code.as_deref().map_or(Value::Null, Value::from)),
    ])
}

fn google_body(error: &GatewayError, status: u16) -> Value {
    let name = match status {
        400 => "INVALID_ARGUMENT",
        401 => "UNAUTHENTICATED",
        402 => "FAILED_PRECONDITION",
        403 => "PERMISSION_DENIED",
        404 => "NOT_FOUND",
        409 => "ABORTED",
        429 => "RESOURCE_EXHAUSTED",
        500 => "INTERNAL",
        502 | 503 => "UNAVAILABLE",
        504 => "DEADLINE_EXCEEDED",
        _ => "UNKNOWN",
    };
    let local = matches!(
        error.kind,
        ErrorKind::Request | ErrorKind::Auth | ErrorKind::Permission | ErrorKind::NotFound
    );
    let message = if local { &*error.message } else { "Gateway request failed" };
    object([(
        "error",
        object([
            ("code", u64::from(status).into()),
            ("message", message.into()),
            ("status", name.into()),
        ]),
    )])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn check(error: &GatewayError, dialect: Dialect, status: u16, body: &str) {
        let got = render(error, dialect);
        assert_eq!((got.status, std::str::from_utf8(&got.body).unwrap()), (status, body));
    }

    #[test]
    fn refusals() {
        let error = GatewayError::auth("Invalid gateway token");
        check(
            &error,
            Dialect::OpenAi,
            401,
            r#"{"error":{"message":"Invalid gateway token","type":"authentication_error","param":null,"code":"invalid_api_key"},"detail":"Invalid gateway token"}"#,
        );
        check(
            &error,
            Dialect::Anthropic,
            401,
            r#"{"type":"error","error":{"message":"Invalid gateway token","type":"authentication_error"},"detail":"Invalid gateway token"}"#,
        );
        check(
            &error,
            Dialect::Google,
            401,
            r#"{"error":{"code":401,"message":"Invalid gateway token","status":"UNAUTHENTICATED"}}"#,
        );
        check(
            &GatewayError::unsupported("no"),
            Dialect::OpenAi,
            400,
            r#"{"error":{"message":"no"}}"#,
        );
        check(
            &GatewayError::unsupported("no"),
            Dialect::Anthropic,
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"no"}}"#,
        );
        check(
            &GatewayError::unsupported("no"),
            Dialect::Google,
            400,
            r#"{"error":{"code":400,"message":"Gateway request failed","status":"INVALID_ARGUMENT"}}"#,
        );
    }

    #[test]
    fn only_a_refused_key_or_grant_is_final() {
        let last = [("x-should-retry", "false".to_owned())];
        let away = GatewayError::local(ErrorKind::Auth, 503, "Gateway authentication unavailable");
        let missing = GatewayError::local(ErrorKind::Limit, 403, "Gateway budget unavailable");
        for dialect in [Dialect::OpenAi, Dialect::Anthropic, Dialect::Google] {
            assert_eq!(render(&GatewayError::auth("no"), dialect).headers, last);
            assert_eq!(render(&GatewayError::permission("no"), dialect).headers, last);
            for other in
                [&away, &missing, &GatewayError::limit("c", "no"), &GatewayError::not_found("no")]
            {
                assert_eq!(render(other, dialect).headers, []);
            }
        }
    }

    #[test]
    fn limits() {
        let mut error = GatewayError::limit("budget_exceeded", "Spent");
        error.retry_after = Some("7".into());
        check(
            &error,
            Dialect::OpenAi,
            429,
            r#"{"error":{"message":"Spent","type":"rate_limit_error","param":null,"code":"budget_exceeded"}}"#,
        );
        check(
            &error,
            Dialect::Anthropic,
            429,
            r#"{"type":"error","error":{"message":"Spent","type":"rate_limit_error","code":"budget_exceeded"}}"#,
        );
        assert_eq!(render(&error, Dialect::Google).headers, [("retry-after", "7".to_owned())]);
        check(
            &GatewayError::unavailable("Down"),
            Dialect::OpenAi,
            503,
            r#"{"error":{"message":"Down","type":"api_error","param":null,"code":null}}"#,
        );
    }

    #[test]
    fn provider_and_broken_replies() {
        let mut error = GatewayError::provider(400, "bad “x”");
        check(&error, Dialect::OpenAi, 400, r#"{"error":{"message":"bad “x”"}}"#);
        error.code = Some("c".into());
        error.provider_type = Some("t".into());
        check(
            &error,
            Dialect::Anthropic,
            400,
            r#"{"type":"error","error":{"message":"bad “x”","code":"c","type":"t"}}"#,
        );
        error.upstream_id = Some("req_1".into());
        for dialect in [Dialect::OpenAi, Dialect::Anthropic, Dialect::Google] {
            let headers = render(&error, dialect).headers;
            assert_eq!(headers, [("x-upstream-request-id", "req_1".to_owned())]);
        }
        check(
            &GatewayError::transport("late"),
            Dialect::OpenAi,
            502,
            r#"{"error":{"message":"late"}}"#,
        );

        let mut blocked = GatewayError::reply_rejected("Tool response not permitted");
        assert_eq!(
            render(&blocked, Dialect::OpenAi).headers,
            [("x-should-retry", "false".to_owned())]
        );
        blocked.code = Some(TOOL_RESPONSE_BLOCKED.into());
        check(
            &blocked,
            Dialect::OpenAi,
            502,
            r#"{"error":{"code":"tool_response_blocked","message":"Tool response not permitted"}}"#,
        );
        check(
            &blocked,
            Dialect::Anthropic,
            502,
            r#"{"type":"error","error":{"code":"tool_response_blocked","message":"Tool response not permitted","type":"api_error"}}"#,
        );
    }

    #[test]
    fn only_local_errors_start_with_proof() {
        for error in
            [GatewayError::request(""), GatewayError::unsupported(""), GatewayError::limit("", "")]
        {
            assert_eq!((error.sent, error.proof), (Sent::No, Proof::Unsent));
        }
        for error in [
            GatewayError::unavailable(""),
            GatewayError::provider(400, ""),
            GatewayError::transport(""),
            GatewayError::reply_rejected(""),
        ] {
            assert_eq!((error.sent, error.proof), (Sent::Maybe, Proof::Unknown));
        }
    }
}
