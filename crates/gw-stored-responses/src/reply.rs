//! What the provider may answer. Ports the reading half of `stored_responses.py`.
//!
//! The client never gets the provider's reply. It gets a new one, built from the fields that
//! were understood, without any ID of the provider.

use crate::contract::{Calls, controls, mask, plain_text, tools_supported};
use crate::history;
use crate::json::{
    absent_or, absent_or_false, digest, encode, exactly, int, is_empty_list, is_provider_id, none,
    only, text,
};
use gw_types::Value;
use std::collections::HashSet;

/// Of a reply, in both directions.
pub(crate) const MAX_BYTES: usize = 4 * 1024 * 1024;

/// All known fields. A new one could be a new kind of charge.
const FIELDS: [&str; 31] = [
    "id",
    "object",
    "model",
    "created_at",
    "completed_at",
    "status",
    "error",
    "incomplete_details",
    "store",
    "background",
    "service_tier",
    "output",
    "usage",
    "instructions",
    "metadata",
    "max_output_tokens",
    "max_tool_calls",
    "tools",
    "parallel_tool_calls",
    "tool_choice",
    "previous_response_id",
    "conversation",
    "prompt",
    "prompt_cache_key",
    "prompt_cache_retention",
    "reasoning",
    "safety_identifier",
    "temperature",
    "text",
    "top_logprobs",
    "top_p",
];
const LATER_FIELDS: [&str; 2] = ["truncation", "user"];

/// Verified counters.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Usage {
    pub prompt: u64,
    pub completion: u64,
    /// Part of `prompt`.
    pub cached: u64,
}

/// An accepted reply.
pub(crate) struct Accepted {
    /// Never shown.
    pub upstream_id: String,
    /// For the client, still without an ID after a create.
    pub body: Value,
    pub usage: Usage,
    /// Digest of `body` if functions were declared. A later read has to give the same.
    pub projection: Option<String>,
    pub history: Option<String>,
}

/// A reply that nobody may see.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rejected {
    /// The cost is unknown.
    Invalid,
    /// It ended early, and its cost is known.
    Incomplete(Usage),
}

/// What a reply is compared with.
pub(crate) enum Expected<'a> {
    Created {
        /// The request as it was sent.
        wire: &'a Value,
        sent: &'a str,
        limit: u64,
        /// Keep the turn for a follow-up.
        capture: bool,
    },
    Read {
        upstream_id: &'a str,
        local_id: &'a str,
        projection: Option<&'a str>,
    },
}

/// The IDs of a provider's response, without those that look like the gateway's own.
pub(crate) fn is_upstream_id(id: &str) -> bool {
    is_provider_id(id, "resp_")
}

fn usage(data: &Value, limit: Option<u64>) -> Option<Usage> {
    let incomplete = text(data, "status") == Some("incomplete");
    if !none(data.get("error")) || (!incomplete && !none(data.get("incomplete_details"))) {
        return None;
    }
    let raw = data.get("usage")?;
    let count = |value: &Value, name| u64::try_from(int(value.get(name))?).ok();
    let known = exactly(
        raw,
        &[
            "input_tokens",
            "output_tokens",
            "total_tokens",
            "input_tokens_details",
            "output_tokens_details",
        ],
    );
    let (prompt, completion) = (count(raw, "input_tokens")?, count(raw, "output_tokens")?);
    let total = count(raw, "total_tokens")?;
    let (input, output) = (raw.get("input_tokens_details")?, raw.get("output_tokens_details")?);
    // The rates have no price for cache writes, so only a reported zero is acceptable.
    let input_known = exactly(input, &["cached_tokens"])
        || (exactly(input, &["cached_tokens", "cache_write_tokens"])
            && count(input, "cache_write_tokens") == Some(0));
    let cached = count(input, "cached_tokens")?;
    let reasoning = count(output, "reasoning_tokens")?;
    let valid = known
        && prompt > 0
        && completion > 0
        && prompt.checked_add(completion) == Some(total)
        && total < 1 << 31
        && limit.is_none_or(|limit| completion <= limit)
        && input_known
        && exactly(output, &["reasoning_tokens"])
        && cached <= prompt
        && reasoning <= completion;
    valid.then_some(Usage { prompt, completion, cached })
}

/// An output item's ID, if functions make it visible. No two items may share one.
fn item_id<'a>(item: &'a Value, seen: &mut HashSet<&'a str>) -> bool {
    let Some(id) = item.get("id") else { return true };
    let prefix = match text(item, "type") {
        Some("reasoning") => "rs_",
        Some("message") => "msg_",
        Some("function_call") => "fc_",
        _ => return false,
    };
    id.as_str().is_some_and(|id| is_provider_id(id, prefix) && seen.insert(id))
}

/// Rebuild visible text and calls. With `partial`, only check that nothing but text and calls
/// was charged.
fn output(
    items: &[Value],
    controls: &[(String, Value); 3],
    secrets: &[&str],
    partial: bool,
) -> Option<Vec<Value>> {
    let mut calls = Calls::new(controls, secrets);
    let tools = !calls.tools.is_empty();
    let (mut seen, mut out, mut combined) = (HashSet::new(), Vec::new(), String::new());
    for item in items {
        let status_known = item.get("status").is_none_or(|status| match status.as_str() {
            Some("completed") => true,
            Some("incomplete") => partial,
            _ => false,
        });
        if item.as_object().is_none() || !status_known || (tools && !item_id(item, &mut seen)) {
            return None;
        }
        match text(item, "type") {
            Some("reasoning") => {
                if !only(item, &["type", "id", "status", "summary"])
                    || !item.get("summary").is_some_and(is_empty_list)
                {
                    return None;
                }
            }
            Some("function_call") => out.extend(calls.take(item, partial, out.len())?),
            Some("message") => {
                if !only(item, &["type", "id", "role", "content", "status", "phase"])
                    || text(item, "role") != Some("assistant")
                {
                    return None;
                }
                let parts = item.get("content")?.as_array()?;
                if partial {
                    let priced = |part: &Value| {
                        matches!(text(part, "type"), Some("output_text" | "refusal"))
                    };
                    if !parts.iter().all(priced) {
                        return None;
                    }
                    continue;
                }
                let words: Option<String> = parts.iter().map(output_text).collect();
                let words = mask(&words?, secrets, tools);
                if words.is_empty() {
                    return None;
                }
                combined.push_str(&words);
                let mark = if tools { "msg_fb" } else { "msg" };
                out.push(Value::Object(vec![
                    ("type".into(), "message".into()),
                    ("role".into(), "assistant".into()),
                    ("status".into(), "completed".into()),
                    ("id".into(), format!("{mark}_{}", out.len()).into()),
                    (
                        "content".into(),
                        Value::Array(vec![Value::Object(vec![
                            ("type".into(), "output_text".into()),
                            ("text".into(), words.into()),
                            ("annotations".into(), Value::Array(Vec::new())),
                        ])]),
                    ),
                ]));
            }
            _ => return None,
        }
    }
    if partial {
        return Some(Vec::new());
    }
    let forced = match calls.choice {
        Value::String(word) => word == "required",
        _ => true,
    };
    // SDKs join neighbouring messages, which could complete a secret.
    let hidden = mask(&combined, secrets, tools) != combined;
    (!out.is_empty() && (calls.any() || !forced) && !hidden).then_some(out)
}

fn output_text(part: &Value) -> Option<&str> {
    let plain = only(part, &["type", "text", "annotations", "logprobs"])
        && text(part, "type") == Some("output_text")
        && part.get("annotations").is_none_or(is_empty_list)
        && part.get("logprobs").is_none_or(|value| value.is_null() || is_empty_list(value));
    text(part, "text").filter(|_| plain)
}

/// The provider's ID, unless it could be mistaken for or reveal something else.
fn upstream_id<'a>(data: &'a Value, key: &str, expected: &Expected<'_>) -> Option<&'a str> {
    let id = text(data, "id").filter(|id| is_upstream_id(id) && !id.contains(key))?;
    match expected {
        Expected::Read { upstream_id, local_id, .. } => {
            (id == *upstream_id && !local_id.contains(id)).then_some(id)
        }
        Expected::Created { .. } => Some(id),
    }
}

/// Check a reply to a create or a read. `snapshots` are the dated names of `model` that cost
/// the same.
pub(crate) fn accept(
    data: &Value,
    model: &str,
    key: &str,
    snapshots: &[String],
    expected: &Expected<'_>,
) -> Result<Accepted, Rejected> {
    read(data, model, key, snapshots, expected).unwrap_or(Err(Rejected::Invalid))
}

fn read(
    data: &Value,
    model: &str,
    key: &str,
    snapshots: &[String],
    expected: &Expected<'_>,
) -> Option<Result<Accepted, Rejected>> {
    let id = upstream_id(data, key, expected)?;
    let secrets = [key, id];
    let known = data
        .as_object()?
        .iter()
        .all(|(name, _)| FIELDS.contains(&&**name) || LATER_FIELDS.contains(&&**name));
    let named = text(data, "model")
        .is_some_and(|echo| echo == model || snapshots.iter().any(|name| name == echo));
    let status = text(data, "status")?;
    let retention = data.get("prompt_cache_retention");
    let plain = known
        && named
        && text(data, "object") == Some("response")
        && matches!(status, "completed" | "incomplete")
        && data.get("store").and_then(Value::as_bool) == Some(true)
        && absent_or_false(data, "background")
        && absent_or(data, "service_tier", "default")
        && data.get("created_at").is_some()
        && tools_supported(data, &secrets)
        && absent_or(data, "truncation", "disabled")
        && (none(retention) || retention.and_then(Value::as_str) == Some("in_memory"))
        && ["previous_response_id", "conversation", "prompt", "max_tool_calls"]
            .iter()
            .all(|name| none(data.get(name)));
    let controls = controls(data);
    let tools = !controls[0].1.as_array().is_none_or(<[_]>::is_empty);
    if !plain || (tools && !data.get("text").is_none_or(|value| plain_text(value, model))) {
        return None;
    }
    let limit = match expected {
        Expected::Created { wire, limit, .. } => {
            let asked = Value::Object(crate::contract::controls(wire).into());
            if digest(&asked)? != digest(&Value::Object(controls.clone().into()))? {
                return None;
            }
            Some(*limit)
        }
        Expected::Read { .. } => None,
    };
    let usage = usage(data, limit)?;
    let items = data.get("output")?.as_array()?;
    if status == "incomplete" {
        let echoed = data.get("max_output_tokens");
        if !none(echoed) && int(echoed) != limit.map(i128::from) {
            return None;
        }
        output(items, &controls, &secrets, true)?;
        return Some(Err(Rejected::Incomplete(usage)));
    }

    let visible = output(items, &controls, &secrets, false)?;
    let mut public: Vec<(String, Value)> = vec![
        ("object".into(), "response".into()),
        ("model".into(), format!("openai-{model}").into()),
        ("status".into(), "completed".into()),
        ("store".into(), true.into()),
        ("background".into(), false.into()),
        ("error".into(), Value::Null),
        ("incomplete_details".into(), Value::Null),
    ];
    public.extend(controls);
    public.push(("output".into(), visible.into()));
    public.push(("usage".into(), data.get("usage")?.clone()));
    for name in ["created_at", "completed_at"] {
        if let Some(time) = data.get(name) {
            int(Some(time)).filter(|time| (0..1 << 63).contains(time))?;
            public.push((name.into(), time.clone()));
        }
    }
    let mut body = Value::Object(public);
    let projection = if tools { Some(digest(&body)?) } else { None };
    // Leave room for the handle, which a create gets only after settlement.
    let placeholder = format!("resp_fb_{}", "0".repeat(64));
    let handle = match expected {
        Expected::Read { local_id, .. } => local_id,
        Expected::Created { .. } => &*placeholder,
    };
    if encode(&with_id(&body, handle))?.len() > MAX_BYTES {
        return None;
    }
    let mut history = None;
    match expected {
        Expected::Read { local_id, projection: stored, .. } => {
            if projection.as_deref() != *stored {
                return None;
            }
            body = with_id(&body, local_id);
        }
        Expected::Created { wire, sent, capture: true, .. } => {
            history = history::capture(wire, sent, data, &body, key);
        }
        Expected::Created { .. } => {}
    }
    Some(Ok(Accepted { upstream_id: id.into(), body, usage, projection, history }))
}

/// Python's `{**body, "id": id}`.
pub(crate) fn with_id(body: &Value, id: &str) -> Value {
    let mut body = body.clone();
    if !body.set("id", id.into())
        && let Value::Object(members) = &mut body
    {
        members.push(("id".into(), id.into()));
    }
    body
}

/// Check the confirmation of a delete.
pub(crate) fn accept_deleted(
    data: &Value,
    key: &str,
    upstream: &str,
    local_id: &str,
) -> Option<Value> {
    let expected = Expected::Read { upstream_id: upstream, local_id, projection: None };
    upstream_id(data, key, &expected)?;
    let confirmed = exactly(data, &["object", "id", "deleted"])
        && text(data, "object") == Some("response.deleted")
        && data.get("deleted").and_then(Value::as_bool) == Some(true);
    confirmed.then(|| with_id(data, local_id))
}
