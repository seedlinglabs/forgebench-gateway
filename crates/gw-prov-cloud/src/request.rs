//! What every Chat request goes through before its provider's own rules, and its size.

use crate::node::{Mode, Node, Text, parse};
use bytes::Bytes;
use gw_size::{Api, Extra, Sizes, estimate_tokens, scan_request, token_sizes};
use gw_types::text::is_printable;
use gw_types::{ApiRequest, Call, GatewayError, Operation, Target};
use simdutf8::basic::from_utf8;

/// `Some(())` if a rule holds. Encoders use `?` on it and name no reason, like Python.
pub(crate) fn ok(rule: bool) -> Option<()> {
    rule.then_some(())
}

/// Options that SDKs send as null when they are unset. Other nulls stay visible.
const NULLABLE: [&str; 31] = [
    "audio",
    "frequency_penalty",
    "logit_bias",
    "logprobs",
    "max_completion_tokens",
    "max_tokens",
    "metadata",
    "modalities",
    "n",
    "parallel_tool_calls",
    "prediction",
    "presence_penalty",
    "prompt_cache_key",
    "prompt_cache_retention",
    "reasoning_effort",
    "response_format",
    "safety_identifier",
    "seed",
    "service_tier",
    "stop",
    "store",
    "stream",
    "stream_options",
    "temperature",
    "tool_choice",
    "tools",
    "top_logprobs",
    "top_p",
    "user",
    "verbosity",
    "web_search_options",
];

/// A request without unset options and without the copies that SDKs add to assistant messages.
pub(crate) struct Chat<'a> {
    pub body: Node<'a>,
    source: &'a str,
    /// The same text, to send slices of.
    pub bytes: &'a Bytes,
    /// An unset option was left out.
    pub dropped: bool,
    /// An assistant message was cleaned.
    pub replayed: bool,
    pub stream: bool,
}

pub(crate) fn open<'a>(req: &'a ApiRequest, target: &Target) -> Result<Chat<'a>, GatewayError> {
    if req.op != Operation::Chat {
        return Err(GatewayError::unsupported("Unsupported provider operation"));
    }
    if !target.replicas.is_empty() && target.family.0 != "azure" {
        return Err(GatewayError::unsupported("Ordered replicas require Azure chat"));
    }
    let refused = |_| GatewayError::request("Expected JSON");
    let source = from_utf8(req.text.bytes()).map_err(|_| GatewayError::request("Expected JSON"))?;
    let mut body = parse(source, Mode::Trusted).map_err(refused)?;
    let unset =
        |(key, value): &(Text, Node)| value.is_null() && NULLABLE.iter().any(|name| key.is(name));
    let members = body.members().unwrap_or_default();
    let dropped = members.iter().any(unset);
    if dropped {
        body = Node::object(members.iter().filter(|m| !unset(m)).cloned().collect());
    }
    let messages = body
        .get("messages")
        .and_then(Node::items)
        .filter(|list| !list.is_empty() && list.iter().all(|m| m.members().is_some()))
        .ok_or_else(|| GatewayError::unsupported("Expected messages"))?;
    let stream = match body.get("stream") {
        None => false,
        Some(value) => {
            value.as_bool().ok_or_else(|| GatewayError::unsupported("Invalid stream option"))?
        }
    };
    let cleaned: Vec<_> = messages.iter().map(replay).collect();
    let replayed = cleaned.iter().any(Option::is_some);
    if replayed {
        let list =
            messages.iter().zip(cleaned).map(|(old, new)| new.unwrap_or_else(|| old.clone()));
        let list = Node::array(list.collect());
        body = with(&body, "messages", list);
    }
    Ok(Chat { body, source, bytes: req.text.bytes(), dropped, replayed, stream })
}

/// A copy with one member replaced, or appended if there is none.
pub(crate) fn with<'a>(object: &Node<'a>, name: &'a str, value: Node<'a>) -> Node<'a> {
    let mut members = object.members().unwrap_or_default().to_vec();
    match members.iter_mut().find(|(key, _)| key.is(name)) {
        Some(member) => member.1 = value,
        None => members.push((Text::plain(name), value)),
    }
    Node::object(members)
}

/// Clean an assistant message that came from an SDK. `None` if there is nothing to do.
fn replay<'a>(message: &Node<'a>) -> Option<Node<'a>> {
    const UNSET: [&str; 5] = ["refusal", "annotations", "audio", "function_call", "tool_calls"];
    if !message.get("role").is_some_and(|role| role.is("assistant")) {
        return None;
    }
    let extra = |(key, value): &(Text, Node)| {
        key.is("parsed")
            || (value.is_null() && UNSET.iter().any(|name| key.is(name)))
            || (key.is("annotations") && value.items().is_some_and(<[_]>::is_empty))
    };
    let members = message.members()?;
    let calls = message.get("tool_calls").and_then(replay_calls);
    if calls.is_none() && !members.iter().any(extra) {
        return None;
    }
    let mut kept: Vec<_> = members.iter().filter(|m| !extra(m)).cloned().collect();
    if let Some(calls) = calls
        && let Some(member) = kept.iter_mut().find(|(key, _)| key.is("tool_calls"))
    {
        member.1 = calls;
    }
    Some(Node::object(kept))
}

/// Drop a redundant stream index and the parsed copy of the arguments.
fn replay_calls<'a>(calls: &Node<'a>) -> Option<Node<'a>> {
    let calls = calls.items()?;
    let clean = |(position, call): (usize, &Node<'a>)| {
        let index = |(key, value): &(Text, Node)| {
            key.is("index") && value.count() == Some(&*position.to_string())
        };
        let parsed = |(key, _): &(Text, Node)| key.is("parsed_arguments");
        let members = call.members()?;
        let function = call.get("function").and_then(Node::members);
        let function = function.filter(|f| f.iter().any(parsed));
        if function.is_none() && !members.iter().any(index) {
            return None;
        }
        let call = Node::object(members.iter().filter(|m| !index(m)).cloned().collect());
        Some(match function {
            None => call,
            Some(f) => {
                let f = Node::object(f.iter().filter(|m| !parsed(m)).cloned().collect());
                with(&call, "function", f)
            }
        })
    };
    let cleaned: Vec<_> = calls.iter().enumerate().map(clean).collect();
    if cleaned.iter().all(Option::is_none) {
        return None;
    }
    let list = calls.iter().zip(cleaned).map(|(old, new)| new.unwrap_or_else(|| old.clone()));
    Some(Node::array(list.collect()))
}

/// An alias that Python's adapters accept.
pub(crate) fn is_alias(alias: &str) -> bool {
    !Text::plain(alias).is_blank() && is_printable(alias)
}

impl<'a> Chat<'a> {
    /// The client's exact text.
    pub fn source(&self) -> &'a str {
        self.source
    }

    pub fn messages(&self) -> &[Node<'a>] {
        self.body.get("messages").and_then(Node::items).unwrap_or_default()
    }

    /// Python sizes the client's request with the provider's model, not what the provider gets.
    pub fn call(&self, req: &ApiRequest, target: &Target) -> Result<Call, GatewayError> {
        let Sizes { prompt, completion, bound } = self.sizes()?;
        Ok(Call {
            op: Operation::Chat,
            alias: req.alias.clone(),
            family: target.family,
            upstream_model: target.model.as_str().into(),
            stream: self.stream,
            prompt_tokens: prompt,
            completion_tokens: completion,
            bound: (&bound).into(),
            requested_output: self.requested_output(),
            full_input: Some(prompt.saturating_add(self.hidden_history())),
            units: None,
        })
    }

    fn sizes(&self) -> Result<Sizes, GatewayError> {
        // One pass over the source, if it says the same as the cleaned body. Unset options
        // don't count.
        if !self.replayed
            && let Ok(scanned) = scan_request(self.source.as_bytes(), Api::Chat)
        {
            return Ok(scanned.sizes);
        }
        let body = self.body.to_value();
        let messages = body.get("messages").and_then(gw_types::Value::as_array);
        token_sizes(messages.unwrap_or_default(), &Extra::from_body(&body), &[], false)
            .map_err(|_| GatewayError::unsupported("Cannot estimate this request"))
    }

    /// The output limit across all choices, if exactly one was set. A product beyond 64 bits
    /// becomes the largest number, which no budget covers.
    fn requested_output(&self) -> Option<u64> {
        let positive = |node: &Node| {
            ok(node.is_positive())?;
            Some(node.count()?.parse().unwrap_or(u64::MAX))
        };
        ok(!self.body.has("max_output_tokens"))?;
        let limits = (self.body.get("max_tokens"), self.body.get("max_completion_tokens"));
        let limit: u64 = match limits {
            (Some(limit), None) | (None, Some(limit)) => positive(limit)?,
            _ => return None,
        };
        let choices = self.body.get("n").map_or(Some(1), positive)?;
        Some(limit.saturating_mul(choices))
    }

    /// Tokens of the history that the estimate leaves out. Only `max_input_tokens` counts them.
    fn hidden_history(&self) -> u64 {
        let mut total = 0u64;
        let mut add = |node: Option<&Node>| {
            if let Some(text) = node.and_then(Node::text) {
                total = total.saturating_add(estimate_tokens(&text.decode()));
            }
        };
        for message in self.messages() {
            if !message.get("role").is_some_and(|role| role.is("assistant")) {
                continue;
            }
            add(message.get("refusal"));
            let reasoning = message.get("reasoning_content");
            add(reasoning);
            if !reasoning.is_some_and(Node::truthy) {
                let blocks = message.get("thinking_blocks").and_then(Node::items);
                blocks.unwrap_or_default().iter().for_each(|block| add(block.get("thinking")));
            }
        }
        total
    }
}
