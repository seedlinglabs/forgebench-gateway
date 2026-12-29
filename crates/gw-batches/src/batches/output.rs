//! Checks a result file and rewrites it for the client. Ported from `batch_output.py` and `usage`
//! in `batch_contract.py`.
//!
//! One pass both writes the public rows and counts the tokens, so the file that is charged and
//! the file that is shown are the same. One bad row refuses the whole file: a missing or repeated
//! row must never look like a cheaper batch.

use crate::batches::pricing::{Quote, count, verify_totals};
use crate::error::{EVIDENCE, Result, evidence};
use crate::files::input::{Endpoint, width};
use crate::text::{digest, get, is_blank, is_model, object};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use gw_types::{JsonText, PyStyle, Value, py_dumps};
use std::collections::{HashMap, HashSet};

/// The largest result file, at the provider and here.
pub(crate) const MAX_BYTES: usize = 50 << 20;
const MAX_LINE: usize = 1 << 20;
const MAX_LINES: usize = 1000;
const MAX_TOKENS: u64 = (1 << 31) - 1;

/// What an output file adds up to.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct Tally {
    pub rows: u64,
    pub prompt: u64,
    pub completion: u64,
}

pub(crate) struct Projected {
    /// Empty unless it was asked for.
    pub data: Vec<u8>,
    /// Its length in any case.
    pub size: usize,
    /// Digests of the row IDs, to compare the output with the error file.
    pub ids: HashSet<String>,
    pub tally: Tally,
}

/// `kind` is `output` or `error`. `keep` the public file, or only measure it.
pub(crate) fn project(raw: &[u8], kind: &str, quote: &Quote<'_>, keep: bool) -> Result<Projected> {
    let binding = &quote.binding;
    evidence(matches!(kind, "output" | "error"))?;
    evidence((1..=MAX_BYTES).contains(&raw.len()) && binding.rows.len() <= MAX_LINES)?;
    let mut remaining: HashMap<&str, u64> = binding.rows.iter().copied().collect();
    let path = binding.endpoint.path();
    let (mut data, mut ids, mut tally) = (Vec::new(), HashSet::new(), Tally::default());
    let mut size = 0;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        evidence(line.len() <= MAX_LINE)?;
        let row = JsonText::client(Bytes::copy_from_slice(line)).map_err(|_| EVIDENCE)?.value();
        let id = row.get("custom_id").and_then(Value::as_str).ok_or(EVIDENCE)?;
        evidence(!is_blank(id) && id.chars().count() <= 128)?;
        let key = digest(id.as_bytes());
        // Unknown and repeated rows both end here.
        let cap = remaining.remove(&*key).ok_or(EVIDENCE)?;
        let fixed =
            |name: &str, value: &str| row.get(name).is_none_or(|v| v.as_str() == Some(value));
        evidence(fixed("method", "POST") && fixed("url", path) && fixed("endpoint", path))?;
        let (response, error) = if kind == "output" {
            let shape = binding.vectors.get(&*key).copied();
            let (response, prompt, completion) = success(&row, quote, cap, shape)?;
            tally.rows += 1;
            tally.prompt += prompt;
            tally.completion += completion;
            evidence(tally.prompt + tally.completion <= MAX_TOKENS)?;
            (response, Value::Null)
        } else {
            failure(&row)?
        };
        let client = match &binding.clients {
            Some(clients) => (*clients.get(&*key).ok_or(EVIDENCE)?).clone(),
            None => id.into(),
        };
        let public = object([("custom_id", client), ("response", response), ("error", error)]);
        let line = py_dumps(&public, PyStyle::CompactUnicode).map_err(|_| EVIDENCE)?;
        size += line.len() + 1;
        evidence(line.len() < MAX_LINE && size <= MAX_BYTES)?;
        if keep {
            data.extend_from_slice(line.as_bytes());
            data.push(b'\n');
        }
        ids.insert(key);
    }
    Ok(Projected { data, size, ids, tally })
}

fn is_int(value: Option<&Value>, wanted: u64) -> bool {
    count(value).is_ok_and(|n| n == wanted)
}

/// The only element of a list, with index 0.
fn single(list: Option<&Value>) -> Option<&Value> {
    let [item] = list?.as_array()? else { return None };
    is_int(item.get("index"), 0).then_some(item)
}

fn success(
    row: &Value,
    quote: &Quote<'_>,
    cap: u64,
    shape: Option<(&str, u64)>,
) -> Result<(Value, u64, u64)> {
    let response = row.get("response").ok_or(EVIDENCE)?;
    let body = response.get("body").filter(|body| body.as_object().is_some()).ok_or(EVIDENCE)?;
    let errors = [row, response, body].into_iter().any(|value| get(value, "error").is_some());
    let model = body.get("model").and_then(Value::as_str);
    evidence(
        !errors
            && is_int(response.get("status_code"), 200)
            && model.is_some_and(|model| is_model(model, quote.upstream)),
    )?;
    let reported = body.get("usage").ok_or(EVIDENCE)?;
    let prompt = count(reported.get("prompt_tokens"))?;
    let chat = quote.binding.endpoint == Endpoint::Chat;
    let written = reported.get("completion_tokens");
    let completion = if written.is_none() && !chat { 0 } else { count(written)? };
    evidence(prompt > 0 && completion <= cap)?;
    verify_totals(body, prompt, completion)?;
    let total = prompt.checked_add(completion).ok_or(EVIDENCE)?;
    evidence(total <= MAX_TOKENS)?;
    let mut usage = object([("prompt_tokens", prompt.into()), ("total_tokens", total.into())]);
    if written.is_some() {
        usage.set("completion_tokens", completion.into());
    }
    let mut result = if chat { completion_body(body) } else { vector(body, quote.upstream, shape) }
        .ok_or(EVIDENCE)?;
    result.set("model", quote.binding.model.into());
    result.set("usage", usage);
    let public = object([("status_code", 200u64.into()), ("body", result)]);
    Ok((public, prompt, completion))
}

fn completion_body(body: &Value) -> Option<Value> {
    let named = body.get("object").is_none_or(|o| o.as_str() == Some("chat.completion"));
    let choice = single(body.get("choices"))?;
    let finish = choice.get("finish_reason")?.as_str()?;
    let message = choice.get("message")?;
    let calls =
        get(message, "tool_calls").is_none_or(|c| c.as_array().is_some_and(<[_]>::is_empty));
    let fine = named
        && body.get("data").is_none()
        && matches!(finish, "stop" | "length" | "content_filter")
        && message.get("role")?.as_str() == Some("assistant")
        && get(message, "function_call").is_none()
        && calls;
    let content = message.get("content")?;
    let refusal = match get(message, "refusal") {
        Some(refusal) => Some(refusal.as_str()?),
        None => None,
    };
    let explained = refusal.is_some_and(|text| !text.is_empty()) || finish == "content_filter";
    if !fine || !(content.as_str().is_some() || content.is_null() && explained) {
        return None;
    }
    let mut public = object([("role", "assistant".into()), ("content", content.clone())]);
    if let Some(refusal) = refusal {
        public.set("refusal", refusal.into());
    }
    let choice =
        object([("index", 0u64.into()), ("message", public), ("finish_reason", finish.into())]);
    Some(object([("object", "chat.completion".into()), ("choices", vec![choice].into())]))
}

fn vector(body: &Value, upstream: &str, shape: Option<(&str, u64)>) -> Option<Value> {
    let is =
        |value: &Value, name: &str| value.get("object").is_none_or(|o| o.as_str() == Some(name));
    let item = single(body.get("data"))?;
    let vector = item.get("embedding")?;
    let width = usize::try_from(width(upstream)).ok()?;
    let (encoding, size) = match vector {
        Value::String(text) => {
            if text.len() > 4 * (width * 4).div_ceil(3) {
                return None;
            }
            // Refuses every spelling but the shortest, as Python's comparison does.
            let data = STANDARD.decode(text).ok()?;
            let (floats, rest) = data.as_chunks::<4>();
            if !rest.is_empty() || !floats.iter().all(|f| f32::from_le_bytes(*f).is_finite()) {
                return None;
            }
            ("base64", floats.len())
        }
        Value::Array(numbers) => {
            let finite = |v: &Value| v.as_number().is_some_and(|n| n.as_f64().is_finite());
            if !numbers.iter().all(finite) {
                return None;
            }
            ("float", numbers.len())
        }
        _ => return None,
    };
    let known =
        shape.is_none_or(|shape| Some(shape) == u64::try_from(size).ok().map(|n| (encoding, n)));
    if !is(body, "list")
        || body.get("choices").is_some()
        || !is(item, "embedding")
        || !(1..=width).contains(&size)
        || !known
    {
        return None;
    }
    let item = object([
        ("object", "embedding".into()),
        ("index", 0u64.into()),
        ("embedding", vector.clone()),
    ]);
    Some(object([("object", "list".into()), ("data", vec![item].into())]))
}

/// Response and error of a failed row. The provider's words stay here.
fn failure(row: &Value) -> Result<(Value, Value)> {
    let response = get(row, "response");
    let mut error = get(row, "error");
    let mut status = 0;
    if let Some(response) = response {
        status = count(response.get("status_code"))?;
        let body = response.get("body").filter(|b| b.as_object().is_some()).ok_or(EVIDENCE)?;
        let empty = ["choices", "data", "usage"].iter().all(|name| body.get(name).is_none());
        evidence(error.is_none() && (400..=599).contains(&status) && empty)?;
        error = body.get("error");
    }
    let error = error.filter(|error| error.as_object().is_some()).ok_or(EVIDENCE)?;
    let text = |name: &str| match get(error, name) {
        None => Ok(""),
        Some(value) => value.as_str().ok_or(EVIDENCE),
    };
    let (code, message) = (text("code")?, text("message")?);
    evidence(!is_blank(code) || !is_blank(message))?;
    let code = match code {
        "batch_expired" | "batch_cancelled" => code,
        _ => "batch_request_failed",
    };
    let public = object([("code", code.into()), ("message", "Batch request failed".into())]);
    if response.is_none() {
        return Ok((Value::Null, public));
    }
    let body = object([("error", public)]);
    Ok((object([("status_code", status.into()), ("body", body)]), Value::Null))
}
