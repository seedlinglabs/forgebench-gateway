//! Paths, unversioned aliases, health routes and local refusals, as in standalone_http.py and standalone.py.
use bytes::Bytes;

const UNVERSIONED: [&str; 21] = [
    "/chat/completions",
    "/embeddings",
    "/moderations",
    "/rerank",
    "/ocr",
    "/audio/speech",
    "/audio/transcriptions",
    "/images/generations",
    "/images/edits",
    "/models",
    "/responses",
    "/responses/input_tokens",
    "/responses/compact",
    "/files",
    "/batches",
    "/utils/supported_openai_params",
    "/key/info",
    "/model/info",
    "/model_group/info",
    "/utils/token_counter",
    "/cost/estimate",
];

/// `/v1` plus `path` if LiteLLM clients may leave out the version. The list is explicit, so a new management route is
/// never reachable outside an operator's `/v1` ingress rules by default.
pub fn versioned(path: &str) -> Option<String> {
    if path.starts_with("/v1/") || !(UNVERSIONED.contains(&path) || is_item(path)) {
        return None;
    }
    Some(format!("/v1{path}"))
}

/// Python's `/(?:models/.+|responses/[^/]+|files/[^/]+(?:/content)?|batches/[^/]+(?:/cancel)?)`, matched in full.
fn is_item(path: &str) -> bool {
    let one = |id: &str| !id.is_empty() && !id.contains('/');
    let with = |id: &str, tail: &str| one(id) || id.strip_suffix(tail).is_some_and(one);
    if let Some(id) = path.strip_prefix("/models/") {
        !id.is_empty() && !id.contains('\n')
    } else if let Some(id) = path.strip_prefix("/responses/") {
        one(id)
    } else if let Some(id) = path.strip_prefix("/files/") {
        with(id, "/content")
    } else if let Some(id) = path.strip_prefix("/batches/") {
        with(id, "/cancel")
    } else {
        false
    }
}

/// `urllib.parse.unquote`: valid `%XX` pairs become bytes, and the result is UTF-8 with replacement characters.
pub(crate) fn unquote(raw: &str) -> String {
    if !raw.contains('%') {
        return raw.to_owned();
    }
    let hex = |c: Option<&u8>| c.and_then(|c| char::from(*c).to_digit(16));
    let (bytes, mut out, mut i) = (raw.as_bytes(), Vec::with_capacity(raw.len()), 0);
    while let Some(&c) = bytes.get(i) {
        match (c, hex(bytes.get(i + 1)), hex(bytes.get(i + 2))) {
            (b'%', Some(a), Some(b)) => {
                out.push((a << 4 | b) as u8);
                i += 3;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn trimmed(path: &str) -> &str {
    path.trim_end_matches('/')
}

pub(crate) fn is_messages(path: &str) -> bool {
    matches!(trimmed(path), "/v1/messages" | "/v1/messages/count_tokens")
}

pub(crate) fn is_compact(path: &str) -> bool {
    matches!(trimmed(path), "/v1/responses/compact" | "/responses/compact")
}

/// What the health routes say.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Health {
    Starting,
    Healthy,
    Stopping,
}

pub(crate) struct Local {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

/// The answer of a health route, or `None` for any other path.
pub(crate) fn health(method: &str, route: &str, health: Health) -> Option<Local> {
    let stopping = (503, r#"{"status":"shutting_down"}"#);
    let (status, body) = match (route, health) {
        ("/healthz", _) => (200, r#"{"status":"ok"}"#),
        ("/health/liveliness" | "/health/liveness" | "/health/readiness", Health::Stopping) => {
            stopping
        }
        ("/health/liveliness" | "/health/liveness", _) => (200, r#""I'm alive!""#),
        ("/health/readiness", Health::Healthy) => {
            (200, r#"{"status":"healthy","db":"Not connected"}"#)
        }
        ("/health/readiness", Health::Starting) => (503, r#"{"status":"not_ready"}"#),
        _ => return None,
    };
    if method != "GET" {
        let mut refused = refusal(405, "Method Not Allowed", false);
        refused.headers.push(("allow".into(), "GET".into()));
        return Some(refused);
    }
    Some(Local { status, headers: json(), body: Bytes::from_static(body.as_bytes()) })
}

fn json() -> Vec<(String, String)> {
    vec![("content-type".into(), "application/json".into())]
}

/// A local refusal in the shape of standalone_http.py's `_refusal`. `message` must need no JSON escapes.
pub(crate) fn refusal(status: u16, message: &str, anthropic: bool) -> Local {
    let kind = match status {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        400..500 => "invalid_request_error",
        _ => "api_error",
    };
    let error = format!(r#""message":"{message}","type":"{kind}""#);
    let body = if anthropic {
        format!(r#"{{"type":"error","error":{{{error}}},"detail":"{message}"}}"#)
    } else {
        format!(r#"{{"error":{{{error},"param":null,"code":null}},"detail":"{message}"}}"#)
    };
    Local { status, headers: json(), body: body.into() }
}

pub(crate) fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        206 => "Partial Content",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        417 => "Expectation Failed",
        422 => "Unprocessable Content",
        424 => "Failed Dependency",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        529 => "Overloaded",
        _ => "Unknown",
    }
}
