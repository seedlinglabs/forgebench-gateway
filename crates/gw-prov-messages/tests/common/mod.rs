//! What the pipeline and the provider client do around this crate, as far as its tests need it.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use gw_types::{GatewayError, Outcome, StreamStage};

/// Enough of the provider client to read these cases' error bodies.
pub fn provider_error(
    status: u16,
    headers: &[(String, String)],
    body: &[u8],
    key: &str,
) -> GatewayError {
    let text = String::from_utf8_lossy(body);
    let parsed: Option<serde_json::Value> = serde_json::from_str(&text).ok();
    let inner = parsed.as_ref().and_then(|p| p.get("error")).filter(|e| e.is_object());
    let find = |name: &str| inner.and_then(|e| e.get(name)).and_then(|v| v.as_str());
    let message = find("message").filter(|m| !m.is_empty()).map_or(text.to_string(), str::to_owned);
    let message = message.replace(key, "***");
    let mut error = GatewayError::provider(status, message);
    error.provider_type = find("type").map(str::to_owned);
    error.code = find("code").map(str::to_owned);
    let after = headers.iter().find(|(name, _)| name.eq_ignore_ascii_case("retry-after"));
    error.retry_after = after.map(|(_, value)| value.clone());
    error
}

/// A stream as the client and settlement saw it.
pub struct Streamed {
    pub body: Vec<u8>,
    pub clean: bool,
    pub outcome: Outcome,
}

/// The steps described in the crate's documentation. `Err` if nothing was written.
pub fn drive(
    mut stage: Box<dyn StreamStage>,
    chunks: &[Vec<u8>],
    complete: bool,
) -> Result<Streamed, GatewayError> {
    let mut body = Vec::new();
    let mut chunks = chunks.iter();
    let mut failure = None;
    for chunk in chunks.by_ref() {
        if let Err(error) = stage.feed(chunk, &mut body) {
            failure = Some(error);
            break;
        }
    }
    let mut unread = Vec::new();
    if failure.is_some() {
        // The limit counts network chunks too. What is left arrives here as one, so that the
        // cuts of a test don't decide it.
        let rest = chunks.by_ref().flatten().copied().collect::<Vec<_>>();
        let _ = stage.feed(&rest[..rest.len().min(64 * 1024)], &mut unread);
        if complete && chunks.as_slice().is_empty() {
            let _ = stage.finish(&mut unread);
        }
    } else if !complete {
        failure = Some(GatewayError::reply_rejected("ReadError: cut"));
    }
    assert!(unread.is_empty(), "a rejected stream wrote more");
    if failure.is_none() {
        match stage.finish(&mut body) {
            Ok(outcome) => return Ok(Streamed { body, clean: true, outcome }),
            Err(error) => failure = Some(error),
        }
    }
    let error = failure.unwrap();
    let checked =
        matches!(error.code.as_deref(), Some("tool_response_blocked" | "upstream_stream_failed"));
    if body.is_empty() && !checked {
        return Err(error);
    }
    let before = body.len();
    stage.failure(&error, &mut body);
    let clean = body.len() > before;
    let outcome = stage.finish(&mut unread).unwrap();
    assert!(unread.is_empty());
    Ok(Streamed { body, clean, outcome })
}
