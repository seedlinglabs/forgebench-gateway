//! Compacted windows: the request, the reply and the turn that continues from one. Ports
//! `response_compaction.py`.

use crate::json::{
    absent_or, absent_or_empty, absent_or_text, exactly, is_count, nonblank, only, some, text,
};
use crate::rules::{has_item_id, input_items};
use gw_types::Value;

pub(crate) const COULD_NOT_CONTINUE: &str = "OpenAI could not continue the compacted window";

/// Python raises `ValueError` here. The caller has the message for the client.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Invalid;

type Check<T = ()> = Result<T, Invalid>;

fn check(valid: bool) -> Check {
    if valid { Ok(()) } else { Err(Invalid) }
}

fn is_compaction(item: &Value) -> bool {
    text(item, "type") == Some("compaction")
}

/// Whether a request replays a compacted window.
pub(crate) fn is_continuation(body: &Value) -> bool {
    body.get("input").and_then(Value::as_array).is_some_and(|items| items.iter().any(is_compaction))
}

/// The opaque payloads of a validated window.
pub(crate) fn payloads(items: Option<&Value>) -> Vec<&str> {
    let items = items.and_then(Value::as_array).unwrap_or_default();
    items.iter().filter(|i| is_compaction(i)).filter_map(|i| text(i, "encrypted_content")).collect()
}

fn text_part(part: &Value, assistant: bool) -> bool {
    text(part, "text").is_some()
        && match text(part, "type") {
            Some("input_text") => exactly(part, &["type", "text"]),
            Some("output_text") => {
                assistant
                    && only(part, &["type", "text", "annotations", "logprobs"])
                    && absent_or_empty(part, "annotations")
                    && absent_or_empty(part, "logprobs")
            }
            _ => false,
        }
}

/// `full` is for messages in a reply, which must be complete.
fn message(item: &Value, full: bool) -> Check {
    let role = text(item, "role");
    let assistant = role == Some("assistant");
    check(
        only(item, &["type", "role", "content", "id", "status", "phase"])
            && absent_or(item, "type", "message")
            && matches!(role, Some("user" | "assistant" | "developer" | "system"))
            && absent_or(item, "status", "completed"),
    )?;
    check(!full && item.get("id").is_none() || has_item_id(item.get("id"), "msg_"))?;
    let content = item.get("content");
    let parts = content.and_then(Value::as_array);
    check(!full || item.get("type").and(item.get("status")).and(parts).is_some())?;
    check(
        !some(item.get("phase"))
            || assistant && matches!(text(item, "phase"), Some("commentary" | "final_answer")),
    )?;
    check(
        content.and_then(Value::as_str).is_some()
            || parts.is_some_and(|p| !p.is_empty() && p.iter().all(|p| text_part(p, assistant))),
    )
}

fn compaction(item: &Value) -> Check {
    check(
        only(item, &["type", "id", "encrypted_content", "created_by"])
            && text(item, "encrypted_content").is_some_and(|payload| !payload.is_empty())
            && (item.get("id").is_none() || has_item_id(item.get("id"), "cmp_"))
            && (!some(item.get("created_by")) || nonblank(item.get("created_by")).is_some()),
    )
}

fn window(items: &[Value], full: bool) -> Check {
    items.iter().try_for_each(|i| if is_compaction(i) { compaction(i) } else { message(i, full) })
}

/// Check input items and reduce them to their input form. The result holds the positions that
/// changed.
fn normalize(body: &mut Value) -> Check<Vec<usize>> {
    let items = input_items(body);
    window(items, false)?;
    let mut changed = Vec::new();
    for (i, item) in items.iter_mut().enumerate() {
        let edited = if is_compaction(item) {
            // OpenAI returns created_by but does not define it on input items.
            item.remove("created_by").is_some()
        } else {
            let id = item.remove("id").is_some();
            let phase = item.get("phase").is_some_and(Value::is_null);
            if phase {
                item.remove("phase");
            }
            id || phase
        };
        if edited {
            changed.push(i);
        }
    }
    Ok(changed)
}

/// Check a compaction request.
pub(crate) fn request(body: &mut Value) -> Check<Vec<usize>> {
    check(
        only(body, &["model", "input", "instructions", "service_tier"])
            && nonblank(body.get("model")).is_some()
            && absent_or_text(body, "instructions")
            && absent_or(body, "service_tier", "default"),
    )?;
    check(match body.get("input") {
        Some(Value::String(_)) => true,
        Some(Value::Array(items)) => !items.is_empty(),
        _ => false,
    })?;
    normalize(body)
}

/// Check a text turn that replays a window. The common options were checked before.
pub(crate) fn continuation(body: &mut Value) -> Check<Vec<usize>> {
    let tools = ["tools", "tool_choice", "parallel_tool_calls", "max_tool_calls"];
    check(
        body.get("store") == Some(&Value::Bool(false))
            && tools.iter().all(|name| body.get(name).is_none())
            && absent_or_text(body, "instructions"),
    )?;
    normalize(body)
}

/// Check a compaction reply: its identity and a self-contained text window.
pub(crate) fn reply(body: &Value) -> Check {
    check(
        text(body, "object") == Some("response.compaction")
            && absent_or(body, "status", "completed")
            && nonblank(body.get("id")).is_some()
            && body.get("created_at").is_some_and(is_count)
            && !some(body.get("error"))
            // Python fails to look up such a type while it settles.
            && !matches!(body.get("type"), Some(Value::Array(_) | Value::Object(_))),
    )?;
    let output = body.get("output").and_then(Value::as_array).ok_or(Invalid)?;
    window(output, true)?;
    check(output.iter().any(is_compaction))
}
