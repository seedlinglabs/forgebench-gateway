//! The text of a Messages or Responses request, for prompt estimates.
//!
//! These views leave out images, documents and, where noted, history. They only size a
//! request: always send the original structure.

use crate::scan::truthy;
use gw_types::Value;
use std::borrow::Cow;

/// One text with the role it is counted under.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ViewMessage<'a> {
    /// `system`, `user`, `assistant` or `tool`.
    pub role: &'static str,
    /// Never empty.
    pub content: Cow<'a, str>,
}

type View<'a> = Vec<ViewMessage<'a>>;

fn list(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).unwrap_or_default()
}

fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(Value::as_str)
}

/// The text of a text block, or of a plain string in a list of blocks.
fn block_text(block: &Value) -> Option<&str> {
    let kind = block.get("type").filter(|kind| !kind.is_null());
    let is_text =
        kind.is_none_or(|k| matches!(k.as_str(), Some("text" | "input_text" | "output_text")));
    block.as_str().or_else(|| text(block, "text").filter(|_| is_text)).filter(|t| !t.is_empty())
}

fn push<'a>(view: &mut View<'a>, role: &'static str, content: Cow<'a, str>) {
    if !content.is_empty() {
        view.push(ViewMessage { role, content });
    }
}

fn join<'a>(mut parts: impl Iterator<Item = &'a str>) -> Cow<'a, str> {
    let first = parts.next().unwrap_or_default();
    let Some(second) = parts.next() else { return Cow::Borrowed(first) };
    let mut all = format!("{first}\n{second}");
    for part in parts {
        all.push('\n');
        all.push_str(part);
    }
    Cow::Owned(all)
}

/// All texts of a string or a list of blocks, one per line.
fn joined(content: Option<&Value>) -> Cow<'_, str> {
    match content {
        Some(Value::String(text)) => Cow::Borrowed(text),
        other => join(list(other).iter().filter_map(block_text)),
    }
}

/// The texts of a string or a list of blocks, one message each.
fn slots<'a>(view: &mut View<'a>, role: &'static str, content: Option<&'a Value>) {
    match content {
        Some(Value::String(text)) => push(view, role, Cow::Borrowed(text)),
        other => {
            for text in list(other).iter().filter_map(block_text) {
                push(view, role, Cow::Borrowed(text));
            }
        }
    }
}

/// System prompt, user texts and tool results of a Messages request. Without assistant turns.
pub fn anthropic_view(body: &Value) -> Vec<ViewMessage<'_>> {
    let mut view = View::new();
    push(&mut view, "system", joined(body.get("system")));
    for message in list(body.get("messages")) {
        if text(message, "role") != Some("user") {
            continue;
        }
        let content = message.get("content");
        if let Some(text) = content.and_then(Value::as_str) {
            push(&mut view, "user", Cow::Borrowed(text));
            continue;
        }
        let blocks = list(content);
        for block in blocks.iter().filter(|b| text(b, "type") == Some("tool_result")) {
            push(&mut view, "tool", joined(block.get("content")));
        }
        let texts = blocks.iter().filter(|b| text(b, "type") == Some("text"));
        let texts = texts.filter_map(|b| text(b, "text")).filter(|t| !t.is_empty());
        push(&mut view, "user", join(texts));
    }
    view
}

/// `item.type`, which may be left out for a message.
fn item_kind(item: &Value) -> Option<&str> {
    match item.get("type").filter(|kind| truthy(Some(kind))) {
        Some(kind) => kind.as_str(),
        None => item.get("role").map(|_| "message"),
    }
}

fn prompt_role(item: &Value) -> Option<&'static str> {
    match text(item, "role")? {
        "user" => Some("user"),
        "system" | "developer" => Some("system"),
        _ => None,
    }
}

/// Instructions, input texts and function results of a Responses request. Without assistant
/// turns, one message per item.
pub fn responses_view(body: &Value) -> Vec<ViewMessage<'_>> {
    let mut view = View::new();
    push(&mut view, "system", Cow::Borrowed(text(body, "instructions").unwrap_or_default()));
    let input = body.get("input");
    if let Some(text) = input.and_then(Value::as_str) {
        push(&mut view, "user", Cow::Borrowed(text));
    }
    for item in list(input) {
        match (item_kind(item), prompt_role(item)) {
            (Some("message"), Some(role)) => push(&mut view, role, joined(item.get("content"))),
            (Some("function_call_output"), _) => {
                push(&mut view, "tool", joined(item.get("output")))
            }
            _ => {}
        }
    }
    view
}

/// Like [`responses_view`], but with assistant turns and one message per text. `replay` adds
/// what a stateless provider gets back as prompt text: call IDs, names and arguments.
pub fn responses_slots(body: &Value, replay: bool) -> Vec<ViewMessage<'_>> {
    let mut view = View::new();
    slots(&mut view, "system", body.get("instructions"));
    let input = body.get("input");
    if let Some(text) = input.and_then(Value::as_str) {
        push(&mut view, "user", Cow::Borrowed(text));
    }
    for item in list(input) {
        let mut id = |role, name| {
            push(&mut view, role, Cow::Borrowed(text(item, name).unwrap_or_default()));
        };
        match item_kind(item) {
            Some("message") => {
                let assistant = (text(item, "role") == Some("assistant")).then_some("assistant");
                if let Some(role) = prompt_role(item).or(assistant) {
                    slots(&mut view, role, item.get("content"));
                }
            }
            Some("function_call") if replay => {
                for name in ["call_id", "name", "arguments"] {
                    id("assistant", name);
                }
            }
            Some("function_call_output") => {
                if replay {
                    id("tool", "call_id");
                }
                slots(&mut view, "tool", item.get("output"));
            }
            _ => {}
        }
    }
    view
}
