//! What a stateless text request may contain. Ports `responses.py` and the parts of
//! `openai_response_contract.py` that Azure and customer endpoints use.

use crate::json::{
    absent_or, absent_or_empty, absent_or_false, absent_or_text, exactly, nonblank, only, text,
    truthy,
};
use crate::tools;
use gw_types::{GatewayError, Value};

pub(crate) const UNSUPPORTED: &str = "Unsupported OpenAI Responses request";
const STORED_REASONING: &str =
    r#"Replayed reasoning requires include=["reasoning.encrypted_content"] on every turn"#;

/// Fields every provider gets. `prompt_cache_key` is for OpenAI alone.
const ALLOWED: [&str; 22] = [
    "model",
    "input",
    "instructions",
    "max_output_tokens",
    "temperature",
    "top_p",
    "stream",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "text",
    "truncation",
    "store",
    "include",
    "user",
    "service_tier",
    "safety_identifier",
    "background",
    "max_tool_calls",
    "stream_options",
    "top_logprobs",
];

fn kind(value: &Value) -> Option<&str> {
    text(value, "type")
}

/// The type of an input item. It may be left out for a message.
fn item_kind(item: &Value) -> Option<&str> {
    item.get("type").map_or(Some("message"), Value::as_str)
}

/// A provider's identifier: a prefix and at least one of `A-Za-z0-9_-`.
pub(crate) fn has_item_id(value: Option<&Value>, prefix: &str) -> bool {
    let rest = value.and_then(Value::as_str).and_then(|id| id.strip_prefix(prefix));
    rest.is_some_and(|id| {
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// A function result as a list of plain texts.
pub(crate) fn text_output_parts(value: Option<&Value>) -> bool {
    value.and_then(Value::as_array).is_some_and(|parts| {
        !parts.is_empty()
            && parts.iter().all(|part| {
                exactly(part, &["type", "text"])
                    && kind(part) == Some("input_text")
                    && text(part, "text").is_some()
            })
    })
}

/// Drop what an SDK adds when it serializes a reply: objects it parsed, and nulls.
fn sent_fields(value: &mut Value, plain_text: bool) {
    let Value::Object(members) = value else { return };
    members.retain(|(name, value)| {
        let parsed = matches!(&**name, "parsed" | "parsed_arguments");
        let default = plain_text
            && matches!(&**name, "annotations" | "logprobs")
            && value.as_array().is_some_and(<[_]>::is_empty);
        !value.is_null() && !parsed && !default
    });
}

/// Reduce one output item that an SDK sends back to its stateless input form. False if the item
/// is something else and stays for the validator.
fn replay_item(item: &mut Value, plain: bool) -> Result<bool, GatewayError> {
    if !plain && tools::drop_client_id(item) {
        return Ok(true);
    }
    let (prefix, reasoning) = match kind(item) {
        Some("message") if text(item, "role") == Some("assistant") => ("msg_", false),
        Some("function_call") => ("fc_", false),
        Some("reasoning") if !plain => ("rs_", true),
        _ => return Ok(false),
    };
    if !has_item_id(item.get("id"), prefix) {
        return Ok(false);
    }
    sent_fields(item, false);
    if reasoning {
        if !truthy(item.get("encrypted_content")) {
            return Err(GatewayError::unsupported(STORED_REASONING));
        }
        if absent_or_empty(item, "content") {
            item.remove("content");
        }
        return Ok(true);
    }
    // Nothing is stored upstream, so these items stand on their own text.
    item.remove("id");
    if plain && text(item, "status") == Some("completed") {
        item.remove("status");
    }
    if let Value::Object(members) = item
        && let Some((_, Value::Array(parts))) = members.iter_mut().find(|(k, _)| k == "content")
    {
        parts.iter_mut().for_each(|part| sent_fields(part, plain));
    }
    Ok(true)
}

/// Clean replayed output items in place. The result holds the positions that changed.
///
/// `plain` also drops default output fields, for targets that refuse them, and leaves reasoning
/// for the validator to refuse.
pub(crate) fn replay_output(body: &mut Value, plain: bool) -> Result<Vec<usize>, GatewayError> {
    let mut changed = Vec::new();
    for (i, item) in input_items(body).iter_mut().enumerate() {
        if replay_item(item, plain)? {
            changed.push(i);
        }
    }
    Ok(changed)
}

/// The input items, or nothing if the input is a text.
pub(crate) fn input_items(body: &mut Value) -> &mut [Value] {
    let Value::Object(members) = body else { return &mut [] };
    match members.iter_mut().find(|(name, _)| name == "input") {
        Some((_, Value::Array(items))) => items,
        _ => &mut [],
    }
}

fn encrypted_reasoning(item: &Value) -> bool {
    only(item, &["type", "id", "summary", "encrypted_content", "status"])
        && has_item_id(item.get("id"), "rs_")
        && nonblank(item.get("encrypted_content")).is_some()
        && item.get("status").is_none_or(|status| {
            matches!(status.as_str(), Some("completed" | "incomplete" | "in_progress"))
        })
        && item.get("summary").and_then(Value::as_array).is_some_and(|parts| {
            parts.iter().all(|part| {
                exactly(part, &["type", "text"])
                    && kind(part) == Some("summary_text")
                    && text(part, "text").is_some()
            })
        })
}

/// The payloads of validated reasoning items.
pub(crate) fn reasoning_payloads(input: Option<&Value>) -> impl Iterator<Item = &Value> {
    let items = input.and_then(Value::as_array).unwrap_or_default();
    items.iter().filter(|item| kind(item) == Some("reasoning"))
}

/// Payloads and summaries of validated reasoning items. They count toward the prompt.
pub(crate) fn reasoning_text(input: Option<&Value>) -> Vec<&str> {
    let mut texts = Vec::new();
    for item in reasoning_payloads(input) {
        texts.extend(text(item, "encrypted_content"));
        let summary = item.get("summary").and_then(Value::as_array).unwrap_or_default();
        texts.extend(summary.iter().filter_map(|part| text(part, "text")));
    }
    texts
}

fn assistant_refusal(item: &Value, part: &Value) -> bool {
    text(item, "role") == Some("assistant")
        && exactly(part, &["type", "refusal"])
        && kind(part) == Some("refusal")
        && text(part, "refusal").is_some()
}

fn text_item(item: &Value, output_parts: bool) -> bool {
    if output_parts && let Some(valid) = tools::openai_item(item) {
        return valid;
    }
    if item.as_object().is_none() || item.get("id").is_some() {
        return false;
    }
    match item_kind(item) {
        Some("function_call") => text(item, "call_id").and(text(item, "arguments")).is_some(),
        Some("function_call_output") => {
            text(item, "call_id").is_some()
                && (text(item, "output").is_some()
                    || output_parts && text_output_parts(item.get("output")))
        }
        Some("message") => {
            matches!(text(item, "role"), Some("developer" | "system" | "user" | "assistant"))
                && match item.get("content") {
                    Some(Value::String(_)) => true,
                    Some(Value::Array(parts)) => {
                        !parts.is_empty()
                            && parts.iter().all(|part| {
                                output_parts && assistant_refusal(item, part)
                                    || matches!(kind(part), Some("input_text" | "output_text"))
                                        && text(part, "text").is_some()
                            })
                    }
                    _ => false,
                }
        }
        _ => false,
    }
}

fn is_text_input(input: Option<&Value>, output_parts: bool, reasoning: bool) -> bool {
    match input {
        Some(Value::String(_)) => true,
        Some(Value::Array(items)) => {
            !items.is_empty()
                && items.iter().all(|item| {
                    if reasoning && kind(item) == Some("reasoning") {
                        encrypted_reasoning(item)
                    } else {
                        text_item(item, output_parts)
                    }
                })
        }
        _ => false,
    }
}

/// A choice limited to functions declared in the same request.
fn allowed_tools(choice: &Value, tools: &[Value]) -> bool {
    exactly(choice, &["type", "mode", "tools"])
        && kind(choice) == Some("allowed_tools")
        && matches!(text(choice, "mode"), Some("auto" | "required"))
        && choice.get("tools").and_then(Value::as_array).is_some_and(|chosen| {
            !chosen.is_empty()
                && chosen.iter().all(|tool| {
                    exactly(tool, &["type", "name"])
                        && kind(tool) == Some("function")
                        && nonblank(tool.get("name")).is_some_and(|name| {
                            tools.iter().any(|declared| {
                                kind(declared) == Some("function")
                                    && text(declared, "name") == Some(name)
                            })
                        })
                })
        })
}

/// Everything but the input. `openai` allows what only OpenAI itself accepts.
pub(crate) fn options(body: &Value, openai: bool) -> Result<(), GatewayError> {
    let fields = body.as_object().unwrap_or_default();
    let known = fields
        .iter()
        .all(|(name, _)| ALLOWED.contains(&&**name) || openai && name == "prompt_cache_key");
    let no_tools = Vec::new();
    let tools = match body.get("tools") {
        None => Some(&no_tools),
        Some(Value::Array(tools)) => Some(tools),
        Some(_) => None,
    };
    let valid = known
        && absent_or_text(body, "prompt_cache_key")
        && nonblank(body.get("model")).is_some()
        && body.get("stream").is_none_or(|stream| stream.as_bool().is_some())
        && absent_or_false(body, "store")
        && absent_or_false(body, "background")
        && absent_or(body, "service_tier", "default")
        && tools.is_some_and(|tools| {
            tools
                .iter()
                .all(|tool| kind(tool) == Some("function") || openai && tools::openai_tool(tool))
                && body.get("tool_choice").is_none_or(|choice| {
                    matches!(choice.as_str(), Some("auto" | "none" | "required"))
                        || kind(choice) == Some("function")
                        || openai && allowed_tools(choice, tools)
                })
        });
    if valid { Ok(()) } else { Err(GatewayError::unsupported(UNSUPPORTED)) }
}

pub(crate) fn request(body: &Value, openai: bool, reasoning: bool) -> Result<(), GatewayError> {
    options(body, openai)?;
    if is_text_input(body.get("input"), openai, reasoning) {
        Ok(())
    } else {
        Err(GatewayError::unsupported(UNSUPPORTED))
    }
}

/// Counting takes inline text and a truncation policy, nothing else.
pub(crate) fn input_tokens(body: &Value) -> Result<(), GatewayError> {
    request(body, false, false)?;
    let plain = |item: &Value| {
        item_kind(item) == Some("message")
            && only(item, &["type", "role", "content"])
            // Assistant history can be a plain string. In lists, only input_text carries no
            // citations.
            && (text(item, "content").is_some()
                || text(item, "role") != Some("assistant")
                    && text_output_parts(item.get("content")))
    };
    let valid = only(body, &["model", "input", "instructions", "truncation"])
        && absent_or_text(body, "instructions")
        && body
            .get("truncation")
            .is_none_or(|value| matches!(value.as_str(), Some("auto" | "disabled")))
        && body.get("input").and_then(Value::as_array).unwrap_or_default().iter().all(plain);
    if valid {
        Ok(())
    } else {
        Err(GatewayError::unsupported("Unsupported OpenAI Responses input token count request"))
    }
}

/// The function name pattern of `openai_response_contract.py`.
fn is_name(value: Option<&Value>) -> bool {
    value.and_then(Value::as_str).is_some_and(|name| {
        (1..=64).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// Messages of plain text, and with `replay` complete rounds of function calls.
pub(crate) fn strict_input(input: Option<&Value>, replay: bool) -> bool {
    let items = match input {
        Some(Value::String(_)) => return true,
        Some(Value::Array(items)) if !items.is_empty() => items,
        _ => return false,
    };
    // Each call needs exactly one result before the next message.
    let mut pending: Vec<&str> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let valid = match item_kind(item) {
            Some("function_call") if replay => {
                exactly(item, &["type", "name", "arguments", "call_id"])
                    && is_name(item.get("name"))
                    && text(item, "arguments").is_some_and(|text| !text.is_empty())
                    && nonblank(item.get("call_id")).is_some_and(|id| {
                        pending.push(id);
                        seen.insert(id)
                    })
            }
            Some("function_call_output") if replay => {
                let call = nonblank(item.get("call_id"));
                let at = pending.iter().position(|id| Some(*id) == call);
                at.map(|at| pending.swap_remove(at)).is_some()
                    && exactly(item, &["type", "call_id", "output"])
                    && (text(item, "output").is_some() || text_output_parts(item.get("output")))
            }
            Some("message") => pending.is_empty() && strict_message(item),
            _ => false,
        };
        if !valid {
            return false;
        }
    }
    pending.is_empty()
}

fn strict_message(item: &Value) -> bool {
    let role = text(item, "role");
    only(item, &["type", "role", "content"])
        && matches!(role, Some("system" | "developer" | "user" | "assistant"))
        && match item.get("content") {
            Some(Value::String(_)) => true,
            Some(Value::Array(parts)) => {
                !parts.is_empty()
                    && parts.iter().all(|part| {
                        exactly(part, &["type", "text"])
                            && text(part, "text").is_some()
                            && match kind(part) {
                                Some("input_text") => true,
                                Some("output_text") => role == Some("assistant"),
                                _ => false,
                            }
                    })
            }
            _ => false,
        }
}

/// What Azure accepts beyond [`request`].
pub(crate) fn azure(body: &Value) -> Result<(), GatewayError> {
    let tools = match body.get("tools") {
        None => true,
        Some(Value::Array(tools)) => tools
            .iter()
            .all(|tool| only(tool, &["type", "name", "description", "parameters", "strict"])),
        Some(_) => false,
    };
    let choice = body
        .get("tool_choice")
        .is_none_or(|choice| choice.as_object().is_none() || exactly(choice, &["type", "name"]));
    if absent_or_empty(body, "include") && strict_input(body.get("input"), true) && tools && choice
    {
        Ok(())
    } else {
        Err(GatewayError::unsupported("Unsupported Azure Responses request"))
    }
}
