//! The local token counter behind `POST /v1/utils/token_counter` (`providers/token_counter.py`),
//! without its HTTP. It never authorizes or prices a call.

use crate::token_count::count_tokens;
use crate::tokenizer::{OfflineTokenizers, VocabularyError};
use crate::unicode::is_printable;
use gw_types::{JsonText, PyStyle, Value, py_dumps};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The largest body. Refuse more with 413 before parsing it.
pub const MAX_COUNT_BYTES: usize = 1 << 20;
const WORKERS: usize = 4;

/// A refusal: status and text for the client. 429 also needs `Retry-After: 1`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CountError {
    /// HTTP status.
    pub status: u16,
    /// Safe to show.
    pub message: &'static str,
}

fn refuse(status: u16, message: &'static str) -> CountError {
    CountError { status, message }
}

/// A checked request. The caller still has to check the alias against the caller's grants.
#[derive(Clone, PartialEq, Debug)]
pub struct CountRequest {
    /// Public model alias.
    pub alias: String,
    body: Value,
}

impl CountRequest {
    /// Check a body that was read under [`MAX_COUNT_BYTES`]. A query string is the caller's to
    /// refuse, with 400 and "Token counting does not accept query parameters".
    ///
    /// # Errors
    /// 400 or 413.
    pub fn parse(raw: &[u8]) -> Result<Self, CountError> {
        if raw.len() > MAX_COUNT_BYTES {
            return Err(refuse(413, "Token count input exceeds 1 MiB"));
        }
        let text = JsonText::client(raw.to_vec().into())
            .map_err(|_| refuse(400, "Invalid token count JSON"))?;
        let mut body = text.value();
        if body.as_object().is_none() {
            return Err(refuse(400, "Expected a token count object"));
        }
        let alias = body.get("model").and_then(Value::as_str).filter(|model| {
            // The space is the only white space that is printable.
            model.chars().any(|c| c != ' ')
                && model.chars().all(is_printable)
                && model.chars().count() <= 512
        });
        let Some(alias) = alias.map(str::to_owned) else {
            return Err(refuse(400, "Expected a model alias"));
        };
        if !matches!(body.remove("call_endpoint"), None | Some(Value::Bool(false))) {
            return Err(refuse(400, "Only local token counting is supported"));
        }
        Ok(Self { alias, body })
    }
}

/// Both vocabularies and four permits. One per process.
#[derive(Debug)]
pub struct TokenCounter {
    tokenizers: OfflineTokenizers,
    busy: AtomicUsize,
}

/// Gives its place back, also when a count is cut short by a panic.
struct Permit<'a>(&'a AtomicUsize);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

impl TokenCounter {
    /// Load from `FORGEBENCH_GATEWAY_TOKENIZER_DIR`, which has to be an absolute path.
    ///
    /// # Errors
    /// See [`OfflineTokenizers::load`].
    pub fn load(directory: &Path) -> Result<Self, VocabularyError> {
        Ok(Self { tokenizers: OfflineTokenizers::load(directory)?, busy: AtomicUsize::new(0) })
    }

    /// Count for the provider's own model name. This can take tens of milliseconds: run it on a
    /// blocking thread.
    ///
    /// # Errors
    /// 400 for a request it can't count, 429 if four counts are running.
    pub fn count(&self, request: &CountRequest, upstream_model: &str) -> Result<u64, CountError> {
        let before = self.busy.fetch_add(1, Ordering::Acquire);
        let _permit = Permit(&self.busy);
        if before >= WORKERS {
            return Err(refuse(429, "Token counter is busy"));
        }
        let encoding = self.tokenizers.for_model(upstream_model);
        count_tokens(&request.body, &|text| encoding.count(text))
            .map_err(|error| refuse(400, error.0))
    }

    /// The reply body. It goes out with `Cache-Control: private, no-store`.
    #[must_use]
    pub fn response(alias: &str, total: u64) -> Vec<u8> {
        let alias = Value::from(alias);
        let reply = Value::Object(vec![
            ("total_tokens".into(), total.into()),
            ("request_model".into(), alias.clone()),
            ("model_used".into(), alias),
            ("tokenizer_type".into(), "openai_tokenizer".into()),
            ("original_response".into(), Value::Null),
            ("error".into(), false.into()),
            ("error_message".into(), Value::Null),
            ("status_code".into(), Value::Null),
        ]);
        // It fails only for deep nesting and infinite numbers.
        py_dumps(&reply, PyStyle::CompactUnicode).unwrap_or_default().into_bytes()
    }
}
