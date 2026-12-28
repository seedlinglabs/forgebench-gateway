//! What a stored request may contain. Ports `openai_response_contract.py`,
//! `stored_functions.py` and `standalone_stored_request.py`.
//!
//! Everything here is a closed list. An unknown field could carry a charge that the hold
//! doesn't cover, so it is refused before any money is held.

use crate::json::{
    absent_or, absent_or_false, absent_or_text, exactly, int, is_empty_list, is_provider_id,
    is_word, only, text,
};
use gw_size::{Extra, token_sizes};
use gw_types::{PyStyle, Value, py_dumps};
use std::collections::{HashMap, HashSet};

/// Models without reasoning. They alone take sampling settings, and their text can be replayed.
pub(crate) const TEXT_MODELS: [&str; 3] = ["gpt-4.1", "gpt-4.1-mini", "gpt-4o-mini"];
/// Input and output together. The provider's usage has to fit.
pub(crate) const MAX_TOTAL_TOKENS: i128 = (1 << 31) - 1;
const MAX_DECLARED: usize = 128;
/// Calls in one reply.
pub(crate) const MAX_CALLS: usize = 1024;

const FIELDS: [&str; 16] = [
    "model",
    "input",
    "instructions",
    "max_output_tokens",
    "stream",
    "store",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "text",
    "temperature",
    "top_p",
    "background",
    "include",
    "service_tier",
    "truncation",
];

/// Hide keys and provider IDs. `tools` also hides the IDs of items and calls.
pub(crate) fn mask(text: &str, secrets: &[&str], tools: bool) -> String {
    const ALL: [&str; 5] = ["resp_", "msg_", "rs_", "fc_", "call_"];
    let prefixes = if tools { &ALL[..] } else { &ALL[..1] };
    let text = gw_types::mask(text, secrets.iter().copied());
    let (mut out, mut rest) = (String::with_capacity(text.len()), &*text);
    while let Some(c) = rest.chars().next() {
        let id = prefixes.iter().find_map(|prefix| {
            let size = rest.strip_prefix(prefix)?.bytes().take_while(|b| is_word(*b)).count();
            (size > 0).then_some(prefix.len() + size)
        });
        if id.is_some() {
            out.push_str("***");
        } else {
            out.push(c);
        }
        rest = &rest[id.unwrap_or(c.len_utf8())..];
    }
    out
}

/// Nothing in the text has to be hidden.
pub(crate) fn is_safe(text: &str, secrets: &[&str]) -> bool {
    mask(text, secrets, true) == text
}

/// 43 characters of base64 and `=`: the form of a ledger key.
pub(crate) fn holds_ledger_key(text: &str) -> bool {
    let mut run = 0usize;
    text.bytes().any(|b| {
        let found = b == b'=' && run >= 43;
        run = if is_word(b) { run + 1 } else { 0 };
        found
    })
}

fn is_name(name: &str) -> bool {
    (1..=64).contains(&name.len()) && name.bytes().all(is_word)
}

/// A schema that the provider takes as it is.
fn plain_schema(schema: &Value) -> bool {
    const COMBINED: [&str; 6] = ["anyOf", "allOf", "oneOf", "not", "enum", "const"];
    if text(schema, "type") != Some("object") || COMBINED.iter().any(|k| schema.get(k).is_some()) {
        return false;
    }
    let mut open = vec![schema];
    while let Some(node) = open.pop() {
        match node {
            Value::Object(members) => {
                if members.iter().any(|(k, _)| k == "pattern" || k == "cache_control") {
                    return false;
                }
                open.extend(members.iter().map(|(_, member)| member));
            }
            Value::Array(items) => open.extend(items),
            _ => {}
        }
    }
    true
}

/// A flat object of scalars, whose arguments can be checked completely.
fn flat_parameters(tool: &Value, secrets: &[&str]) -> bool {
    let Some(schema) = tool.get("parameters") else { return false };
    let Some(strict) = tool.get("strict").and_then(Value::as_bool) else { return false };
    if !only(schema, &["type", "properties", "required", "additionalProperties"])
        || !absent_or_false(schema, "additionalProperties")
    {
        return false;
    }
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return false;
    };
    let Some(required) = required(schema) else { return false };
    // A schema can be as large as the body, so never look for each name in a list.
    let known: HashSet<&str> = properties.iter().map(|(name, _)| &**name).collect();
    let mut seen = HashSet::new();
    let listed = required
        .iter()
        .all(|name| name.as_str().is_some_and(|name| seen.insert(name) && known.contains(name)));
    let closed = schema.get("additionalProperties").is_some() && required.len() == properties.len();
    listed
        && (!strict || closed)
        && properties.iter().all(|(name, property)| {
            is_name(name)
                && is_safe(name, secrets)
                && only(property, &["type", "description"])
                && matches!(
                    text(property, "type"),
                    Some("string" | "integer" | "number" | "boolean")
                )
                && absent_or_text(property, "description")
                && is_safe(text(property, "description").unwrap_or_default(), secrets)
        })
}

fn required(schema: &Value) -> Option<&[Value]> {
    schema.get("required").map_or(Some(&[]), Value::as_array)
}

/// Local functions only, all of them safe to show and to check.
pub(crate) fn tools_supported(body: &Value, secrets: &[&str]) -> bool {
    let Some(tools) = body.get("tools").map_or(Some(&[][..]), Value::as_array) else {
        return false;
    };
    if body.get("parallel_tool_calls").is_some_and(|flag| flag.as_bool().is_none()) {
        return false;
    }
    let choice = body.get("tool_choice");
    let word = choice.map_or(Some("auto"), Value::as_str);
    if tools.is_empty() {
        return matches!(word, Some("auto" | "none"));
    }
    let mut names = HashSet::new();
    let declared = tools.len() <= MAX_DECLARED
        && tools.iter().all(|tool| {
            only(tool, &["type", "name", "description", "parameters", "strict"])
                && text(tool, "type") == Some("function")
                && text(tool, "name").is_some_and(|name| {
                    is_name(name)
                        && names.insert(name)
                        && !name.starts_with("mcp_")
                        && is_safe(name, secrets)
                })
                && absent_or_text(tool, "description")
                && is_safe(text(tool, "description").unwrap_or_default(), secrets)
                && tool.get("parameters").is_some_and(plain_schema)
                && flat_parameters(tool, secrets)
        });
    declared
        && (matches!(word, Some("auto" | "none" | "required"))
            || choice.is_some_and(|choice| {
                exactly(choice, &["type", "name"])
                    && text(choice, "type") == Some("function")
                    && text(choice, "name").is_some_and(|name| names.contains(name))
            }))
}

/// The settings a reply must repeat exactly.
pub(crate) fn controls(body: &Value) -> [(String, Value); 3] {
    let or =
        |name: &str, default: Value| (name.to_owned(), body.get(name).cloned().unwrap_or(default));
    [
        or("tools", Value::Array(Vec::new())),
        or("tool_choice", "auto".into()),
        or("parallel_tool_calls", true.into()),
    ]
}

/// One function call of a reply as inert data, or `None` for the rejected reply of which only
/// the usage counts. A call that isn't exactly what was declared is an error, never repaired.
pub(crate) struct Calls<'a> {
    pub tools: &'a [Value],
    pub choice: &'a Value,
    pub parallel: bool,
    pub secrets: &'a [&'a str],
    seen: HashSet<String>,
}

impl<'a> Calls<'a> {
    pub fn new(controls: &'a [(String, Value); 3], secrets: &'a [&'a str]) -> Self {
        let [(_, tools), (_, choice), (_, parallel)] = controls;
        Self {
            tools: tools.as_array().unwrap_or_default(),
            choice,
            parallel: parallel.as_bool() == Some(true),
            secrets,
            seen: HashSet::new(),
        }
    }

    pub fn any(&self) -> bool {
        !self.seen.is_empty()
    }

    /// The provider's identity of a call is replaced by its place in the reply.
    pub fn take(&mut self, item: &Value, partial: bool, index: usize) -> Option<Option<Value>> {
        let raw = text(item, "arguments")?;
        let name = text(item, "name")?;
        let id = text(item, "call_id")?;
        let tool = self.tools.iter().find(|tool| text(tool, "name") == Some(name))?;
        let chosen = match self.choice {
            Value::String(word) => word != "none",
            choice => text(choice, "name") == Some(name),
        };
        if !only(item, &["type", "id", "name", "call_id", "arguments", "status"])
            || self.seen.len() >= MAX_CALLS
            || !is_provider_id(id, "call_")
            || !chosen
            || (self.any() && !self.parallel)
            || !self.seen.insert(id.to_owned())
        {
            return None;
        }
        if partial {
            return Some(None);
        }
        if text(item, "status") != Some("completed") || !is_safe(raw, self.secrets) {
            return None;
        }
        self.arguments(raw, tool.get("parameters")?)?;
        let index = index.to_string();
        Some(Some(Value::Object(vec![
            ("type".into(), "function_call".into()),
            ("status".into(), "completed".into()),
            ("name".into(), name.into()),
            ("arguments".into(), raw.into()),
            ("id".into(), format!("fc_fb_{index}").into()),
            ("call_id".into(), format!("call_fb_{index}").into()),
        ])))
    }

    fn arguments(&self, raw: &str, schema: &Value) -> Option<()> {
        let given = strict_object(raw.as_bytes())?;
        let given = given.as_object()?;
        let properties: HashMap<&str, &Value> =
            schema.get("properties")?.as_object()?.iter().map(|(k, v)| (&**k, v)).collect();
        let names: HashSet<&str> = given.iter().map(|(name, _)| &**name).collect();
        let typed = given.iter().all(|(name, value)| {
            let wanted = properties.get(&**name).and_then(|property| text(property, "type"));
            match (wanted, value) {
                (Some("string"), Value::String(value)) => is_safe(value, self.secrets),
                (Some("integer"), Value::Number(value)) => value.is_int(),
                (Some("number"), Value::Number(_)) | (Some("boolean"), Value::Bool(_)) => true,
                _ => false,
            }
        });
        let complete = required(schema)?
            .iter()
            .all(|name| name.as_str().is_some_and(|name| names.contains(name)));
        (typed && complete).then_some(())
    }
}

/// The client's bytes as one JSON object without repeated names, or `None` for a 400.
pub fn strict_object(raw: &[u8]) -> Option<Value> {
    let parsed = gw_types::JsonText::client(bytes::Bytes::copy_from_slice(raw)).ok()?;
    Some(parsed.value()).filter(|value| value.as_object().is_some())
}

/// Plain text output, and how much of it on models that reason.
pub(crate) fn plain_text(value: &Value, model: &str) -> bool {
    only(value, &["format", "verbosity"])
        && value.as_object().is_some_and(|members| !members.is_empty())
        && value.get("verbosity").is_none_or(|word| {
            !TEXT_MODELS.contains(&model)
                && matches!(word.as_str(), Some("low" | "medium" | "high"))
        })
        && value
            .get("format")
            .is_none_or(|format| exactly(format, &["type"]) && text(format, "type") == Some("text"))
}

/// Messages of plain text.
fn text_input(input: Option<&Value>) -> bool {
    let items = match input {
        Some(Value::String(_)) => return true,
        Some(Value::Array(items)) if !items.is_empty() => items,
        _ => return false,
    };
    items.iter().all(|item| {
        let role = text(item, "role");
        only(item, &["type", "role", "content"])
            && absent_or(item, "type", "message")
            && matches!(role, Some("system" | "developer" | "user" | "assistant"))
            && match item.get("content") {
                Some(Value::String(_)) => true,
                Some(Value::Array(parts)) => {
                    !parts.is_empty()
                        && parts.iter().all(|part| {
                            exactly(part, &["type", "text"])
                                && text(part, "text").is_some()
                                && match text(part, "type") {
                                    Some("input_text") => true,
                                    Some("output_text") => role == Some("assistant"),
                                    _ => false,
                                }
                        })
                }
                _ => false,
            }
    })
}

/// A buffered, stored text request with local functions. Sampling is for models that don't
/// reason, and an explicit effort is refused, because Python knows no price for it.
fn supported(body: &Value, model: &str, secrets: &[&str]) -> bool {
    let sampling = |name: &str, most: f64| {
        body.get(name).is_none_or(|value| {
            TEXT_MODELS.contains(&model)
                && value.as_number().is_some_and(|n| (0.0..=most).contains(&n.as_f64()))
        })
    };
    only(body, &FIELDS)
        && body.get("store").and_then(Value::as_bool) == Some(true)
        && sampling("temperature", 2.0)
        && sampling("top_p", 1.0)
        && body.get("text").is_none_or(|value| plain_text(value, model))
        && absent_or_false(body, "background")
        && absent_or_false(body, "stream")
        && body.get("include").is_none_or(is_empty_list)
        && absent_or(body, "service_tier", "default")
        && absent_or(body, "truncation", "disabled")
        && absent_or_text(body, "instructions")
        && int(body.get("max_output_tokens")).is_none_or(|limit| limit >= 16)
        && text_input(body.get("input"))
        && tools_supported(body, secrets)
}

/// Every text that is sent, as Chat messages.
pub(crate) fn messages(body: &Value) -> Vec<Value> {
    let message = |role: &str, content: Value| {
        Value::Object(vec![("role".into(), role.into()), ("content".into(), content)])
    };
    let mut all = Vec::new();
    if let Some(instructions) = body.get("instructions") {
        all.push(message("system", instructions.clone()));
    }
    match body.get("input") {
        Some(Value::Array(items)) => {
            for item in items {
                let content = match item.get("content") {
                    Some(Value::Array(parts)) => {
                        let part = |part: &Value| {
                            let words = text(part, "text").unwrap_or_default();
                            Value::Object(vec![
                                ("type".into(), "text".into()),
                                ("text".into(), words.into()),
                            ])
                        };
                        Value::Array(parts.iter().map(part).collect())
                    }
                    content => content.cloned().unwrap_or(Value::Null),
                };
                all.push(message(text(item, "role").unwrap_or_default(), content));
            }
        }
        input => all.push(message("user", input.cloned().unwrap_or(Value::Null))),
    }
    all
}

/// The text of one message.
pub(crate) fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(words)) => words.clone(),
        Some(Value::Array(parts)) => parts.iter().filter_map(|part| text(part, "text")).collect(),
        _ => String::new(),
    }
}

/// The most input tokens these messages can cost.
pub(crate) fn prompt_ceiling(messages: &[Value], body: &Value) -> Option<u64> {
    let model = text(body, "model")?;
    let sizes = token_sizes(messages, &Extra::from_body(body), &[], false).ok()?;
    u64::try_from(sizes.bound.for_model(Some(model), None).ceil()?).ok()
}

/// A request that may be sent, and what it can cost.
#[derive(Clone, Debug)]
pub(crate) struct Wire {
    /// As the provider gets it.
    pub body: Value,
    pub prompt: u64,
    pub output: u64,
}

/// Validate a client's body for `model` and bound its input.
pub(crate) fn prepare(body: &Value, model: &str, key: &str) -> Option<Wire> {
    let output = int(body.get("max_output_tokens"))
        .filter(|limit| (1..=MAX_TOTAL_TOKENS).contains(limit))?;
    let mut request = body.clone();
    if !request.set("model", format!("openai-{model}").into()) {
        return None;
    }
    if !supported(&request, model, &[key]) {
        return None;
    }
    // The body holds only text. Its length covers fields that the ceiling of the messages leaves out.
    let length = py_dumps(&request, PyStyle::CompactUnicode).ok()?.len() as u64;
    let prompt = prompt_ceiling(&messages(&request), &request)?.max(gw_size::text_ceiling(length));
    if prompt == 0 || i128::from(prompt) > MAX_TOTAL_TOKENS - output {
        return None;
    }
    request.set("model", model.into());
    if !request.set("service_tier", "default".into())
        && let Value::Object(members) = &mut request
    {
        members.push(("service_tier".into(), "default".into()));
    }
    Some(Wire { body: request, prompt, output: u64::try_from(output).ok()? })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn hides_provider_ids_like_python() {
        for (text, tools, wanted) in [
            ("see resp_abc-1, msg_2!", true, "see ***, ***!"),
            ("see resp_abc-1, msg_2!", false, "see ***, msg_2!"),
            ("hours_left call_ rs_é", true, "hou*** call_ rs_é"),
            ("resp_fb_00", true, "***"),
            ("key-1234567 x", true, "*** x"),
        ] {
            assert_eq!(mask(text, &["key-1234567"], tools), wanted);
        }
    }

    #[test]
    fn finds_ledger_keys() {
        let key = format!("{}=", "a".repeat(43));
        assert!(holds_ledger_key(&format!("x {key}")) && holds_ledger_key(&format!("aa{key}")));
        assert!(!holds_ledger_key(&key[1..]) && !holds_ledger_key(&"a".repeat(80)));
    }

    #[test]
    fn unknown_fields_are_refused() {
        let body = |extra: &str| {
            let text = format!(
                r#"{{"model":"a","input":"hi","store":true,"max_output_tokens":16{extra}}}"#
            );
            strict_object(text.as_bytes()).unwrap()
        };
        assert!(prepare(&body(""), "gpt-4.1", "k").is_some());
        for extra in [
            r#","reasoning":{"effort":"none"}"#,
            r#","previous_response_id":"resp_1""#,
            r#","conversation":null"#,
            r#","background":true"#,
            r#","temperature":2.1"#,
            r#","text":{"format":{"type":"json_object"}}"#,
            r#","tools":[{"type":"web_search"}]"#,
        ] {
            assert!(prepare(&body(extra), "gpt-4.1", "k").is_none(), "{extra}");
        }
        assert!(prepare(&body(r#","temperature":1"#), "gpt-5", "k").is_none());
    }
}
