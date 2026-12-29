//! Cleaning of OpenAI function tools, after LiteLLM 1.105.1.

use crate::node::{Node, Text};
use crate::request::ok;
use gw_wire::regex::{self, Bad};

const COMBINATORS: [&str; 6] = ["oneOf", "anyOf", "allOf", "enum", "const", "not"];
// JSON Schema keywords that hold schemas. "pattern" inside a default or an example is data.
const MAPS: [&str; 5] =
    ["properties", "patternProperties", "dependentSchemas", "definitions", "$defs"];
const LISTS: [&str; 5] = ["items", "prefixItems", "allOf", "anyOf", "oneOf"];
const SINGLE: [&str; 11] = [
    "items",
    "additionalItems",
    "additionalProperties",
    "contains",
    "if",
    "then",
    "else",
    "not",
    "propertyNames",
    "unevaluatedItems",
    "unevaluatedProperties",
];
const DEEPEST: usize = 128;

/// `None`: the tools can't be sent. `Some(None)`: nothing to change.
type Cleaned<'a> = Option<Option<Node<'a>>>;

fn among(key: Text<'_>, names: &[&str]) -> bool {
    names.iter().any(|name| key.is(name))
}

/// Remove patterns that Python can't compile from the schemas of all functions.
pub(crate) fn clean<'a>(tools: &Node<'a>) -> Cleaned<'a> {
    each_item(tools.items()?, |tool| {
        let function = tool.get("function")?;
        let Some(parameters) = function.get("parameters").filter(|p| p.members().is_some()) else {
            return Some(None);
        };
        // The provider would refuse them, and LiteLLM flattens them.
        ok(!parameters.members()?.iter().any(|(key, _)| among(*key, &COMBINATORS)))?;
        let Some(parameters) = clean_schema(parameters, 0)? else { return Some(None) };
        let function = crate::request::with(function, "parameters", parameters);
        Some(Some(crate::request::with(tool, "function", function)))
    })
}

fn each_item<'a>(items: &[Node<'a>], clean: impl Fn(&Node<'a>) -> Cleaned<'a>) -> Cleaned<'a> {
    let cleaned: Vec<_> = items.iter().map(clean).collect::<Option<_>>()?;
    if cleaned.iter().all(Option::is_none) {
        return Some(None);
    }
    let list = items.iter().zip(cleaned).map(|(old, new)| new.unwrap_or_else(|| old.clone()));
    Some(Some(Node::array(list.collect())))
}

/// `None` for a repeat count that Python can't represent.
fn compiles(pattern: Text<'_>) -> Option<bool> {
    match regex::check(&pattern.decode()).result {
        Ok(()) => Some(true),
        Err(Bad::Pattern) => Some(false),
        Err(Bad::Other) => None,
    }
}

fn clean_schema<'a>(schema: &Node<'a>, depth: usize) -> Cleaned<'a> {
    let Some(members) = schema.members() else { return Some(None) };
    ok(depth <= DEEPEST)?;
    let mut changed = false;
    let mut kept = Vec::with_capacity(members.len());
    for (key, value) in members {
        if key.is("pattern")
            && let Some(pattern) = value.text()
            && !compiles(pattern)?
        {
            changed = true;
            continue;
        }
        let new = match (value.members(), value.items()) {
            (Some(map), _) if among(*key, &MAPS) => {
                clean_map(map, key.is("patternProperties"), depth)?
            }
            (_, Some(list)) if among(*key, &LISTS) => {
                each_item(list, |item| clean_schema(item, depth + 1))?
            }
            _ if among(*key, &SINGLE) => clean_schema(value, depth + 1)?,
            _ => None,
        };
        changed |= new.is_some();
        kept.push((*key, new.unwrap_or_else(|| value.clone())));
    }
    Some(changed.then(|| Node::object(kept)))
}

fn clean_map<'a>(map: &[(Text<'a>, Node<'a>)], patterns: bool, depth: usize) -> Cleaned<'a> {
    let mut changed = false;
    let mut kept = Vec::with_capacity(map.len());
    for (name, schema) in map {
        if patterns && !compiles(*name)? {
            changed = true;
            continue;
        }
        let new = clean_schema(schema, depth + 1)?;
        changed |= new.is_some();
        kept.push((*name, new.unwrap_or_else(|| schema.clone())));
    }
    Some(changed.then(|| Node::object(kept)))
}

/// Remove a member at any depth. `None` if it isn't there.
pub(crate) fn strip<'a>(node: &Node<'a>, name: &str) -> Option<Node<'a>> {
    if let Some(items) = node.items() {
        return each_item(items, |item| Some(strip(item, name))).flatten();
    }
    let mut changed = false;
    let mut kept = Vec::new();
    for (key, value) in node.members()? {
        if key.is(name) {
            changed = true;
            continue;
        }
        let new = strip(value, name);
        changed |= new.is_some();
        kept.push((*key, new.unwrap_or_else(|| value.clone())));
    }
    changed.then(|| Node::object(kept))
}
