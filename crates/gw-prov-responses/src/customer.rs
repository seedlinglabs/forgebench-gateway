//! Responses from an endpoint the operator's customer runs. Ports the Responses part of
//! `customer_gateway.py`.
//!
//! Nobody vouches for such a server. Every event is checked and written anew, and the terminal
//! event waits until the stream has ended cleanly, because it carries the usage that is charged.

use crate::json::{
    absent_or, absent_or_empty, absent_or_false, absent_or_text, encode, is_count, only, some,
    strip, text, truthy,
};
use crate::mask::rewrite;
use crate::printable::is_printable;
use crate::reply::Reader;
use crate::rules;
use crate::stream::{Watch, frames, is_terminal};
use gw_types::{
    Destination, GatewayError, JsonText, Outcome, ReplyHead, Secret, StreamStage, Target, Value,
};
use gw_wire::observe::{Ending, Evidence};
use gw_wire::sse::{SseEvents, SseFrame};
use gw_wire::usage::verified_response_usage;
use std::sync::Arc;

const MAX_TOKENS: u64 = (1 << 31) - 1;

/// The operator's host, checked again.
pub(crate) fn host(target: &Target) -> Result<String, GatewayError> {
    let Destination::Customer { host } = &target.destination else {
        return Err(GatewayError::unsupported("Invalid customer Responses host"));
    };
    if !is_host(host) {
        return Err(GatewayError::unsupported("Invalid customer Responses host"));
    }
    if !is_printable(&target.model)
        || strip(&target.model) != target.model
        || target.timeout.is_zero()
    {
        return Err(GatewayError::unsupported("Invalid customer Responses target"));
    }
    Ok(host.to_ascii_lowercase())
}

/// A DNS name of at least two labels. The last one starts with a letter.
fn is_host(host: &str) -> bool {
    let label = |label: &str| {
        (1..=63).contains(&label.len())
            && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && !label.starts_with('-')
            && !label.ends_with('-')
    };
    host.len() <= 253
        && host.split('.').all(label)
        && host.rsplit_once('.').is_some_and(|(_, last)| {
            last.len() >= 2 && last.starts_with(|c: char| c.is_ascii_alphabetic())
        })
}

/// The output limit of a checked request.
pub(crate) fn limit(body: &Value) -> Option<u64> {
    body.get("max_output_tokens").and_then(Value::as_u64)
}

fn inline_text(input: Option<&Value>) -> bool {
    let nonblank = |text: Option<&str>| text.is_some_and(|text| !strip(text).is_empty());
    rules::strict_input(input, false)
        && match input {
            Some(Value::Array(items)) => items.iter().all(|item| match item.get("content") {
                Some(Value::Array(parts)) => parts.iter().all(|part| nonblank(text(part, "text"))),
                content => nonblank(content.and_then(Value::as_str)),
            }),
            input => nonblank(input.and_then(Value::as_str)),
        }
}

/// What a customer endpoint accepts beyond the common rules.
pub(crate) fn request(body: &Value) -> Result<(), GatewayError> {
    let fields = [
        "model",
        "input",
        "instructions",
        "store",
        "stream",
        "max_output_tokens",
        "temperature",
        "top_p",
    ];
    let within = |name: &str, most: f64| {
        body.get(name).is_none_or(|value| {
            value.as_number().is_some_and(|n| (0.0..=most).contains(&n.as_f64()))
        })
    };
    let valid = only(body, &fields)
        && body.get("store") == Some(&Value::Bool(false))
        && text(body, "model").is_some_and(is_printable)
        && absent_or_text(body, "instructions")
        && inline_text(body.get("input"))
        && (body.get("max_output_tokens").is_none()
            || limit(body).is_some_and(|limit| (1..=MAX_TOKENS).contains(&limit)))
        && within("temperature", 2.0)
        && within("top_p", 1.0);
    if valid {
        Ok(())
    } else {
        Err(GatewayError::unsupported("Unsupported customer Responses request"))
    }
}

/// An error the provider reports inside a 2xx reply.
pub(crate) fn reported(reply: &Value, message: &str) -> Option<GatewayError> {
    (truthy(reply.get("error")) || text(reply, "type") == Some("error"))
        .then(|| GatewayError::provider(502, message))
}

fn text_part(part: &Value) -> bool {
    match text(part, "type") {
        Some("output_text") => text(part, "text").is_some(),
        Some("refusal") => text(part, "refusal").is_some(),
        _ => false,
    }
}

fn text_message(item: &Value) -> bool {
    text(item, "type") == Some("message")
        && text(item, "role") == Some("assistant")
        && item
            .get("content")
            .and_then(Value::as_array)
            .is_some_and(|parts| parts.iter().all(text_part))
}

/// A reply of text messages that refers to nothing stored.
fn stateless_output(data: &Value) -> bool {
    let foreign = ["type", "response", "meta", "usage_metadata", "usageMetadata"];
    text(data, "object") == Some("response")
        && foreign.iter().all(|name| data.get(name).is_none())
        && data
            .get("output")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().all(text_message))
        && absent_or_false(data, "store")
        && absent_or_false(data, "background")
        && !some(data.get("previous_response_id"))
        && !some(data.get("conversation"))
        && absent_or(data, "service_tier", "default")
        && absent_or_empty(data, "tools")
}

/// Whether a final reply is complete and its raw counters agree with each other and the limit.
pub(crate) fn verified(data: &Value, limit: Option<u64>) -> bool {
    let kind = match text(data, "status") {
        Some("completed") => "response.completed",
        Some("incomplete") => "response.incomplete",
        Some("failed") => "response.failed",
        _ => return false,
    };
    if !stateless_output(data) || !verified_response_usage(data, kind) {
        return false;
    }
    let Some(usage) = data.get("usage") else { return false };
    let count = |value: &Value, name: &str| value.get(name).and_then(Value::as_u64);
    let fields = [
        "input_tokens",
        "output_tokens",
        "total_tokens",
        "input_tokens_details",
        "output_tokens_details",
    ];
    let details = |side: &str, details: &str, key: &str| {
        let Some(details) = usage.get(details) else { return true };
        // Some servers report zero cache writes.
        let writes = side == "input_tokens" && details.get("cache_write_tokens").is_some();
        let known = if writes {
            only(details, &[key, "cache_write_tokens"])
        } else {
            only(details, &[key])
        };
        known
            && (!writes || count(details, "cache_write_tokens") == Some(0))
            && (details.get(key).is_none()
                || count(details, key).is_some_and(|n| Some(n) <= count(usage, side)))
    };
    only(usage, &fields)
        && count(usage, "total_tokens").is_some_and(|total| total <= MAX_TOKENS)
        && limit.is_none_or(|limit| count(usage, "output_tokens").is_some_and(|n| n <= limit))
        && details("input_tokens", "input_tokens_details", "cached_tokens")
        && details("output_tokens", "output_tokens_details", "reasoning_tokens")
}

/// An event of the text protocol and nothing else.
fn text_event(kind: &str, event: &Value) -> bool {
    let fields = |more: &[&str]| {
        let base = [
            "type",
            "model",
            "sequence_number",
            "obfuscation",
            "item_id",
            "output_index",
            "content_index",
        ];
        let known = |name: &str| base.contains(&name) || more.contains(&name);
        event.as_object().is_some_and(|members| members.iter().all(|(name, _)| known(name)))
    };
    let string = |name: &str| text(event, name).is_some();
    match kind {
        "response.output_item.added" | "response.output_item.done" => {
            fields(&["item"]) && event.get("item").is_some_and(text_message)
        }
        "response.content_part.added" | "response.content_part.done" => {
            fields(&["part"]) && event.get("part").is_some_and(text_part)
        }
        "response.output_text.delta" => fields(&["delta", "logprobs"]) && string("delta"),
        "response.output_text.done" => fields(&["text", "logprobs"]) && string("text"),
        "response.refusal.delta" => fields(&["delta"]) && string("delta"),
        "response.refusal.done" => fields(&["refusal"]) && string("refusal"),
        _ => false,
    }
}

const INVALID: &str = "Invalid customer Responses stream";
const STREAM_ERROR: &[u8] = b"event: error\ndata: {\"type\":\"error\",\"code\":\"server_error\",\
\"message\":\"Invalid customer Responses stream\",\"error\":{\"type\":\"server_error\",\
\"message\":\"Invalid customer Responses stream\"}}\n\n";

fn invalid() -> GatewayError {
    GatewayError::reply_rejected(INVALID)
}

fn require(valid: bool) -> Result<(), GatewayError> {
    if valid { Ok(()) } else { Err(invalid()) }
}

pub(crate) struct Stage {
    events: SseEvents,
    rules: Rules,
    watch: Watch,
    /// The reply wasn't a 200 event stream. Python says so once the first output is ready.
    wrong_head: bool,
}

struct Rules {
    alias: Arc<str>,
    key: Secret,
    secrets: Vec<Secret>,
    limit: Option<u64>,
    /// The end of the text so far, as long as the key. Deltas may split a key.
    suffix: String,
    sequence: Option<u64>,
    started: bool,
    /// The last event, held back until the stream has ended.
    terminal: Vec<u8>,
    done: bool,
    response_id: Option<String>,
}

impl Stage {
    pub fn new(reader: Reader, head: &ReplyHead, limit: Option<u64>) -> Self {
        let mime = head.header("content-type").unwrap_or_default();
        let mime = strip(mime.split(';').next().unwrap_or_default());
        Self {
            events: SseEvents::new(),
            watch: Watch::new(reader.family),
            wrong_head: head.status != 200 || !mime.eq_ignore_ascii_case("text/event-stream"),
            rules: Rules {
                alias: reader.alias,
                key: reader.key,
                secrets: reader.secrets,
                limit,
                suffix: String::new(),
                sequence: None,
                started: false,
                terminal: Vec::new(),
                done: false,
                response_id: None,
            },
        }
    }
}

fn wrong_head() -> GatewayError {
    GatewayError::reply_rejected("Expected customer Responses event stream")
}

impl Rules {
    /// The event as the client gets it. `None` if it is dropped or held back.
    fn frame(&mut self, frame: SseFrame<'_>) -> Result<Option<Vec<u8>>, GatewayError> {
        let raw = frame.raw;
        let bare = |i: usize| raw.get(i) == Some(&b'\r') && raw.get(i + 1) != Some(&b'\n');
        require(!memchr::memchr_iter(b'\r', raw).any(bare))?;
        let lines = raw.split(|b| *b == b'\n').map(|line| line.strip_suffix(b"\r").unwrap_or(line));
        let fields: [&[u8]; 5] = [b":", b"event:", b"data:", b"id:", b"retry:"];
        let (mut silent, mut names) = (true, Vec::new());
        for line in lines {
            require(line.is_empty() || fields.iter().any(|field| line.starts_with(field)))?;
            silent &= line.is_empty() || line.starts_with(b":");
            names.extend(line.strip_prefix(b"event:"));
        }
        let data = frame.data();
        if data.is_none() && silent {
            return Ok(None);
        }
        if !self.terminal.is_empty() {
            require(data.as_deref() == Some(b"[DONE]") && !self.done && names.is_empty())?;
            self.done = true;
            return Ok(None);
        }
        let data = data.unwrap_or_default().into_owned();
        let mut event = JsonText::client(data.into()).map_err(|_| invalid())?.value();
        if let Some(error) = reported(&event, INVALID) {
            return Err(error);
        }
        let kind = text(&event, "type").ok_or_else(invalid)?.to_owned();
        require(match names.as_slice() {
            [] => true,
            [name] => std::str::from_utf8(name).is_ok_and(|name| strip_ascii(name) == kind),
            _ => false,
        })?;
        self.envelope(&event, &kind)?;
        if is_terminal(&kind) || matches!(&*kind, "response.created" | "response.in_progress") {
            require(only(
                &event,
                &["type", "model", "sequence_number", "obfuscation", "response"],
            ))?;
            let Value::Object(members) = &mut event else { return Err(invalid()) };
            let reply = members.iter_mut().find(|(name, _)| name == "response");
            self.response(&kind, reply.map(|(_, reply)| reply).ok_or_else(invalid)?)?;
        } else {
            require(text_event(&kind, &event))?;
        }
        self.public(&mut event, 0)?;
        self.split_key(&event)?;
        let json = encode(&event).ok_or_else(invalid)?;
        let out = format!("event: {kind}\ndata: {json}\n\n").into_bytes();
        if is_terminal(&kind) {
            self.terminal = out;
            return Ok(None);
        }
        Ok(Some(out))
    }

    /// Members that every event can have.
    fn envelope(&mut self, event: &Value, kind: &str) -> Result<(), GatewayError> {
        require(event.get("item_id").is_none_or(|id| id.as_str().is_some_and(|s| !s.is_empty())))?;
        require(absent_or_text(event, "obfuscation"))?;
        let logprobs = event.get("logprobs");
        require(!some(logprobs) || logprobs.is_some_and(|list| list.as_array().is_some()))?;
        for name in ["sequence_number", "output_index", "content_index"] {
            require(event.get(name).is_none_or(is_count))?;
        }
        if let Some(number) = event.get("sequence_number") {
            let number = number.as_u64().ok_or_else(invalid)?;
            require(self.sequence.is_none_or(|last| number > last))?;
            self.sequence = Some(number);
        }
        require(kind != "response.created" || !self.started)?;
        self.started = true;
        Ok(())
    }

    fn response(&mut self, kind: &str, reply: &mut Value) -> Result<(), GatewayError> {
        if is_terminal(kind) {
            if !verified(reply, self.limit)
                || kind.strip_prefix("response.") != text(reply, "status")
            {
                return Err(reported(reply, INVALID).unwrap_or_else(invalid));
            }
            require(self.response_id.is_none() || reply.get("id").is_some())?;
        } else {
            require(
                stateless_output(reply)
                    && text(reply, "status") == Some("in_progress")
                    && ["usage", "error", "incomplete_details"]
                        .iter()
                        .all(|name| !some(reply.get(name))),
            )?;
        }
        if let Some(id) = reply.get("id") {
            let id = id.as_str().filter(|id| !id.is_empty()).ok_or_else(invalid)?;
            require(self.response_id.as_deref().is_none_or(|known| known == id))?;
            self.response_id = Some(id.to_owned());
        }
        if reply.get("model").is_none() {
            reply.set("model", (&*self.alias).into());
        }
        rewrite(reply, &self.alias, &self.secrets, false);
        Ok(())
    }

    /// Servers sometimes attach a model to an item or part. Put the alias there too, and refuse
    /// anything that shows the key or reports usage in a second place.
    fn public(&self, value: &mut Value, depth: usize) -> Result<(), GatewayError> {
        let key = self.key.expose();
        match value {
            Value::Object(members) => {
                for (name, member) in members {
                    let foreign = matches!(
                        &**name,
                        "tool_calls" | "function_call" | "usage_metadata" | "usageMetadata"
                    );
                    // The usage of the response itself is one level down.
                    require(!name.contains(key) && !foreign && (name != "usage" || depth == 1))?;
                    if name == "model" {
                        *member = (&*self.alias).into();
                    }
                    let response = depth == 0 && name == "response";
                    self.public(member, if response { 1 } else { 2 })?;
                }
                Ok(())
            }
            Value::Array(items) => items.iter_mut().try_for_each(|item| self.public(item, 2)),
            Value::String(text) => require(!text.contains(key)),
            _ => Ok(()),
        }
    }

    fn split_key(&mut self, event: &Value) -> Result<(), GatewayError> {
        let Some(delta) = text(event, "delta") else { return Ok(()) };
        self.suffix.push_str(delta);
        let key = self.key.expose();
        require(!self.suffix.contains(key))?;
        // The key is ASCII, so its length in bytes is its length in characters.
        let cut = self.suffix.char_indices().rev().nth(key.len() - 1).map_or(0, |(i, _)| i);
        self.suffix.drain(..cut);
        Ok(())
    }
}

/// Python's `bytes.strip`.
fn strip_ascii(text: &str) -> &str {
    text.trim_matches(|c| matches!(c, ' ' | '\t'..='\r'))
}

impl StreamStage for Stage {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let Self { events, rules, watch, wrong_head: wrong } = self;
        let result = frames(events, chunk, |frame| {
            if let Some(event) = rules.frame(frame)? {
                if *wrong {
                    return Err(wrong_head());
                }
                watch.see(&event)?;
                out.extend_from_slice(&event);
            }
            Ok(())
        });
        result.map_err(|error| self.watch.fail(error))
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if self.rules.terminal.is_empty() || self.events.finish().is_some() {
            let error = GatewayError::reply_rejected("Incomplete customer Responses stream");
            return Err(self.watch.fail(error));
        }
        if self.wrong_head {
            return Err(self.watch.fail(wrong_head()));
        }
        self.watch.see(&self.rules.terminal)?;
        out.extend_from_slice(&self.rules.terminal);
        if self.rules.done {
            out.extend_from_slice(b"data: [DONE]\n\n");
        }
        let evidence = Evidence { usage_final: true, private_usage: None };
        Ok(self.watch.end(Ending::Clean(evidence)))
    }

    /// An error event. The stream then ends cleanly, so that SDKs report it.
    fn failure(&mut self, _error: &GatewayError, out: &mut Vec<u8>) {
        out.extend_from_slice(STREAM_ERROR);
    }
}
