//! Pipeline steps that both the recorded cases and `tests/oracle.py` need.

use gw_prov_openai::portable_history;
use gw_types::{JsonText, PyStyle, Value, py_dumps};

/// Signed Gemini turns, made fit for another provider. The gateway does this for Chat requests
/// before any translator sees them, and leaves bridged Messages requests alone.
///
/// # Errors
/// The text of a 400.
pub fn portable(text: JsonText, family: &str) -> Result<JsonText, &'static str> {
    if !matches!(family, "openai" | "mistral") {
        return Ok(text);
    }
    let Some(Value::Array(mut messages)) = text.member_value("messages") else { return Ok(text) };
    let mut changed = vec![false; messages.len()];
    portable_history(&mut messages, &mut changed)?;
    if !changed.contains(&true) {
        return Ok(text);
    }
    let mut body = text.value();
    body.set("messages", Value::Array(messages));
    let body = py_dumps(&body, PyStyle::CompactUnicode).map_err(|_| "Expected valid JSON")?;
    JsonText::client(body.into()).map_err(|_| "Expected valid JSON")
}
