//! Edits of parsed messages and tools. Each function says whether it changed anything, because
//! only changed parts are written again.

use crate::request::{Checked, Refusal};
use gw_types::Value;
use gw_wire::regex::{self, Bad};

pub(crate) const CACHE: &str = "cache_control";
const ROLES: [&str; 5] = ["system", "user", "assistant", "tool", "developer"];

fn members(value: &mut Value) -> Option<&mut Vec<(String, Value)>> {
    if let Value::Object(members) = value { Some(members) } else { None }
}

pub(crate) fn items(value: &mut Value) -> Option<&mut Vec<Value>> {
    if let Value::Array(items) = value { Some(items) } else { None }
}

pub(crate) fn is(value: Option<&Value>, text: &str) -> bool {
    value.and_then(Value::as_str) == Some(text)
}

/// Python's truth value.
pub(crate) fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64() != 0.0,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}

/// Remove a member at any depth.
pub(crate) fn strip_key(value: &mut Value, name: &str) -> bool {
    match value {
        Value::Object(members) => {
            let before = members.len();
            members.retain(|(key, _)| key != name);
            let mut changed = members.len() != before;
            for (_, child) in members {
                changed |= strip_key(child, name);
            }
            changed
        }
        Value::Array(items) => {
            items.iter_mut().fold(false, |changed, item| strip_key(item, name) | changed)
        }
        _ => false,
    }
}

// --- messages --------------------------------------------------------------------------------

const REPLAYED: [&str; 6] =
    ["refusal", "annotations", "audio", "function_call", "parsed", "provider_specific_fields"];

/// Remove what SDKs add to a reply they send back: null fields, parsed copies and stream indexes.
pub(crate) fn replay_message(message: &mut Value, direct_openai: bool) -> bool {
    if !is(message.get("role"), "assistant") {
        return false;
    }
    let Some(all) = members(message) else { return false };
    let before = all.len();
    all.retain(|(key, value)| match &**key {
        "parsed" => false,
        "annotations" => !value.is_null() && value.as_array().is_none_or(|a| !a.is_empty()),
        "provider_specific_fields" if direct_openai => match value.as_object() {
            // Older proxies wrap an unset refusal even on plain text replies.
            Some([]) => false,
            Some([(name, Value::Null)]) => name != "refusal",
            _ => true,
        },
        "tool_calls" => !value.is_null(),
        key => !(REPLAYED.contains(&key) && key != "provider_specific_fields" && value.is_null()),
    });
    let mut changed = all.len() != before;
    let calls = all.iter_mut().find(|(key, _)| key == "tool_calls");
    let calls = calls.and_then(|(_, calls)| items(calls));
    for (position, call) in calls.into_iter().flatten().enumerate() {
        // Only a redundant stream index is metadata. Any other one stays, for the provider to
        // judge.
        let index = call.get("index").and_then(Value::as_u64);
        if index.is_some_and(|i| usize::try_from(i) == Ok(position)) {
            changed |= call.remove("index").is_some();
        }
        if let Some(function) = members(call)
            .and_then(|call| call.iter_mut().find(|(key, _)| key == "function"))
            .map(|(_, function)| function)
        {
            changed |= function.remove("parsed_arguments").is_some();
        }
    }
    changed
}

fn user_part(part: &mut Value) -> Checked<bool> {
    match part.get("type").and_then(Value::as_str) {
        Some("text") => return Ok(false),
        Some("image_url") => {}
        _ => return Err(Refusal::Unsupported),
    }
    let image = members(part).and_then(|part| part.iter_mut().find(|(key, _)| key == "image_url"));
    Ok(match image {
        Some((_, image @ Value::String(_))) => {
            let url = std::mem::replace(image, Value::Null);
            *image = Value::Object(vec![("url".into(), url)]);
            true
        }
        Some((_, image)) => image.remove("format").is_some(),
        None => false,
    })
}

/// The checks and changes that every provider here needs. Python's `_message`.
pub(crate) fn message(message: &mut Value) -> Checked<bool> {
    let role = message.get("role").and_then(Value::as_str).ok_or(Refusal::Unsupported)?;
    if !ROLES.contains(&role) {
        return Err(Refusal::Unsupported);
    }
    let (user, tool, assistant) = (role == "user", role == "tool", role == "assistant");
    if role == "developer" {
        // The provider never sees the other fields.
        let content = message.remove("content").unwrap_or(Value::Null);
        *message =
            Value::Object(vec![("role".into(), "system".into()), ("content".into(), content)]);
        return Ok(true);
    }
    let mut changed = false;
    let mut nulls = message.as_object().unwrap_or_default().iter().filter(|(_, v)| v.is_null());
    if let Some((name, _)) = nulls.next() {
        if !assistant || name != "content" || nulls.next().is_some() {
            return Err(Refusal::Unsupported);
        }
        message.remove("content");
        changed = true;
    }
    let content = members(message).and_then(|m| m.iter_mut().find(|(key, _)| key == "content"));
    if let Some((_, Value::Array(parts))) = content {
        if tool {
            return Err(Refusal::Unsupported);
        }
        for part in parts {
            if user {
                changed |= user_part(part)?;
            } else if !is(part.get("type"), "text") {
                return Err(Refusal::Unsupported);
            }
        }
    }
    Ok(changed)
}

/// OpenRouter: move a cache mark from the message into its last content block.
pub(crate) fn move_cache_control(message: &mut Value) -> Checked<bool> {
    let Some(control) = message.remove(CACHE) else { return Ok(false) };
    if control.is_null() {
        return Ok(true);
    }
    let mark = (CACHE.to_owned(), control);
    let content = message.get("content").cloned().unwrap_or(Value::Null);
    let content = match content {
        Value::Array(mut parts) => {
            if let Some(last) = parts.last_mut() {
                if last.as_object().is_none() {
                    return Err(Refusal::Unsupported);
                }
                last.set(CACHE, mark.1);
            }
            Value::Array(parts)
        }
        text => Value::Array(vec![Value::Object(vec![
            ("type".into(), "text".into()),
            ("text".into(), text),
            mark,
        ])]),
    };
    message.set("content", content);
    Ok(true)
}

/// Whether Mistral takes this call ID as it is.
pub(crate) fn is_mistral_id(id: &[u8]) -> bool {
    id.len() == 9 && id.iter().all(u8::is_ascii_alphanumeric)
}

/// Mistral: nine ASCII letters or digits for each call and its results, and no reasoning.
/// Sets the entry of each changed message in `changed`.
pub(crate) fn mistral_messages(messages: &mut [Value], changed: &mut [bool]) -> Checked<()> {
    let text = |id: Option<&Value>| {
        let id = id.and_then(Value::as_str).filter(|id| !id.is_empty() && *id != "null");
        id.map(str::to_owned).ok_or(Refusal::Unsupported)
    };
    let mut ids: Vec<(String, Option<String>)> = Vec::new();
    let mut seen = std::collections::HashMap::new();
    let mut note = |id: String| {
        seen.entry(id.clone()).or_insert_with(|| {
            ids.push((id, None));
            ids.len() - 1
        });
    };
    for (message, changed) in messages.iter_mut().zip(changed.iter_mut()) {
        *changed |= message.remove("reasoning_content").is_some();
        if let Some(calls) = message.get("tool_calls") {
            for call in calls.as_array().ok_or(Refusal::Unsupported)? {
                note(text(call.get("id"))?);
            }
        }
        if is(message.get("role"), "tool") {
            note(text(message.get("tool_call_id"))?);
        }
    }
    // IDs that are fine keep their value, even if they come later in the history.
    let mut fresh = (0..ids.len()).map(|i| format!("t{i:08}")).filter(|id| !seen.contains_key(id));
    for (id, new) in &mut ids {
        if !is_mistral_id(id.as_bytes()) {
            *new = Some(fresh.next().ok_or(Refusal::Unsupported)?);
        }
    }
    let new_id = |id: Option<&Value>| {
        let at = *seen.get(id.and_then(Value::as_str)?)?;
        ids.get(at)?.1.as_deref()
    };
    for (message, changed) in messages.iter_mut().zip(changed) {
        if is(message.get("role"), "tool")
            && let Some(id) = new_id(message.get("tool_call_id"))
        {
            *changed |= message.set("tool_call_id", id.into());
        }
        let calls = members(message).and_then(|m| m.iter_mut().find(|(k, _)| k == "tool_calls"));
        for call in calls.and_then(|(_, calls)| items(calls)).into_iter().flatten() {
            if let Some(id) = new_id(call.get("id")) {
                *changed |= call.set("id", id.into());
            }
        }
    }
    Ok(())
}

// --- tools -----------------------------------------------------------------------------------

/// Combinators that OpenAI refuses at the root of a tool's parameters.
pub(crate) const COMBINATORS: [&str; 6] = ["oneOf", "anyOf", "allOf", "enum", "const", "not"];
/// The deepest schema that is still cleaned.
pub(crate) const MAX_SCHEMA_DEPTH: usize = 128;

fn valid_pattern(value: &str) -> Checked<bool> {
    let verdict = regex::check(value);
    if verdict.names_a_character {
        return Err(Refusal::Unsupported);
    }
    match verdict.result {
        Ok(()) => Ok(true),
        Err(Bad::Pattern) => Ok(false),
        Err(Bad::Other) => Err(Refusal::Unsupported),
    }
}

/// Drop patterns that Python can't compile. A `pattern` inside a default or an example is data.
fn clean_schema(schema: &mut Value, depth: usize) -> Checked<bool> {
    let Some(all) = members(schema) else { return Ok(false) };
    if depth > MAX_SCHEMA_DEPTH {
        return Err(Refusal::Unsupported);
    }
    let mut changed = false;
    let mut kept = Vec::with_capacity(all.len());
    for (key, mut value) in std::mem::take(all) {
        match (&*key, &mut value) {
            ("pattern", Value::String(pattern)) => {
                if !valid_pattern(pattern)? {
                    changed = true;
                    continue;
                }
            }
            (
                "properties" | "patternProperties" | "dependentSchemas" | "definitions" | "$defs",
                Value::Object(schemas),
            ) => {
                let mut inner = Vec::with_capacity(schemas.len());
                for (name, mut child) in std::mem::take(schemas) {
                    if key == "patternProperties" && !valid_pattern(&name)? {
                        changed = true;
                        continue;
                    }
                    changed |= clean_schema(&mut child, depth + 1)?;
                    inner.push((name, child));
                }
                *schemas = inner;
            }
            ("items" | "prefixItems" | "allOf" | "anyOf" | "oneOf", Value::Array(schemas)) => {
                for child in schemas {
                    changed |= clean_schema(child, depth + 1)?;
                }
            }
            (
                "items"
                | "additionalItems"
                | "additionalProperties"
                | "contains"
                | "if"
                | "then"
                | "else"
                | "not"
                | "propertyNames"
                | "unevaluatedItems"
                | "unevaluatedProperties",
                child,
            ) => changed |= clean_schema(child, depth + 1)?,
            _ => {}
        }
        kept.push((key, value));
    }
    *all = kept;
    Ok(changed)
}

/// Clean every function's parameters. Python's `_clean_tools`.
pub(crate) fn clean_tools(tools: &mut Value, openai_host: bool) -> Checked<bool> {
    let mut changed = false;
    for tool in items(tools).ok_or(Refusal::Unsupported)? {
        let tool = members(tool).ok_or(Refusal::Unsupported)?;
        let function = tool.iter_mut().find(|(key, _)| key == "function");
        let parameters = function
            .and_then(|(_, function)| members(function))
            .and_then(|function| function.iter_mut().find(|(key, _)| key == "parameters"));
        let Some((_, parameters)) = parameters else { continue };
        if openai_host && COMBINATORS.iter().any(|name| parameters.get(name).is_some()) {
            return Err(Refusal::Unsupported);
        }
        changed |= clean_schema(parameters, 0)?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use gw_types::{JsonText, PyStyle, py_dumps};

    fn value(text: &str) -> Value {
        JsonText::client(Bytes::copy_from_slice(text.as_bytes())).unwrap().value()
    }

    #[track_caller]
    fn edits(before: &str, after: &str, edit: impl Fn(&mut Value) -> bool) {
        let mut tree = value(before);
        assert_eq!(edit(&mut tree), before != after);
        assert_eq!(py_dumps(&tree, PyStyle::CompactUnicode).unwrap(), after);
    }

    #[test]
    fn replay_drops_only_what_sdks_add() {
        edits(
            r#"{"role":"assistant","content":null,"refusal":null,"annotations":[],"parsed":{},"provider_specific_fields":{"refusal":null},"tool_calls":[{"index":0,"function":{"name":"f","parsed_arguments":{}}},{"index":0}]}"#,
            r#"{"role":"assistant","content":null,"tool_calls":[{"function":{"name":"f"}},{"index":0}]}"#,
            |m| replay_message(m, true),
        );
        let user = r#"{"role":"user","refusal":null,"parsed":1}"#;
        edits(user, user, |m| replay_message(m, true));
    }

    #[test]
    fn schemas_lose_only_broken_patterns() {
        edits(
            r#"[{"function":{"parameters":{"pattern":"(","default":{"pattern":"("},"properties":{"pattern":{"pattern":"a+"}},"patternProperties":{"[":{},"x":{"items":[{"pattern":"*"}]}}}}}]"#,
            r#"[{"function":{"parameters":{"default":{"pattern":"("},"properties":{"pattern":{"pattern":"a+"}},"patternProperties":{"x":{"items":[{}]}}}}}]"#,
            |t| clean_tools(t, true).unwrap(),
        );
        let root = value(r#"[{"function":{"parameters":{"anyOf":[]}}}]"#);
        assert!(clean_tools(&mut root.clone(), true).is_err());
        assert_eq!(clean_tools(&mut root.clone(), false).ok(), Some(false));
    }

    #[test]
    fn mistral_ids_stay_paired() {
        let mut all = vec![
            value(r#"{"role":"assistant","tool_calls":[{"id":"call_1"},{"id":"t00000000"}]}"#),
            value(r#"{"role":"tool","tool_call_id":"call_1"}"#),
            value(r#"{"role":"tool","tool_call_id":"t00000000"}"#),
        ];
        let mut changed = [false; 3];
        mistral_messages(&mut all, &mut changed).unwrap();
        assert_eq!(changed, [true, true, false]);
        assert!(is(all[1].get("tool_call_id"), "t00000001"));
        assert!(is(
            all[0].get("tool_calls").unwrap().as_array().unwrap()[0].get("id"),
            "t00000001"
        ));
    }
}
