//! Chat for providers that speak Anthropic Messages, and for partner models on Vertex AI.
//!
//! [`AnthropicChat`] sends to Anthropic's own API. [`VertexChat`] sends Claude, Mistral and the
//! open models that Google hosts, and leaves Gemini to another translator. Both take OpenAI Chat
//! requests and give OpenAI Chat replies.
//!
//! Text and images of a request are copied as they were written, never decoded and encoded again.

mod anthropic;
mod closing;
#[cfg(test)]
mod fixtures;
mod json;
mod partner;
mod regex;
mod reply;
mod request;
mod size;
mod tables;
mod text;
mod usage;
mod vertex;

pub use anthropic::AnthropicChat;
pub use vertex::{VertexChat, supports_global_chat};

use gw_types::{ApiRequest, Clock, GatewayError};
use json::Node;

/// Read and tidy a Chat body. The flag says whether it now differs from its text.
fn read<'a>(req: &'a ApiRequest) -> Result<(Node<'a>, bool), GatewayError> {
    let refuse = |what: &str| GatewayError::unsupported(what);
    let doc = json::parse_checked(req.text.bytes()).ok_or_else(|| refuse("Expected messages"))?;
    let mut body = doc.root;
    let edited = request::normalize(&mut body);
    let messages = body.get("messages").and_then(Node::array).unwrap_or_default();
    if messages.is_empty() || messages.iter().any(|m| m.object().is_none()) {
        return Err(refuse("Expected messages"));
    }
    if body.get("stream").is_some_and(|s| s.bool().is_none()) {
        return Err(refuse("Invalid stream option"));
    }
    Ok((body, edited))
}

/// Whether the client's stream may end with a usage event. The pipeline hides it later unless
/// the client asked for it.
fn include_usage(body: &Node<'_>) -> bool {
    let options = body.get("stream_options");
    options.and_then(|o| o.get("include_usage")).and_then(Node::bool).unwrap_or(true)
}

fn now(clock: &dyn Clock) -> i64 {
    clock.wall() as i64
}
