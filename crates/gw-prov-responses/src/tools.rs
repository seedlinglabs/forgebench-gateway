//! The tools and input items that only OpenAI itself accepts. Codex sends most of them.
//!
//! Every shape is named field by field: a tool that the provider runs and charges for by use must
//! never pass as one that the client runs.

use crate::json::{encode, exactly, only, text};
use crate::rules::{has_item_id, text_output_parts};
use gw_types::{GatewayError, Value};

/// Codex describes its installation and session here. OpenAI's API reference has no such field.
const CLIENT_ONLY: &str = "client_metadata";

fn kind(value: &Value) -> Option<&str> {
    text(value, "type")
}

/// `[A-Za-z0-9_-]{1,128}`
fn is_named(tool: &Value) -> bool {
    text(tool, "name").is_some_and(|name| {
        (1..=128).contains(&name.len())
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

fn optional(tool: &Value, name: &str, right: fn(&Value) -> bool) -> bool {
    tool.get(name).is_none_or(|value| value.is_null() || right(value))
}

/// A function or custom tool that the client runs itself, with no field that changes who runs it.
fn client_tool(tool: &Value) -> bool {
    let is_text = |value: &Value| value.as_str().is_some();
    let is_object = |value: &Value| value.as_object().is_some();
    if !is_named(tool) || !optional(tool, "description", is_text) {
        return false;
    }
    match kind(tool) {
        Some("function") => {
            only(tool, &["type", "name", "description", "parameters", "strict", "output_schema"])
                && optional(tool, "parameters", is_object)
                && optional(tool, "strict", |value| value.as_bool().is_some())
                && optional(tool, "output_schema", is_object)
        }
        Some("custom") => {
            only(tool, &["type", "name", "description", "format"])
                && tool.get("format").is_none_or(|format| match kind(format) {
                    Some("text") => exactly(format, &["type"]),
                    Some("grammar") => {
                        exactly(format, &["type", "syntax", "definition"])
                            && text(format, "syntax").and(text(format, "definition")).is_some()
                    }
                    _ => false,
                })
        }
        _ => false,
    }
}

/// A tool that OpenAI accepts, beyond the plain functions that every provider gets.
pub(crate) fn openai_tool(tool: &Value) -> bool {
    match kind(tool) {
        Some("namespace") => {
            exactly(tool, &["type", "name", "description", "tools"])
                && is_named(tool)
                && text(tool, "description").is_some()
                && tool
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| !tools.is_empty() && tools.iter().all(client_tool))
        }
        Some("web_search") => only(
            tool,
            &[
                "type",
                "external_web_access",
                "filters",
                "user_location",
                "search_context_size",
                "search_content_types",
                "image_settings",
            ],
        ),
        _ => client_tool(tool),
    }
}

/// `None` if the item is none of OpenAI's own. The IDs of such items were taken out before.
pub(crate) fn openai_item(item: &Value) -> Option<bool> {
    Some(match kind(item)? {
        "additional_tools" => {
            exactly(item, &["type", "role", "tools"])
                && text(item, "role") == Some("developer")
                && item
                    .get("tools")
                    .and_then(Value::as_array)
                    .is_some_and(|tools| tools.iter().all(openai_tool))
        }
        // An earlier search. It was charged when it ran.
        "web_search_call" => {
            only(item, &["type", "id", "status", "action"])
                && item.get("action").is_some_and(|action| action.as_object().is_some())
                && item.get("id").is_none_or(|id| has_item_id(Some(id), "ws_"))
                && matches!(text(item, "status"), Some("completed" | "failed"))
        }
        "custom_tool_call" => {
            only(item, &["type", "call_id", "name", "input", "namespace"])
                && ["call_id", "name", "input"].iter().all(|name| text(item, name).is_some())
                && item.get("namespace").is_none_or(|space| space.as_str().is_some())
        }
        "custom_tool_call_output" => {
            exactly(item, &["type", "call_id", "output"])
                && text(item, "call_id").is_some()
                && (text(item, "output").is_some() || text_output_parts(item.get("output")))
        }
        _ => return None,
    })
}

/// Take out the ID that a client gave to an item. Nothing is stored upstream, so no later request
/// can refer to it. False if the item is something else.
pub(crate) fn drop_client_id(item: &mut Value) -> bool {
    let prefix = match kind(item) {
        _ if text(item, "role") == Some("assistant") => return false,
        Some("message") => "msg_",
        Some("function_call_output") => "fco_",
        Some("custom_tool_call") => "ctc_",
        Some("custom_tool_call_output") => "ctco_",
        Some("additional_tools") => "at_",
        _ => return false,
    };
    if !has_item_id(item.get("id"), prefix) {
        return false;
    }
    item.remove("id");
    if prefix == "ctc_" && text(item, "status") == Some("completed") {
        item.remove("status");
    }
    true
}

/// Drop the one top-level field that only Codex and its own service understand. True if it was
/// there.
pub(crate) fn drop_client_metadata(body: &mut Value) -> Result<bool, GatewayError> {
    let texts = |members: &[(String, Value)]| members.iter().all(|(_, v)| v.as_str().is_some());
    match body.remove(CLIENT_ONLY) {
        None => Ok(false),
        Some(metadata) if metadata.is_null() || metadata.as_object().is_some_and(texts) => Ok(true),
        Some(_) => Err(GatewayError::unsupported(crate::rules::UNSUPPORTED)),
    }
}

fn items(body: &Value) -> &[Value] {
    body.get("input").and_then(Value::as_array).unwrap_or_default()
}

/// Every declared tool, wherever the validated request declares it.
fn offered(body: &Value) -> impl Iterator<Item = &Value> {
    let top = body.get("tools").and_then(Value::as_array).unwrap_or_default();
    let added = items(body).iter().filter(|item| kind(item) == Some("additional_tools"));
    top.iter()
        .chain(added.flat_map(|i| i.get("tools").and_then(Value::as_array).unwrap_or_default()))
}

/// Whether OpenAI may run a tool that it charges for by use. The text that a search brings in is
/// input that nobody can foresee.
pub(crate) fn hosted(body: &Value) -> bool {
    offered(body).any(|tool| kind(tool) == Some("web_search"))
}

fn sized_item(item: &Value) -> Value {
    let get = |name: &str| text(item, name).unwrap_or_default();
    let call = |call_id: &str, name: String, arguments: String| {
        Value::Object(vec![
            ("type".into(), "function_call".into()),
            ("call_id".into(), call_id.into()),
            ("name".into(), name.into()),
            ("arguments".into(), arguments.into()),
        ])
    };
    let space = text(item, "namespace");
    let name = || space.map_or(get("name").into(), |space| format!("{space}.{}", get("name")));
    match kind(item) {
        Some("web_search_call") => {
            let action = item.get("action").and_then(encode).unwrap_or_default();
            call(get("id"), "web_search_call".into(), action)
        }
        Some("custom_tool_call_output") => {
            let mut item = item.clone();
            item.set("type", "function_call_output".into());
            item
        }
        Some("custom_tool_call") => call(get("call_id"), name(), get("input").into()),
        Some("function_call") if space.is_some() => {
            call(get("call_id"), name(), get("arguments").into())
        }
        _ => item.clone(),
    }
}

/// The body with OpenAI's own shapes as plain functions and calls, for estimates only. Tools count
/// wherever the request declares them. `None` if the body has none of these shapes.
pub(crate) fn sized(body: &Value) -> Option<Value> {
    const OWN: [&str; 4] =
        ["custom_tool_call", "custom_tool_call_output", "additional_tools", "web_search_call"];
    let input = items(body);
    let own = |item: &Value| {
        kind(item).is_some_and(|kind| OWN.contains(&kind)) || item.get("namespace").is_some()
    };
    if !input.iter().any(own) {
        return None;
    }
    let tools: Vec<Value> = offered(body).cloned().collect();
    let input = input.iter().filter(|item| kind(item) != Some("additional_tools"));
    let input = Value::Array(input.map(sized_item).collect());
    let mut members: Vec<(String, Value)> = body.as_object()?.to_vec();
    members.retain(|(name, _)| name != "input" && name != "tools");
    members.push(("input".into(), input));
    if !tools.is_empty() {
        members.push(("tools".into(), Value::Array(tools)));
    }
    Some(Value::Object(members))
}
