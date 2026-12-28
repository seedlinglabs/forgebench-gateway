//! Web searches that the provider runs and charges for: who may use them and how many may run
//! (Python: `providers/web_search.py`).

use crate::checks::rebuilt;
use gw_types::{Family, GatewayError, JsonText, Operation, PyStyle, Searches, Value, py_dumps};
use memchr::memmem;

/// The response header that says what was taken out of a request.
pub(crate) const REMOVED: (&str, &str) = ("x-removed-tools", "web_search");

const NOT_WITHOUT: &str = "Web search is turned off for you by the gateway's operator, and this \
     request does nothing without it. Remove the search tool or choose another model. \
     In Codex set web_search = \"disabled\"";

const SEARCH_TYPES: [&str; 6] =
    ["web_search", "websearch", "google_search", "x_search", "live_search", "browser_search"];
const SEARCH_MEMBERS: [&str; 6] = [
    "googleSearch",
    "google_search",
    "googleSearchRetrieval",
    "google_search_retrieval",
    "enterpriseWebSearch",
    "enterprise_web_search",
];

fn kind(value: &Value) -> &str {
    value.get("type").and_then(Value::as_str).unwrap_or_default()
}

fn list<'a>(value: &'a Value, name: &str) -> &'a [Value] {
    value.get(name).and_then(Value::as_array).unwrap_or_default()
}

/// A search that some provider runs. A function that is called `web_search` runs at the client.
fn is_search(tool: &Value) -> bool {
    let kind = kind(tool).to_ascii_lowercase();
    if matches!(&*kind, "function" | "custom" | "namespace") {
        return false;
    }
    SEARCH_TYPES.iter().any(|name| kind.contains(name))
        || SEARCH_MEMBERS.iter().any(|name| tool.get(name).is_some())
}

/// Most requests can't have anything to do with a search. An escaped letter can hide the word.
fn may_search(text: &JsonText) -> bool {
    let has = |word: &[u8]| memmem::find(text.bytes(), word).is_some();
    has(b"earch") || has(b"\\u00") || has(b"plugins")
}

/// What a filter did to a list of tools.
#[derive(Default)]
struct Taken {
    /// The names of what was taken out.
    names: Vec<String>,
    count: usize,
    /// Tools that stay, wherever they are.
    left: usize,
}

impl Taken {
    fn filter(&mut self, tools: &mut Vec<Value>) {
        tools.retain_mut(|tool| {
            if is_search(tool) {
                self.count += 1;
                self.names.extend(tool.get("name").and_then(Value::as_str).map(str::to_owned));
                return false;
            }
            let Some(Value::Array(inner)) = tool.get("tools").cloned() else {
                self.left += 1;
                return true;
            };
            let mut inner = inner;
            let before = inner.len();
            self.filter(&mut inner);
            let keep = !inner.is_empty() || before == 0;
            if inner.len() != before {
                tool.set("tools", Value::Array(inner));
            }
            keep
        });
    }
}

fn refused<T>() -> Result<T, GatewayError> {
    Err(GatewayError::request(NOT_WITHOUT))
}

/// Take every web search out of a request, wherever it is declared. `None` if there is none.
///
/// # Errors
/// A 400 if the client asks for nothing but a search: it is the only tool, it is forced, or the
/// model always searches.
pub(crate) fn without(
    text: &JsonText,
    family: Family,
    model: &str,
) -> Result<Option<JsonText>, GatewayError> {
    if gw_prov_openai::searches_the_web(family, model)
        || model.ends_with(":online")
        || model.contains("-search-")
        || model.starts_with("sonar")
    {
        return refused();
    }
    if !may_search(text) {
        return Ok(None);
    }
    let mut taken = Taken::default();
    let mut changed: Vec<(&str, Option<Value>)> = Vec::new();
    if let Some(Value::Array(mut tools)) = text.member_value("tools") {
        taken.filter(&mut tools);
        if taken.count > 0 {
            changed.push(("tools", (!tools.is_empty()).then_some(Value::Array(tools))));
        }
    }
    let before = taken.count;
    if let Some(Value::Array(mut items)) = text.member_value("input") {
        items.retain_mut(|item| {
            if kind(item) != "additional_tools" {
                return true;
            }
            let Some(Value::Array(mut tools)) = item.get("tools").cloned() else { return true };
            let size = tools.len();
            taken.filter(&mut tools);
            let keep = !tools.is_empty() || size == 0;
            item.set("tools", Value::Array(tools));
            keep
        });
        if taken.count > before {
            changed.push(("input", Some(Value::Array(items))));
        }
    }
    if taken.count > 0 && taken.left == 0 {
        return refused();
    }
    for name in ["web_search_options", "search_parameters"] {
        if text.member_value(name).is_some_and(|value| !value.is_null()) {
            changed.push((name, None));
        }
    }
    if let Some(Value::Array(mut plugins)) = text.member_value("plugins") {
        let size = plugins.len();
        let web = |plugin: &Value| plugin.get("id").and_then(Value::as_str) == Some("web");
        plugins.retain(|plugin| !web(plugin));
        if plugins.len() != size {
            let rest = (!plugins.is_empty()).then_some(Value::Array(plugins));
            changed.push(("plugins", rest));
        }
    }
    if changed.is_empty() {
        return Ok(None);
    }
    if taken.count > 0
        && let Some(mut choice) = text.member_value("tool_choice")
    {
        let named = |value: &Value| {
            is_search(value)
                || value.get("name").and_then(Value::as_str).is_some_and(|name| {
                    kind(value) == "tool" && taken.names.iter().any(|n| n == name)
                })
        };
        if named(&choice) {
            return refused();
        }
        if let Some(Value::Array(mut allowed)) = choice.get("tools").cloned() {
            let size = allowed.len();
            allowed.retain(|tool| !named(tool));
            if allowed.is_empty() && size > 0 {
                return refused();
            }
            if allowed.len() != size {
                choice.set("tools", Value::Array(allowed));
                changed.push(("tool_choice", Some(choice)));
            }
        }
    }
    if let Some(Value::Array(mut include)) = text.member_value("include") {
        let size = include.len();
        include.retain(|n| !n.as_str().is_some_and(|n| n.starts_with("web_search_call.")));
        if include.len() != size {
            changed.push(("include", Some(Value::Array(include))));
        }
    }
    replaced(text, &changed).map(Some)
}

/// The same request with some members changed, or left out for `None`.
fn replaced(text: &JsonText, changed: &[(&str, Option<Value>)]) -> Result<JsonText, GatewayError> {
    let mut written = Vec::with_capacity(changed.len());
    for (name, value) in changed {
        let value = value.as_ref().map(|value| py_dumps(value, PyStyle::CompactUnicode));
        let value = value.transpose().map_err(|_| GatewayError::request("Expected valid JSON"))?;
        written.push((*name, value));
    }
    rebuilt(text, |name, raw| match written.iter().find(|(n, _)| *n == name) {
        Some((_, value)) => value.clone().map(String::into_bytes),
        None => Some(raw.to_vec()),
    })
}

/// Every place where a request can offer a search with a price: OpenAI's Responses and Anthropic's
/// Messages. Deeper ones, for example in a namespace, are refused by the translators.
fn priced(op: Operation, tool: &Value) -> bool {
    match op {
        Operation::Responses => kind(tool) == "web_search",
        Operation::Messages => kind(tool).starts_with("web_search_20"),
        _ => false,
    }
}

fn additional(text: &JsonText) -> Vec<Value> {
    let Some(Value::Array(items)) = text.member_value("input") else { return Vec::new() };
    let items = items.into_iter().filter(|item| kind(item) == "additional_tools");
    items.flat_map(|item| list(&item, "tools").to_vec()).collect()
}

/// The request with `limit` wherever it offers a search without a limit of its own, or `None` if
/// nothing changes.
pub(crate) fn limited(
    op: Operation,
    text: &JsonText,
    limit: u64,
) -> Result<Option<JsonText>, GatewayError> {
    if !may_search(text) {
        return Ok(None);
    }
    let absent = |value: Option<&Value>| value.is_none_or(Value::is_null);
    let tools = text.member_value("tools");
    if op == Operation::Responses {
        let tools = tools.as_ref().and_then(Value::as_array).unwrap_or_default();
        let offered = || {
            tools.iter().any(|tool| priced(op, tool))
                || additional(text).iter().any(|tool| priced(op, tool))
        };
        let own = text.member_value("max_tool_calls");
        if !absent(own.as_ref()) || !offered() {
            return Ok(None);
        }
        let field = "max_tool_calls";
        if own.is_some() {
            return replaced(text, &[(field, Some(limit.into()))]).map(Some);
        }
        let bytes = text.bytes();
        let end = bytes.iter().rposition(|b| *b == b'}').unwrap_or(bytes.len());
        let mut out = bytes.get(..end).unwrap_or_default().to_vec();
        out.extend_from_slice(format!(",\"{field}\":{limit}}}").as_bytes());
        let text = JsonText::client(out.into());
        return text.map(Some).map_err(|_| GatewayError::request("Expected valid JSON"));
    }
    let Some(Value::Array(mut tools)) = tools else { return Ok(None) };
    let mut any = false;
    for tool in tools.iter_mut().filter(|tool| priced(op, tool)) {
        if absent(tool.get("max_uses")) {
            tool.set("max_uses", limit.into());
            any = true;
        }
    }
    if !any {
        return Ok(None);
    }
    replaced(text, &[("tools", Some(Value::Array(tools)))]).map(Some)
}

/// The most searches that can run.
pub(crate) fn most(op: Operation, text: &JsonText) -> Searches {
    if !may_search(text) {
        return Searches::None;
    }
    let tools = text.member_value("tools");
    let mut offered: Vec<Value> =
        tools.as_ref().and_then(Value::as_array).unwrap_or_default().to_vec();
    if op == Operation::Responses {
        offered.extend(additional(text));
    }
    offered.retain(|tool| priced(op, tool));
    if offered.is_empty() {
        return Searches::None;
    }
    let most = if op == Operation::Responses {
        text.member_value("max_tool_calls").and_then(|n| n.as_u64())
    } else {
        let limits = offered.iter().map(|tool| tool.get("max_uses").and_then(Value::as_u64));
        limits.sum::<Option<u64>>()
    };
    most.map_or(Searches::Unlimited, Searches::AtMost)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn json(text: &str) -> JsonText {
        JsonText::client(text.to_owned().into()).unwrap()
    }
    const F: Family = Family("openai");
    fn cut(text: &str) -> Result<Option<String>, u16> {
        let done = without(&json(text), F, "gpt-5.4-mini");
        done.map(|t| t.map(|t| String::from_utf8(t.bytes().to_vec()).unwrap()))
            .map_err(|e| e.status.unwrap())
    }

    #[test]
    fn searches_are_taken_out_wherever_they_hide() {
        let f = r#"{"type":"function","name":"web_search"}"#;
        for (before, after) in [
            (
                format!(r#"{{"tools":[{{"type":"web_search"}},{f}]}}"#),
                format!(r#"{{"tools":[{f}]}}"#),
            ),
            (
                format!(
                    r#"{{"a":"ü","tools":[{{"type":"namespace","name":"n","tools":[{{"type":"web\u005fsearch_preview"}}]}},{f}]}}"#
                ),
                format!(r#"{{"a":"ü","tools":[{f}]}}"#),
            ),
            (
                format!(
                    r#"{{"input":[{{"type":"additional_tools","tools":[{{"type":"web_search"}}]}},{{"role":"user"}}],"tools":[{f}]}}"#
                ),
                format!(r#"{{"input":[{{"role":"user"}}],"tools":[{f}]}}"#),
            ),
            (
                format!(
                    r#"{{"input":[{{"type":"additional_tools","tools":[{{"type":"namespace","tools":[{{"type":"web_search"}},{f}]}}]}}]}}"#
                ),
                format!(
                    r#"{{"input":[{{"type":"additional_tools","tools":[{{"type":"namespace","tools":[{f}]}}]}}]}}"#
                ),
            ),
            (
                format!(
                    r#"{{"tools":[{{"type":"web_search"}},{f}],"tool_choice":"auto","include":["web_search_call.action.sources","x"]}}"#
                ),
                format!(r#"{{"tools":[{f}],"tool_choice":"auto","include":["x"]}}"#),
            ),
            (
                r#"{"plugins":[{"id":"web"}],"search_parameters":{"mode":"on"},"m":1}"#.into(),
                r#"{"m":1}"#.into(),
            ),
            (
                format!(r#"{{"tools":[{{"googleSearch":{{}}}},{f}]}}"#),
                format!(r#"{{"tools":[{f}]}}"#),
            ),
            (
                format!(
                    r#"{{"tools":[{{"type":"web_search"}},{f}],"tool_choice":{{"type":"allowed_tools","mode":"auto","tools":[{{"type":"web_search"}},{f}]}}}}"#
                ),
                format!(
                    r#"{{"tools":[{f}],"tool_choice":{{"type":"allowed_tools","mode":"auto","tools":[{f}]}}}}"#
                ),
            ),
        ] {
            assert_eq!(cut(&before), Ok(Some(after)), "{before}");
        }
        for same in [
            format!(r#"{{"tools":[{f}]}}"#),
            r#"{"input":[{"type":"web_search_call","id":"ws_1"}]}"#.into(),
            r#"{"tools":[{"type":"file_search"},{"type":"tool_search"}]}"#.into(),
        ] {
            assert_eq!(cut(&same), Ok(None), "{same}");
        }
    }

    #[test]
    fn a_request_for_nothing_but_a_search_is_refused() {
        let f = r#"{"name":"f","input_schema":{}}"#;
        for text in [
            r#"{"tools":[{"type":"web_search"}]}"#.to_owned(),
            r#"{"tools":[{"type":"namespace","tools":[{"type":"web_search"}]}]}"#.into(),
            format!(
                r#"{{"tools":[{{"type":"web_search"}},{f}],"tool_choice":{{"type":"web_search"}}}}"#
            ),
            format!(
                r#"{{"tools":[{{"type":"web_search_20250305","name":"web_search"}},{f}],"tool_choice":{{"type":"tool","name":"web_search"}}}}"#
            ),
        ] {
            assert_eq!(cut(&text), Err(400), "{text}");
        }
        for model in ["gpt-5-search-api", "x-ai/grok:online"] {
            let error = without(&json("{}"), F, model).unwrap_err();
            assert!(error.message.contains("web_search = \"disabled\""), "{model}");
        }
    }

    #[test]
    fn limits_are_added_and_summed() {
        let (r, m) = (Operation::Responses, Operation::Messages);
        let run = |op, text: &str| {
            let new = limited(op, &json(text), 10).unwrap();
            let text = new.unwrap_or_else(|| json(text));
            (String::from_utf8(text.bytes().to_vec()).unwrap(), most(op, &text))
        };
        let search = r#""tools":[{"type":"web_search"}]"#;
        for (own, limit) in
            [("", 10), (r#","max_tool_calls":null"#, 10), (r#","max_tool_calls":3"#, 3)]
        {
            let (text, most) = run(r, &format!("{{{search}{own}}}"));
            assert_eq!(text, format!(r#"{{{search},"max_tool_calls":{limit}}}"#));
            assert_eq!(most, Searches::AtMost(limit));
        }
        assert_eq!(run(r, &format!(r#"{{{search},"max_tool_calls":-1}}"#)).1, Searches::Unlimited);
        let hidden = r#"{"input":[{"type":"additional_tools","tools":[{"type":"web_search"}]}]}"#;
        assert_eq!(run(r, hidden).1, Searches::AtMost(10));
        let tool = r#"{"type":"web_search_20250305","name":"web_search""#;
        let (text, most) = run(m, &format!(r#"{{"tools":[{tool}}},{tool},"max_uses":2}}]}}"#));
        assert_eq!(text, format!(r#"{{"tools":[{tool},"max_uses":10}},{tool},"max_uses":2}}]}}"#));
        assert_eq!(most, Searches::AtMost(12));
        assert_eq!(run(m, r#"{"tools":[{"type":"custom","name":"research"}]}"#).1, Searches::None);
    }
}
