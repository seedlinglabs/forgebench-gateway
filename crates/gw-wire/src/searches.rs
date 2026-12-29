//! The web searches that OpenAI and Anthropic run and charge for: how many ran, by the provider's
//! own answer (Python: `providers/web_search.py`).

use crate::scan::{Want, some};
use gw_types::Value;

pub(crate) const MESSAGE_SEARCHES: (&str, Want) =
    ("server_tool_use", Want::Of(&[("web_search_requests", Want::Leaf)]));
pub(crate) const RESPONSE_COUNT: (&str, Want) =
    ("tool_usage", Want::Of(&[("web_search", Want::Of(&[("num_requests", Want::Leaf)]))]));
pub(crate) const RESPONSE_ITEMS: (&str, Want) = (
    "output",
    Want::Each(&Want::Of(&[("type", Want::Leaf), ("action", Want::Of(&[("type", Want::Leaf)]))])),
);

fn kind(value: &Value) -> Option<&str> {
    value.get("type").and_then(Value::as_str)
}

/// Whether OpenAI charges for this output item as a search. Opening a page and looking for a text
/// in it are free. An unknown action counts.
pub(crate) fn is_paid(item: &Value) -> bool {
    kind(item) == Some("web_search_call")
        && !matches!(item.get("action").and_then(kind), Some("open_page" | "find_in_page"))
}

/// Searches of a finished OpenAI response, or `None` if it doesn't tell. Its own count wins.
pub fn in_response(response: &Value) -> Option<u64> {
    if let Some(usage) = some(response.get("tool_usage")) {
        return usage.get("web_search")?.get("num_requests")?.as_u64();
    }
    let output = response.get("output")?.as_array()?;
    if output.iter().any(|item| item.as_object().is_none()) {
        return None;
    }
    Some(output.iter().filter(|item| is_paid(item)).count() as u64)
}

/// Searches of a finished Anthropic message by its `usage`. `ran` says that the message shows a
/// tool that the provider ran.
pub fn in_message(usage: &Value, ran: bool) -> Option<u64> {
    let Some(tools) = some(usage.get("server_tool_use")) else {
        return (!ran).then_some(0);
    };
    let _ = tools.as_object()?;
    tools.get("web_search_requests").map_or(Some(0), Value::as_u64)
}

/// Whether a complete message shows a tool that the provider ran.
pub fn tool_ran(message: &Value) -> bool {
    let content = message.get("content").and_then(Value::as_array).unwrap_or_default();
    content.iter().any(|block| kind(block) == Some("server_tool_use"))
}
