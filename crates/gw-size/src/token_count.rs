//! Local token accounting for Chat requests (`gateway_core/token_count.py`).

use gw_types::Value;
use std::fmt;

/// The local counter can't count this request. The text is safe to show.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct InvalidTokenInput(pub &'static str);

impl fmt::Display for InvalidTokenInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for InvalidTokenInput {}

type Checked<T> = Result<T, InvalidTokenInput>;
type Members = [(String, Value)];

const REQUEST_FIELDS: [&str; 7] =
    ["model", "prompt", "messages", "system", "tools", "tool_choice", "contents"];
const MEDIA_FIELDS: [&str; 7] =
    ["audio", "input_audio", "image", "image_url", "video", "video_url", "file"];
const OBJECT_FIELDS: [&str; 5] =
    ["properties", "required", "additionalProperties", "type", "description"];
const MAX_SCHEMA_DEPTH: usize = 32;

fn fail<T>(what: &'static str) -> Checked<T> {
    Err(InvalidTokenInput(what))
}
fn require(ok: bool, what: &'static str) -> Checked<()> {
    if ok { Ok(()) } else { fail(what) }
}
fn only(members: &Members, names: &[&str]) -> bool {
    members.iter().all(|(key, _)| names.contains(&key.as_str()))
}
/// `value.get(name)` where null counts as missing.
fn present<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.get(name).filter(|v| !v.is_null())
}

/// Count a prompt or Chat messages with a tokenizer.
///
/// With a prompt, the system text and tools are checked but add nothing.
///
/// # Errors
/// For media, unknown fields and tool schemas the pinned estimate doesn't know.
pub fn count_tokens(body: &Value, encode: &dyn Fn(&str) -> u64) -> Checked<u64> {
    let unsupported = "Unsupported token count request";
    let members = body.as_object().ok_or(InvalidTokenInput(unsupported))?;
    let known =
        |(key, value): &(String, Value)| value.is_null() || REQUEST_FIELDS.contains(&key.as_str());
    require(members.iter().all(known), unsupported)?;

    let (prompt, messages) = (present(body, "prompt"), present(body, "messages"));
    require(prompt.is_none() != messages.is_none(), "Provide exactly one of prompt or messages")?;
    require(prompt.is_none_or(|p| p.as_str().is_some()), "Prompt must be a string")?;
    require(messages.is_none_or(|m| m.as_array().is_some()), "Messages must be an array")?;
    if let Some(contents) = present(body, "contents") {
        let objects =
            contents.as_array().is_some_and(|c| c.iter().all(|item| item.as_object().is_some()));
        require(objects, "Contents must be an array of objects")?;
    }
    let system = text_parts(body.get("system"))?;
    let definitions = tool_definitions(body.get("tools"))?;
    if let Some(prompt) = prompt.and_then(Value::as_str) {
        return Ok(encode(prompt));
    }

    let mut total = 3; // the start of the reply
    let mut has_system = match body.get("system") {
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(parts)) => !parts.is_empty(),
        _ => false,
    };
    if has_system {
        total += 3 + encode("system") + system.iter().map(|text| encode(text)).sum::<u64>();
    }
    for message in messages.and_then(Value::as_array).unwrap_or_default() {
        total += message_tokens(message, encode)?;
        has_system |= message.get("role").and_then(Value::as_str) == Some("system");
    }
    if !definitions.is_empty() {
        total += encode(&definitions) + if has_system { 5 } else { 9 };
    }
    Ok(total)
}

fn text_parts(content: Option<&Value>) -> Checked<Vec<&str>> {
    let blocks = match content {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::String(text)) => return Ok(vec![text]),
        Some(Value::Array(blocks)) => blocks,
        Some(_) => return fail("Content must be a string or an array of text blocks"),
    };
    blocks
        .iter()
        .map(|block| match block {
            Value::String(text) => Ok(&**text),
            Value::Object(members)
                if members.len() == 2
                    && block.get("type").and_then(Value::as_str) == Some("text") =>
            {
                let text = block.get("text").and_then(Value::as_str);
                text.ok_or(InvalidTokenInput("Only text content blocks are supported"))
            }
            _ => fail("Only text content blocks are supported"),
        })
        .collect()
}

fn message_tokens(message: &Value, encode: &dyn Fn(&str) -> u64) -> Checked<u64> {
    let role = message.get("role").and_then(Value::as_str).filter(|role| !role.is_empty());
    let (Some(members), Some(_)) = (message.as_object(), role) else {
        return fail("Message must be an object with a role");
    };
    let mut total = 3;
    for (key, value) in members {
        if value.is_null() {
            continue;
        }
        require(!MEDIA_FIELDS.contains(&key.as_str()), "Media is unsupported")?;
        match (key.as_str(), value) {
            ("content", _) => {
                total += text_parts(Some(value))?.iter().map(|text| encode(text)).sum::<u64>();
            }
            ("tool_calls", Value::Array(calls)) => {
                for call in calls {
                    let known = call.as_object().is_some_and(|members| {
                        only(members, &["id", "type", "function"])
                            && call.get("type").is_none_or(|t| t.as_str() == Some("function"))
                            && call.get("id").is_none_or(|id| id.as_str().is_some())
                    });
                    require(known, "Only function tool calls are supported")?;
                    total += encode(arguments(call.get("function"))?);
                }
            }
            ("tool_calls", _) => return fail("Tool calls must be an array"),
            ("function_call", _) => total += encode(arguments(Some(value))?),
            (_, Value::String(text)) => total += encode(text) + u64::from(key == "name"),
            // Python counts a number or a boolean in an unknown field as nothing.
            ("role" | "name" | "tool_call_id", _) | (_, Value::Array(_) | Value::Object(_)) => {
                return fail("Unsupported message field");
            }
            _ => {}
        }
    }
    Ok(total)
}

/// The argument text as supplied, even if it is incomplete JSON.
fn arguments(function: Option<&Value>) -> Checked<&str> {
    let text = |name| function.and_then(|f| f.get(name)).and_then(Value::as_str);
    match (function.and_then(Value::as_object), text("name"), text("arguments")) {
        (Some(members), Some(name), Some(arguments)) if members.len() == 2 && !name.is_empty() => {
            Ok(arguments)
        }
        _ => fail("Function call requires a name and an argument string"),
    }
}

fn tool_definitions(tools: Option<&Value>) -> Checked<String> {
    let tools = match tools {
        None | Some(Value::Null) => return Ok(String::new()),
        Some(Value::Array(tools)) if tools.is_empty() => return Ok(String::new()),
        Some(Value::Array(tools)) => tools,
        Some(_) => return fail("Tools must be an array"),
    };
    let mut out = String::from("namespace functions {\n\n");
    for tool in tools {
        let function = tool.get("function");
        let (Some(2), Some(function), Some(members), Some("function")) = (
            tool.as_object().map(<[_]>::len),
            function,
            function.and_then(Value::as_object),
            tool.get("type").and_then(Value::as_str),
        ) else {
            return fail("Only function tool definitions are supported");
        };
        let name = function.get("name").and_then(Value::as_str).filter(|name| !name.is_empty());
        let strict = present(function, "strict").is_none_or(|s| s.as_bool().is_some());
        let known = only(members, &["name", "description", "parameters", "strict"]);
        let Some(name) = name.filter(|_| strict && known) else {
            return fail("Invalid function tool definition");
        };
        let mut lines = Vec::new();
        if let Some(parameters) = present(function, "parameters") {
            let object =
                parameters.as_object().is_some_and(|members| only(members, &OBJECT_FIELDS))
                    && parameters.get("type").is_none_or(|t| t.as_str() == Some("object"));
            require(object, "Function parameters must be an object schema")?;
            description(parameters)?;
            lines = object_members(parameters, 0, 0)?;
        }
        let comment = description(function)?;
        if !comment.is_empty() {
            out.extend(["// ", comment, "\n"]);
        }
        out.extend(["type ", name, " = ("]);
        if !lines.is_empty() {
            out.extend(["_: {\n", &lines.join("\n"), "\n}"]);
        }
        out.push_str(") => any;\n\n");
    }
    out.push_str("} // namespace functions");
    Ok(out)
}

fn description(schema: &Value) -> Checked<&str> {
    match present(schema, "description") {
        None => Ok(""),
        Some(text) => text.as_str().ok_or(InvalidTokenInput("Description must be a string")),
    }
}

fn object_members(schema: &Value, indent: usize, depth: usize) -> Checked<Vec<String>> {
    let empty = Vec::new();
    let properties = match schema.get("properties") {
        None => Some(empty.as_slice()),
        Some(value) => value.as_object(),
    };
    let required = match schema.get("required") {
        None => Some(Vec::new()),
        Some(value) => value.as_array().and_then(|names| names.iter().map(Value::as_str).collect()),
    };
    let closed = schema.get("additionalProperties").is_none_or(|v| v.as_bool().is_some());
    let (Some(properties), Some(required), true) = (properties, required, closed) else {
        return fail("Invalid object schema");
    };
    // Sets, because both lists are the client's and can be long.
    let names: std::collections::HashSet<&str> = properties.iter().map(|(k, _)| &**k).collect();
    require(required.iter().all(|name| names.contains(name)), "Invalid object schema")?;
    let required: std::collections::HashSet<&str> = required.into_iter().collect();

    let prefix = " ".repeat(indent);
    let mut lines = Vec::new();
    for (name, field) in properties {
        require(field.as_object().is_some(), "Invalid tool property")?;
        let comment = description(field)?;
        if !comment.is_empty() {
            lines.push(format!("{prefix}// {comment}"));
        }
        let marker = if required.contains(name.as_str()) { "" } else { "?" };
        let kind = field_type(field, indent, depth + 1)?;
        lines.push(format!("{prefix}{name}{marker}: {kind},"));
    }
    Ok(lines)
}

fn field_type(schema: &Value, indent: usize, depth: usize) -> Checked<String> {
    require(depth <= MAX_SCHEMA_DEPTH, "Tool schema is too deeply nested")?;
    let members = schema.as_object().unwrap_or_default();
    let kind = schema.get("type").and_then(Value::as_str);
    match kind {
        Some("object") if only(members, &OBJECT_FIELDS) => {
            // The closing brace starts at column zero in the pinned estimate.
            return Ok(format!(
                "{{\n{}\n}}",
                object_members(schema, indent + 2, depth)?.join("\n")
            ));
        }
        Some("array") if only(members, &["type", "description", "items"]) => {
            if let Some(item) = schema.get("items").filter(|item| item.as_object().is_some()) {
                description(item)?;
                return Ok(field_type(item, indent, depth + 1)? + "[]");
            }
        }
        Some(kind @ ("string" | "integer" | "number"))
            if only(members, &["type", "description", "enum"]) =>
        {
            return match schema.get("enum") {
                Some(values) => enum_type(values, kind),
                None => Ok(if kind == "string" { "string" } else { "number" }.to_owned()),
            };
        }
        Some(kind @ ("boolean" | "null")) if only(members, &["type", "description"]) => {
            return Ok(kind.to_owned());
        }
        _ => {}
    }
    fail("Unsupported tool parameter schema")
}

fn enum_type(values: &Value, kind: &str) -> Checked<String> {
    let Some(values) = values.as_array().filter(|values| !values.is_empty()) else {
        return fail("Tool parameter enum must be a nonempty array");
    };
    let mut out = String::new();
    for value in values {
        if !out.is_empty() {
            out.push_str(" | ");
        }
        out.push('"');
        match value {
            Value::String(text) if kind == "string" => out.push_str(text),
            Value::Number(n) if kind != "string" && n.is_int() => {
                // Python doesn't print longer ones.
                require(n.as_str().trim_start_matches('-').len() <= 4300, INVALID_ENUM)?;
                out.push_str(if n.as_str() == "-0" { "0" } else { n.as_str() });
            }
            Value::Number(n) if kind == "number" => match gw_types::Number::from_f64(n.as_f64()) {
                Some(text) => out.push_str(text.as_str()),
                None => return fail(INVALID_ENUM),
            },
            _ => return fail(INVALID_ENUM),
        }
        out.push('"');
    }
    Ok(out)
}
const INVALID_ENUM: &str = "Invalid tool parameter enum value";
