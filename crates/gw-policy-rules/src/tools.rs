//! Exact function-name permissions for Chat requests and replies.

use gw_types::text::is_blank;
use std::collections::{BTreeMap, BTreeSet};

use crate::{
    json::{array, get, object, present, string},
    types::{ConfigError, Value},
};

type Members = [(String, Value)];

/// The request or reply failed a tool permission check. It never says which
/// name, because a reply's text is untrusted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ToolPermissionError {
    Request,
    Response,
}
impl ToolPermissionError {
    pub fn message(self) -> &'static str {
        match self {
            Self::Request => "Chat request violates tool permissions",
            Self::Response => "Chat response violates tool permissions",
        }
    }
}
impl std::fmt::Display for ToolPermissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}
impl std::error::Error for ToolPermissionError {}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Compile alias-to-list configuration. An explicit empty list denies all tools.
/// An alias without an entry has no rule.
pub fn compile_tool_allowlists<'a>(
    raw: Option<&Value>,
    aliases: impl IntoIterator<Item = &'a str>,
) -> Result<BTreeMap<String, BTreeSet<String>>, ConfigError> {
    let refuse = |message: &str| Err(ConfigError(message.into()));
    let mut compiled = BTreeMap::new();
    let members = match raw {
        None | Some(Value::Null) => return Ok(compiled),
        Some(Value::Object(members)) => members,
        Some(_) => return refuse("Tool allowlists must be an object"),
    };
    let known: BTreeSet<&str> = aliases.into_iter().collect();
    for (alias, names) in members {
        if !known.contains(alias.as_str()) || compiled.contains_key(alias) {
            return refuse("Tool allowlists must use known model aliases");
        }
        let Value::Array(names) = names else {
            return refuse("A tool allowlist must be a list of names");
        };
        let mut allowed = BTreeSet::new();
        let mut duplicate = false;
        for name in names {
            match name {
                Value::String(name) if valid_name(name) => {
                    duplicate |= !allowed.insert(name.clone());
                }
                _ => return refuse("Invalid function name in tool allowlist"),
            }
        }
        if duplicate {
            return refuse("Duplicate function name in tool allowlist");
        }
        compiled.insert(alias.clone(), allowed);
    }
    Ok(compiled)
}

/// The `function` object and its name, for a declaration, a call or a choice.
fn function(entry: Option<&Value>) -> Option<(&Members, &str)> {
    let entry = object(entry)?;
    if string(get(entry, "type")) != Some("function") {
        return None;
    }
    let function = object(get(entry, "function"))?;
    let name = string(get(function, "name"))?;
    valid_name(name).then_some((function, name))
}

/// Call IDs and names in order. IDs are unique.
fn checked_calls<'a>(
    calls: &'a Value,
    allowed: &BTreeSet<String>,
) -> Option<BTreeMap<&'a str, &'a str>> {
    let mut names = BTreeMap::new();
    for call in array(Some(calls))? {
        let (function, name) = function(Some(call))?;
        let id = string(get(object(Some(call))?, "id"))?;
        string(get(function, "arguments"))?;
        if is_blank(id) || !allowed.contains(name) || names.insert(id, name).is_some() {
            return None;
        }
    }
    Some(names)
}

/// Check current declarations and conversation history, then return callable names.
pub fn request_tools(
    payload: &Value,
    allowed: &BTreeSet<String>,
) -> Result<BTreeSet<String>, ToolPermissionError> {
    request(payload, allowed).ok_or(ToolPermissionError::Request)
}

fn request(payload: &Value, allowed: &BTreeSet<String>) -> Option<BTreeSet<String>> {
    let body = object(Some(payload))?;
    if get(body, "functions").is_some() || get(body, "function_call").is_some() {
        return None;
    }
    // An absent list is empty. Anything else that is not a list is refused.
    let list = |name| match get(body, name) {
        None => Some(&[][..]),
        value => array(value),
    };
    let (tools, messages) = (list("tools")?, list("messages")?);

    let mut offered = BTreeSet::new();
    for tool in tools {
        let (_, name) = function(Some(tool))?;
        if !allowed.contains(name) || !offered.insert(name.to_owned()) {
            return None;
        }
    }

    let mut pending: BTreeMap<&str, &str> = BTreeMap::new();
    for message in messages {
        let message = object(Some(message))?;
        let role = string(get(message, "role"))?;
        if !matches!(role, "assistant" | "developer" | "system" | "tool" | "user")
            || present(get(message, "function_call"))
        {
            return None;
        }
        if let Some(calls) = get(message, "tool_calls").filter(|value| present(Some(value))) {
            if role != "assistant" {
                return None;
            }
            for (id, name) in checked_calls(calls, allowed)? {
                if pending.insert(id, name).is_some() {
                    return None;
                }
            }
        }
        if role == "tool" {
            let name = pending.remove(string(get(message, "tool_call_id"))?)?;
            let repeated = get(message, "name");
            if repeated.is_some() && string(repeated) != Some(name) {
                return None;
            }
        }
    }

    let choice = get(body, "tool_choice");
    match choice {
        None => return Some(offered),
        Some(Value::String(mode)) => {
            return match mode.as_str() {
                "none" => Some(BTreeSet::new()),
                "auto" => Some(offered),
                "required" if !offered.is_empty() => Some(offered),
                _ => None,
            };
        }
        _ => {}
    }
    let members = object(choice)?;
    if !offered.is_empty()
        && only(members, &["type"])
        && matches!(string(get(members, "type")), Some("required" | "any"))
    {
        return Some(offered);
    }
    let (function, name) = function(choice)?;
    // Extra members could change what the provider may call.
    if !offered.contains(name)
        || !only(members, &["type", "function"])
        || !only(function, &["name"])
    {
        return None;
    }
    Some(BTreeSet::from([name.to_owned()]))
}

fn only(members: &Members, names: &[&str]) -> bool {
    members.iter().all(|(key, _)| names.contains(&key.as_str()))
}

/// Reject malformed tool results and calls outside the request's callable names.
pub fn check_response_tools(
    payload: &Value,
    offered: &BTreeSet<String>,
) -> Result<(), ToolPermissionError> {
    response(payload, offered).ok_or(ToolPermissionError::Response)
}

fn response(payload: &Value, offered: &BTreeSet<String>) -> Option<()> {
    let body = object(Some(payload))?;
    let choices = array(get(body, "choices"))?;
    if get(body, "error").is_some() || choices.is_empty() {
        return None;
    }
    for choice in choices {
        let choice = object(Some(choice))?;
        let message = object(get(choice, "message"))?;
        let reason = string(get(choice, "finish_reason"));
        if get(choice, "delta").is_some()
            || string(get(message, "role")) != Some("assistant")
            || reason == Some("function_call")
            || present(get(message, "function_call"))
        {
            return None;
        }
        let calls = match get(message, "tool_calls") {
            None | Some(Value::Null) => 0,
            Some(calls) => checked_calls(calls, offered)?.len(),
        };
        if reason == Some("tool_calls") && calls == 0 {
            return None;
        }
    }
    Some(())
}
