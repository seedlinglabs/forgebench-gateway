//! Makes signed Gemini turns fit for another provider. Python's `gemini/replay.py`.
//!
//! The gateway's own Gemini replies carry signatures in extra fields and in tool call IDs. When a
//! client continues such a conversation with another provider, they have to go.

use crate::tree::{is, items, truthy};
use gw_types::Value;
use std::collections::{HashMap, HashSet};

const FIELDS: &str = "provider_specific_fields";
const MARK: &str = "__thought__";

/// Remove one of the extra fields, and the object around it if nothing else is left.
fn without(source: &mut Value, field: &str) -> bool {
    let Value::Object(members) = source else { return false };
    let Some((_, fields)) = members.iter_mut().find(|(key, _)| key == FIELDS) else {
        return false;
    };
    let removed = fields.remove(field).is_some();
    if removed && fields.as_object().is_some_and(<[_]>::is_empty) {
        source.remove(FIELDS);
    }
    removed
}

/// Clean one tool call. Returns its old and its new ID.
fn call(call: &mut Value, signatures: &HashSet<String>) -> Result<(String, String), &'static str> {
    let id = call.get("id").and_then(Value::as_str).map(str::to_owned);
    let function = call.get("function").filter(|f| f.as_object().is_some());
    let (Some(id), Some(function)) = (id, function) else {
        return Err("Invalid Gemini tool call");
    };
    let (clean, embedded) = match id.split_once(MARK) {
        Some((clean, embedded)) => (clean, Some(embedded)),
        None => (&*id, None),
    };
    if embedded.is_some_and(|e| clean.is_empty() || e.is_empty() || !signatures.contains(e)) {
        return Err("Ambiguous Gemini tool call ID");
    }
    for source in [&*call, function] {
        let Some(signature) = source.get(FIELDS).and_then(|f| f.get("thought_signature")) else {
            continue;
        };
        let known = signature
            .as_str()
            .is_some_and(|s| signatures.contains(s) && embedded.is_none_or(|e| e == s));
        if !known {
            return Err("Conflicting Gemini tool signatures");
        }
    }
    let clean = clean.to_owned();
    without(call, "thought_signature");
    if let Value::Object(members) = call
        && let Some((_, function)) = members.iter_mut().find(|(key, _)| key == "function")
    {
        without(function, "thought_signature");
    }
    call.set("id", clean.as_str().into());
    Ok((id, clean))
}

/// Rewrite signed Gemini turns in place, and the tool results that belong to them. `changed` has
/// one entry for each message. Running it twice does no harm.
///
/// Python applies it to Chat requests for `openai`, `azure`, `anthropic` and `mistral`.
///
/// # Errors
/// The text of a 400, if a signed turn was altered. It names no content.
pub fn portable_history(messages: &mut [Value], changed: &mut [bool]) -> Result<(), &'static str> {
    let mut ids: Option<HashMap<String, String>> = None;
    for (message, changed) in messages.iter_mut().zip(changed) {
        if message.as_object().is_none() {
            continue;
        }
        if is(message.get("role"), "tool")
            && let Some(ids) = &mut ids
        {
            let id = message.get("tool_call_id").and_then(Value::as_str);
            let id = id.and_then(|id| ids.remove(id)).ok_or("Unmatched Gemini tool result")?;
            *changed |= message.set("tool_call_id", id.into());
            continue;
        }
        if !is(message.get("role"), "assistant") {
            continue;
        }
        ids = None;
        let signatures = message.get(FIELDS).and_then(|f| f.get("thought_signatures"));
        if !truthy(signatures) {
            continue;
        }
        let signatures = signatures.and_then(Value::as_array).and_then(|list| {
            let text = |s: &Value| s.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
            list.iter().map(text).collect::<Option<HashSet<_>>>()
        });
        let signatures = signatures.ok_or("Invalid Gemini thought signatures")?;
        *changed = true;
        without(message, "thought_signatures");
        if message.get("images").and_then(Value::as_array).is_some_and(<[_]>::is_empty) {
            message.remove("images");
        }
        message.remove("reasoning_content");
        let ours = |block: &Value| {
            is(block.get("type"), "thinking")
                && block.get("thinking").is_some_and(|t| t.as_str().is_some())
                && block
                    .get("signature")
                    .is_none_or(|s| s.as_str().is_some_and(|s| signatures.contains(s)))
        };
        if message
            .get("thinking_blocks")
            .and_then(Value::as_array)
            .is_some_and(|blocks| blocks.iter().all(ours))
        {
            message.remove("thinking_blocks");
        }
        let Value::Object(members) = message else { continue };
        let calls = members.iter_mut().find(|(key, _)| key == "tool_calls");
        let Some(calls) = calls.and_then(|(_, calls)| items(calls)) else { continue };
        if calls.iter().any(|call| call.as_object().is_none()) {
            return Err("Invalid Gemini tool call");
        }
        let mut renamed = HashMap::new();
        for item in &mut *calls {
            let (old, new) = call(item, &signatures)?;
            renamed.insert(old, new);
        }
        if renamed.values().collect::<HashSet<_>>().len() != calls.len() {
            return Err("Duplicate Gemini tool call ID");
        }
        ids = Some(renamed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use gw_types::{JsonText, PyStyle, py_dumps};

    fn run(text: &str) -> Result<String, &'static str> {
        let tree = JsonText::client(Bytes::copy_from_slice(text.as_bytes())).unwrap().value();
        let Value::Array(mut messages) = tree else { panic!("not a list") };
        let mut changed = vec![false; messages.len()];
        portable_history(&mut messages, &mut changed)?;
        Ok(py_dumps(&Value::Array(messages), PyStyle::CompactUnicode).unwrap())
    }

    #[test]
    fn signed_turns_lose_their_signatures() {
        let signed = r#"[{"role":"assistant","content":"a","reasoning_content":"r","images":[],"tool_calls":[{"id":"c1__thought__S","function":{"name":"f","provider_specific_fields":{"thought_signature":"S"}}}],"provider_specific_fields":{"thought_signatures":["S"]}},{"role":"tool","tool_call_id":"c1__thought__S"}]"#;
        let plain = r#"[{"role":"assistant","content":"a","tool_calls":[{"id":"c1","function":{"name":"f"}}]},{"role":"tool","tool_call_id":"c1"}]"#;
        assert_eq!(run(signed).unwrap(), plain);
        assert_eq!(run(plain).unwrap(), plain);
        assert_eq!(run(&signed.replace("\"S\"]", "\"T\"]")), Err("Ambiguous Gemini tool call ID"));
        assert_eq!(
            run(&signed.replace("\"tool_call_id\":\"c1", "\"tool_call_id\":\"c2")),
            Err("Unmatched Gemini tool result")
        );
    }
}
