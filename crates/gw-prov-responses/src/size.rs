//! The `Call` of one request: what admission reserves. Ports the Responses parts of
//! `execution.py`.

use crate::json::text;
use gw_size::{Extra, token_sizes, with_images};
use gw_types::{Call, Family, GatewayError, Operation, Value};
use gw_wire::views::{ViewMessage, responses_slots, responses_view};
use std::sync::Arc;

/// Which texts of a request count toward the prompt.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// Without assistant turns, as in Python.
    Prompt,
    /// Every text.
    Slots,
    /// Every text, call IDs, names and arguments, and the output format.
    Replay,
}

pub(crate) struct Sized<'a> {
    pub op: Operation,
    pub alias: Arc<str>,
    pub family: Family,
    pub model: &'a str,
    pub stream: bool,
    pub view: View,
    /// Encrypted payloads and their summaries.
    pub opaque: &'a [&'a str],
    /// The images, which no text view holds.
    pub images: &'a [(&'a str, bool)],
}

fn messages(view: Vec<ViewMessage<'_>>) -> Vec<Value> {
    let message = |m: ViewMessage<'_>| {
        Value::Object(vec![
            ("role".into(), m.role.into()),
            ("content".into(), m.content.into_owned().into()),
        ])
    };
    view.into_iter().map(message).collect()
}

const CANNOT_ESTIMATE: &str = "Cannot estimate this request";

/// `body` is the validated body with cleaned input.
pub(crate) fn call(what: Sized<'_>, body: &Value) -> Result<Call, GatewayError> {
    let view = match what.view {
        View::Prompt => responses_view(body),
        View::Slots => responses_slots(body, false),
        View::Replay => responses_slots(body, true),
    };
    let mut extra = Extra::from_body(body);
    let responses = what.op == Operation::Responses;
    if responses
        && what.view == View::Replay
        && let Some(format) = body.get("text")
    {
        extra.set("response_format", format);
    }
    let mut sizes = token_sizes(&messages(view), &extra, what.opaque, false)
        .map_err(|_| GatewayError::unsupported(CANNOT_ESTIMATE))?;
    if !what.images.is_empty() {
        sizes = with_images(sizes, &extra, what.images);
    }
    let limit = body.get("max_output_tokens").filter(|_| responses);
    let mut call = Call {
        op: what.op,
        alias: what.alias,
        family: what.family,
        upstream_model: what.model.into(),
        stream: what.stream,
        prompt_tokens: sizes.prompt,
        completion_tokens: if what.op == Operation::InputTokens { 0 } else { sizes.completion },
        bound: (&sizes.bound).into(),
        requested_output: limit.and_then(positive),
        full_input: None,
        units: None,
    };
    // Only requests that a pool can send are ever compared with max_input_tokens.
    if responses && what.opaque.is_empty() && what.view != View::Slots {
        call.full_input = match what.view {
            View::Prompt => Some(call.prompt_tokens.saturating_add(omitted(body)?)),
            _ => Some(call.prompt_tokens),
        };
    }
    Ok(call)
}

/// A positive integer. Beyond 64 bits it becomes the largest one, which no budget covers.
fn positive(value: &Value) -> Option<u64> {
    let number = value.as_number().filter(|n| n.is_int() && !n.as_str().starts_with('-'))?;
    Some(number.as_u64().unwrap_or(u64::MAX)).filter(|n| *n > 0)
}

/// The history that [`View::Prompt`] leaves out.
fn omitted(body: &Value) -> Result<u64, GatewayError> {
    let items = body.get("input").and_then(Value::as_array).unwrap_or_default();
    let mut history = Vec::new();
    let mut refusals = Vec::new();
    for item in items {
        let kind = text(item, "type");
        let assistant = text(item, "role") == Some("assistant");
        if kind == Some("function_call_output") {
            // The result itself was counted. Its call ID wasn't.
            let mut item = item.clone();
            item.set("output", Value::Null);
            history.push(item);
        } else if assistant || kind == Some("function_call") {
            history.push(item.clone());
        }
        if assistant {
            let parts = item.get("content").and_then(Value::as_array).unwrap_or_default();
            let refused = parts.iter().filter(|part| text(part, "type") == Some("refusal"));
            refusals.extend(refused.filter_map(|part| part.get("refusal")).filter_map(|refusal| {
                refusal.as_str()?;
                Some(Value::Object(vec![("content".into(), refusal.clone())]))
            }));
        }
    }
    let format = body.get("text");
    if history.is_empty() && format.is_none() {
        return Ok(0);
    }
    let history = Value::Object(vec![("input".into(), Value::Array(history))]);
    let mut texts = messages(responses_slots(&history, true));
    texts.append(&mut refusals);
    let mut extra = Extra::default();
    if let Some(format) = format {
        extra.set("response_format", format);
    }
    token_sizes(&texts, &extra, &[], false)
        .map(|sizes| sizes.prompt)
        .map_err(|_| GatewayError::unsupported(CANNOT_ESTIMATE))
}
