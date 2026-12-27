//! Provider resource handles cannot follow an alias across credentials, so a
//! request that carries one must not use a pool.

use crate::{
    json::{array, get, object, objects, present, string, truthy},
    types::{Operation, Value},
};

type Members = [(String, Value)];

/// True if the request refers to state held by one provider account. A body
/// that is not an object refers to nothing.
pub fn requires_single_deployment(op: Operation, body: &Value) -> bool {
    let Some(body) = object(Some(body)) else {
        return false;
    };
    if [
        "previous_response_id",
        "conversation",
        "previous_interaction_id",
    ]
    .iter()
    .any(|key| present(get(body, key)))
    {
        return true;
    }
    match op {
        // The encrypted result is bound to the credential that made it.
        Operation::Compact => true,
        Operation::Messages | Operation::CountTokens => messages_state(body),
        Operation::Chat => objects(get(body, "messages")).any(chat_state),
        Operation::Responses => objects(get(body, "input")).any(response_state),
        _ => false,
    }
}

fn messages_state(body: &Members) -> bool {
    match get(body, "container") {
        Some(Value::String(_)) => return true,
        Some(Value::Object(container)) => {
            let custom = |skill: &Members| {
                string(get(skill, "type")) == Some("custom") && present(get(skill, "skill_id"))
            };
            if present(get(container, "id")) || objects(get(container, "skills")).any(custom) {
                return true;
            }
        }
        _ => {}
    }
    // Follow only content and document sources, including nested tool results
    // and execution outputs. Tool inputs, schemas and metadata are caller data.
    let mut pending: Vec<&Value> = objects(get(body, "messages"))
        .filter_map(|message| get(message, "content"))
        .collect();
    while let Some(block) = pending.pop() {
        match block {
            Value::Array(items) => pending.extend(items),
            Value::Object(block) => {
                if present(get(block, "file_id")) || sealed_thought(block) {
                    return true;
                }
                pending.extend(get(block, "source"));
                pending.extend(get(block, "content"));
            }
            _ => {}
        }
    }
    false
}

fn sealed_thought(block: &Members) -> bool {
    match string(get(block, "type")) {
        Some("thinking") => present(get(block, "signature")),
        Some("redacted_thinking") => present(get(block, "data")),
        _ => false,
    }
}

fn chat_state(message: &Members) -> bool {
    if string(get(message, "role")) == Some("assistant") && signed_assistant(message) {
        return true;
    }
    if object(get(message, "audio")).is_some_and(|audio| present(get(audio, "id"))) {
        return true;
    }
    // Developer content passes through the native role rewrite.
    objects(get(message, "content")).any(|part| {
        sealed_thought(part)
            || object(get(part, "file")).is_some_and(|file| present(get(file, "file_id")))
    })
}

/// The three places the Gemini Chat adapter gets signatures from. Strings,
/// function arguments and arbitrary metadata are not searched.
fn signed_assistant(message: &Members) -> bool {
    if objects(get(message, "thinking_blocks")).any(sealed_thought) {
        return true;
    }
    let field = |source: Option<&Members>, name: &str| {
        source
            .and_then(|source| object(get(source, "provider_specific_fields")))
            .is_some_and(|fields| truthy(get(fields, name)))
    };
    if field(Some(message), "thought_signatures") {
        return true;
    }
    objects(get(message, "tool_calls")).any(|call| {
        string(get(call, "id"))
            .and_then(|id| id.split_once("__thought__"))
            .is_some_and(|(_, signature)| !signature.is_empty())
            || field(Some(call), "thought_signature")
            || field(object(get(call, "function")), "thought_signature")
    })
}

/// The text-only adapter excludes stored input items, but forwards output_text
/// annotations, which can cite provider files.
fn response_state(item: &Members) -> bool {
    matches!(string(get(item, "type")), Some("compaction" | "reasoning"))
        || objects(get(item, "content")).any(|part| {
            array(get(part, "annotations")).is_some()
                && objects(get(part, "annotations")).any(|note| present(get(note, "file_id")))
        })
}
