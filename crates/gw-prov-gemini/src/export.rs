//! Gemini Chat history for a different provider, without Gemini's private state.

use gw_types::{GatewayError, Value};
use std::collections::{HashMap, HashSet};

const FIELDS: &str = "provider_specific_fields";
const MARK: &str = "__thought__";

type Refusal = &'static str;

/// Without one provider field, and without the object if it was the last.
fn without(source: &Value, field: &str) -> Value {
    let mut copy = source.clone();
    let Some(Value::Object(members)) = source.get(FIELDS) else { return copy };
    if members.iter().any(|(key, _)| key == field) {
        let rest: Vec<_> = members.iter().filter(|(key, _)| key != field).cloned().collect();
        if rest.is_empty() {
            copy.remove(FIELDS);
        } else {
            copy.set(FIELDS, Value::Object(rest));
        }
    }
    copy
}

fn call(call: &Value, signatures: &HashSet<&str>) -> Result<(String, Value), Refusal> {
    let id = call.get("id").and_then(Value::as_str);
    let function = call.get("function").filter(|f| f.as_object().is_some());
    let (Some(id), Some(function)) = (id, function) else {
        return Err("Invalid Gemini tool call");
    };
    let marked = id.split_once(MARK);
    if marked.is_some_and(|(clean, embedded)| {
        clean.is_empty() || embedded.is_empty() || !signatures.contains(embedded)
    }) {
        return Err("Ambiguous Gemini tool call ID");
    }
    for source in [call, function] {
        let Some(signature) = source.get(FIELDS).and_then(|f| f.get("thought_signature")) else {
            continue;
        };
        let good = signature.as_str().is_some_and(|signature| {
            signatures.contains(signature) && marked.is_none_or(|(_, own)| own == signature)
        });
        if !good {
            return Err("Conflicting Gemini tool signatures");
        }
    }
    let clean = marked.map_or(id, |(clean, _)| clean).to_owned();
    let mut copy = without(call, "thought_signature");
    copy.set("function", without(function, "thought_signature"));
    copy.set("id", clean.as_str().into());
    Ok((clean, copy))
}

/// Thought blocks that say nothing beyond the reasoning text and known signatures.
fn redundant(blocks: &[Value], signatures: &HashSet<&str>) -> bool {
    blocks.iter().all(|block| {
        block.get("type").and_then(Value::as_str) == Some("thinking")
            && block.get("thinking").and_then(Value::as_str).is_some()
            && block
                .get("signature")
                .is_none_or(|s| s.as_str().is_some_and(|s| signatures.contains(s)))
    })
}

fn convert(messages: &[Value]) -> Result<Option<Vec<Value>>, Refusal> {
    let mut history: Option<Vec<Value>> = None;
    // IDs of the last signed reply that still wait for a result.
    let mut ids: Option<HashMap<String, String>> = None;
    for (at, message) in messages.iter().enumerate() {
        let role = message.get("role").and_then(Value::as_str);
        if let (Some("tool"), Some(ids)) = (role, &mut ids) {
            let key = message.get("tool_call_id").and_then(Value::as_str);
            let id = key.and_then(|key| ids.remove(key)).ok_or("Unmatched Gemini tool result")?;
            if let Some(message) = history.as_mut().and_then(|history| history.get_mut(at)) {
                message.set("tool_call_id", id.into());
            }
            continue;
        }
        if role != Some("assistant") {
            continue;
        }
        ids = None;
        let signatures = match message.get(FIELDS).and_then(|f| f.get("thought_signatures")) {
            None | Some(Value::Null | Value::Bool(false)) => continue,
            Some(Value::String(text)) if text.is_empty() => continue,
            Some(Value::Object(members)) if members.is_empty() => continue,
            Some(Value::Number(n)) if n.as_f64() == 0.0 => continue,
            Some(Value::Array(items)) if items.is_empty() => continue,
            Some(Value::Array(items)) => items.as_slice(),
            Some(_) => return Err("Invalid Gemini thought signatures"),
        };
        let signatures: HashSet<&str> = signatures
            .iter()
            .map(|s| s.as_str().filter(|s| !s.is_empty()))
            .collect::<Option<_>>()
            .ok_or("Invalid Gemini thought signatures")?;
        let mut reply = without(message, "thought_signatures");
        if reply.get("images").and_then(Value::as_array).is_some_and(<[_]>::is_empty) {
            reply.remove("images");
        }
        reply.remove("reasoning_content");
        let blocks = message.get("thinking_blocks").and_then(Value::as_array);
        if blocks.is_some_and(|blocks| redundant(blocks, &signatures)) {
            reply.remove("thinking_blocks");
        }
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            if !calls.iter().all(|call| call.as_object().is_some()) {
                return Err("Invalid Gemini tool call");
            }
            let mut clean = Vec::with_capacity(calls.len());
            let mut pairs = HashMap::new();
            for old in calls {
                let (id, new) = call(old, &signatures)?;
                if let Some(old) = old.get("id").and_then(Value::as_str) {
                    pairs.insert(old.to_owned(), id);
                }
                clean.push(new);
            }
            if pairs.values().collect::<HashSet<_>>().len() != calls.len() {
                return Err("Duplicate Gemini tool call ID");
            }
            reply.set("tool_calls", Value::Array(clean));
            ids = Some(pairs);
        }
        if let Some(message) = history.get_or_insert_with(|| messages.to_vec()).get_mut(at) {
            *message = reply;
        }
    }
    Ok(history)
}

/// Chat messages with replies of ours that carry thought signatures, ready for a provider that
/// doesn't know them. `None` if nothing had to change.
///
/// Only IDs that belong to such a reply are rewritten, and only in the results that answer it.
///
/// # Errors
/// If signatures, calls and results don't fit together.
pub fn portable_history(messages: &[Value]) -> Result<Option<Vec<Value>>, GatewayError> {
    convert(messages).map_err(GatewayError::request)
}
