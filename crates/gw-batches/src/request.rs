//! Requests and replies of the Files and Batches routes, without a server. Ported from
//! `standalone_batches.py` and `validate_headers` in `resource_request.py`.

use crate::error::{Error, INVALID, Result, valid};
use crate::files::Purpose;
use crate::room::Held;
use crate::store::Page;
use crate::text::object;
use bytes::Bytes;
use gw_types::{PyStyle, Value, py_dumps};

/// What a client asks for. IDs are as they stand in the path, decoded.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum Action {
    Upload,
    ListFiles,
    File(String),
    Content(String),
    Delete(String),
    Create,
    ListBatches,
    Batch(String),
    Cancel(String),
}

impl Action {
    /// `None` if this crate doesn't serve the path. `Some(None)` for a wrong method, a 405.
    pub fn read(method: &str, path: &str) -> Option<Option<Self>> {
        let parts: Vec<&str> = path.strip_prefix("/v1/")?.split('/').collect();
        if parts.iter().any(|part| part.is_empty()) {
            return None;
        }
        let id = parts.get(1).map(|id| (*id).to_owned()).unwrap_or_default();
        Some(match (method, parts.as_slice()) {
            ("POST", ["files"]) => Some(Self::Upload),
            ("GET", ["files"]) => Some(Self::ListFiles),
            ("GET", ["files", _]) => Some(Self::File(id)),
            ("DELETE", ["files", _]) => Some(Self::Delete(id)),
            ("GET", ["files", _, "content"]) => Some(Self::Content(id)),
            ("POST", ["batches"]) => Some(Self::Create),
            ("GET", ["batches"]) => Some(Self::ListBatches),
            ("GET", ["batches", _]) => Some(Self::Batch(id)),
            ("POST", ["batches", _, "cancel"]) => Some(Self::Cancel(id)),
            (_, ["files" | "batches"] | ["files" | "batches", _])
            | (_, ["files", _, "content"] | ["batches", _, "cancel"]) => None,
            _ => return None,
        })
    }

    /// The path that a key's grants name.
    pub fn operation(&self) -> &'static str {
        match self {
            Self::Upload | Self::ListFiles => "/v1/files",
            Self::File(_) | Self::Delete(_) => "/v1/files/{file_id}",
            Self::Content(_) => "/v1/files/{file_id}/content",
            Self::Create | Self::ListBatches => "/v1/batches",
            Self::Batch(_) => "/v1/batches/{batch_id}",
            Self::Cancel(_) => "/v1/batches/{batch_id}/cancel",
        }
    }

    fn writes(&self) -> bool {
        matches!(self, Self::Upload | Self::Delete(_) | Self::Create | Self::Cancel(_))
    }

    fn lists(&self) -> bool {
        matches!(self, Self::ListFiles | Self::ListBatches)
    }
}

/// One request, authenticated and permitted by the caller of this crate.
#[derive(Clone, Debug)]
pub struct Request {
    /// The route.
    pub action: Action,
    /// After the question mark.
    pub query: Option<String>,
    /// All of them, in order and with repeats.
    pub headers: Vec<(String, Bytes)>,
}

const FORBIDDEN: [&str; 26] = [
    "openai-organization",
    "openai-project",
    "openai-beta",
    "openai-api-key",
    "x-api-key",
    "x-openai-api-key",
    "x-model",
    "x-provider",
    "x-route",
    "x-deployment",
    "x-forgebench-application",
    "x-forgebench-device-id",
    "x-forgebench-harness",
    "x-forgebench-fallback-models",
    "x-forgebench-fallbacks",
    "x-forgebench-funding",
    "x-forgebench-gateway-key",
    "x-forgebench-model",
    "x-forgebench-profile",
    "x-forgebench-project",
    "x-forgebench-paid-fallback-max-usd",
    "x-forgebench-provider-key",
    "x-forgebench-requested-model",
    "x-forgebench-route",
    "x-forgebench-smart-routing",
    "x-forgebench-task",
];

impl Request {
    /// Refuse options for routing and replay, and a write that an SDK marked as a repeat.
    pub(crate) fn validate(&self) -> Result<()> {
        let query = self.query.as_deref().unwrap_or_default();
        valid(self.action.lists() || query.is_empty())?;
        let mut seen: Vec<String> = Vec::new();
        for (name, value) in &self.headers {
            let name = name.to_ascii_lowercase().replace('_', "-");
            if name == "x-stainless-retry-count" && self.action.writes() {
                valid(value.as_ref() == b"0" && !seen.contains(&name))?;
            }
            valid(
                !FORBIDDEN.contains(&&*name)
                    && !name.starts_with("x-litellm-")
                    && !name.contains("idempotency"),
            )?;
            if name == "authorization"
                || name.starts_with("openai-")
                || name.starts_with("x-forgebench-")
            {
                valid(!seen.contains(&name) && !value.contains(&b','))?;
            }
            seen.push(name);
        }
        Ok(())
    }

    /// The media type, lowercase and without parameters.
    pub(crate) fn mime(&self) -> String {
        let value = self.header("content-type").unwrap_or_default();
        let text = String::from_utf8_lossy(value);
        text.split(';').next().unwrap_or_default().trim().to_ascii_lowercase()
    }

    pub(crate) fn header(&self, name: &str) -> Option<&[u8]> {
        self.headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_ref())
    }

    pub(crate) fn page(&self) -> Result<(Page, Purpose)> {
        let mut page = Page { limit: 20, after: None, ascending: false };
        let mut purpose = Purpose::Any;
        let mut seen = Vec::new();
        let query = self.query.as_deref().unwrap_or_default();
        for pair in query.split('&').filter(|pair| !pair.is_empty()) {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            let (name, value) = (unquote(name), unquote(value));
            valid(!seen.contains(&name))?;
            match (&*name, &*value) {
                ("limit", text) => {
                    let digits = text.bytes().all(|b| b.is_ascii_digit()) && !text.starts_with('0');
                    let limit = text.parse().ok().filter(|n| digits && (1..=100).contains(n));
                    page.limit = limit.ok_or(INVALID)?;
                }
                ("order", "asc") => page.ascending = true,
                ("order", "desc") => {}
                ("after", _) => page.after = Some(value),
                ("purpose", "batch") if self.action == Action::ListFiles => {
                    purpose = Purpose::Input;
                }
                ("purpose", "batch_output") if self.action == Action::ListFiles => {
                    purpose = Purpose::Result;
                }
                _ => return Err(INVALID),
            }
            seen.push(name);
        }
        Ok((page, purpose))
    }
}

/// `application/x-www-form-urlencoded` text.
fn unquote(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex = |at: usize| bytes.get(at).and_then(|b| char::from(*b).to_digit(16));
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while let Some(&b) = bytes.get(at) {
        let pair = if b == b'%' { hex(at + 1).zip(hex(at + 2)) } else { None };
        match pair.and_then(|(high, low)| u8::try_from(high << 4 | low).ok()) {
            Some(byte) => {
                out.push(byte);
                at += 2;
            }
            None => out.push(if b == b'+' { b' ' } else { b }),
        }
        at += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A complete answer.
#[derive(Debug)]
pub struct Reply {
    /// Status.
    pub status: u16,
    /// Without the length.
    pub headers: Vec<(&'static str, String)>,
    /// Whole body.
    pub body: Bytes,
    /// Keep the reply until its body is written. This counts its memory.
    pub(crate) memory: Option<Held>,
}

impl Reply {
    pub(crate) fn new(status: u16, mime: &str, body: Bytes) -> Self {
        let headers = vec![
            ("content-type", mime.to_owned()),
            ("cache-control", "no-store".to_owned()),
            ("x-should-retry", "false".to_owned()),
        ];
        Self { status, headers, body, memory: None }
    }

    pub(crate) fn json(value: &Value) -> Result<Self> {
        let text = py_dumps(value, PyStyle::CompactUnicode).map_err(|_| Error::Failed)?;
        Ok(Self::new(200, "application/json", text.into()))
    }

    /// The refusal that these routes send. Use it for the concurrency limit of a client too.
    pub fn error(error: &Error) -> Self {
        let status = error.status();
        let code = match status {
            400 => "invalid_request",
            403 => "permission_denied",
            404 => "not_found",
            409 => "conflict",
            413 => "request_too_large",
            429 => "rate_limit_exceeded",
            _ => "batch_unavailable",
        };
        let (code, message) = match error {
            Error::Budget(why) => (why.code.as_deref().unwrap_or(code), &*why.message),
            _ => (code, code),
        };
        let inner =
            object([("type", code.into()), ("code", code.into()), ("message", message.into())]);
        let text = py_dumps(&object([("error", inner)]), PyStyle::CompactUnicode);
        let mut reply = Self::new(status, "application/json", text.unwrap_or_default().into());
        if let Error::Refused(429, Some(seconds)) = error {
            reply.headers.push(("retry-after", seconds.clone()));
        }
        if let Error::Budget(why) = error {
            if !why.no_retry {
                reply.headers.retain(|(name, _)| *name != "x-should-retry");
            }
            reply.headers.extend(why.retry_after.clone().map(|seconds| ("retry-after", seconds)));
        }
        reply
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(action: Action, query: &str, headers: &[(&str, &'static str)]) -> Request {
        let headers =
            headers.iter().map(|(n, v)| ((*n).to_owned(), Bytes::from_static(v.as_bytes())));
        Request { action, query: Some(query.to_owned()), headers: headers.collect() }
    }

    #[test]
    fn routes() {
        let read = |method, path| Action::read(method, path);
        assert_eq!(read("GET", "/v1/files/a/content"), Some(Some(Action::Content("a".into()))));
        assert_eq!(read("POST", "/v1/batches/a/cancel"), Some(Some(Action::Cancel("a".into()))));
        for wrong in
            [("DELETE", "/v1/files"), ("DELETE", "/v1/batches/a"), ("GET", "/v1/batches/a/cancel")]
        {
            assert_eq!(read(wrong.0, wrong.1), Some(None));
        }
        for unknown in ["/v1/files/", "/v1/files/a/b", "/v1/batches/a/content", "/files", "/v1/x"] {
            assert_eq!(read("GET", unknown), None, "{unknown}");
        }
    }

    #[test]
    fn headers() {
        let fine =
            |action, headers: &[(&str, &'static str)]| request(action, "", headers).validate();
        assert!(fine(Action::Create, &[("X-Stainless-Retry-Count", "0")]).is_ok());
        assert!(fine(Action::ListFiles, &[("X-Stainless-Retry-Count", "1")]).is_ok());
        for headers in [
            &[("x-stainless-retry-count", "1")][..],
            &[("x-stainless-retry-count", "0"), ("X_Stainless_Retry_Count", "0")],
            &[("Idempotency-Key", "a")],
            &[("X_Api_Key", "a")],
            &[("authorization", "a"), ("Authorization", "a")],
            &[("x-forgebench-other", "a,b")],
            &[("x-litellm-tags", "a")],
        ] {
            assert_eq!(fine(Action::Create, headers), Err(INVALID), "{headers:?}");
        }
        assert!(request(Action::Create, "a", &[]).validate().is_err());
    }

    #[test]
    fn pages() {
        let page = |query| request(Action::ListFiles, query, &[]).page();
        assert_eq!(page("").map(|p| p.0.limit), Ok(20));
        let all = page("limit=100&order=asc&after=a%2Bb+c&purpose=batch_output");
        let wanted = Page { limit: 100, after: Some("a+b c".into()), ascending: true };
        assert_eq!(all, Ok((wanted, Purpose::Result)));
        for bad in [
            "limit=0",
            "limit=101",
            "limit=01",
            "limit=",
            "order=up",
            "x=1",
            "limit=1&limit=1",
            "purpose=vision",
            "limit=%2B5",
        ] {
            assert_eq!(page(bad), Err(INVALID), "{bad}");
        }
        assert!(request(Action::ListBatches, "purpose=batch", &[]).page().is_err());
    }
}
