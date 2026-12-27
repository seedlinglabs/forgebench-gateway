//! ConverseStream messages to Chat events.

use crate::bedrock::{finish_reason, identifier, usage};
use crate::node::{Mode, Node, Text, parse, quote};
use crate::reply::{UNPROVEN, completed, completion_id, now, push_joined};
use crate::request::ok;
use crate::text::hide;
use gw_types::{Family, GatewayError, Outcome, Secret, StreamStage};
use gw_wire::aws::{Header, Message, Messages};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Block {
    Text,
    Tool,
}

pub(crate) struct Converse {
    frames: Messages,
    inner: Translation,
}

/// The state of one reply. Only this exact order of events is accepted: a start, one or more
/// blocks, a stop, and the usage.
struct Translation {
    /// Every event up to its choices.
    base: String,
    family: Family,
    names: HashSet<String>,
    secrets: Vec<Secret>,
    include_usage: bool,
    started: bool,
    /// Blocks that ended.
    index: u64,
    block: Option<Block>,
    calls: HashSet<String>,
    arguments: String,
    reason: Option<&'static str>,
    usage: Option<String>,
    /// Usage appeared where none belongs, so the final report isn't the only one.
    ambiguous: bool,
}

impl Converse {
    pub fn new(
        alias: &str,
        family: Family,
        names: HashSet<String>,
        secrets: Vec<Secret>,
        include_usage: bool,
    ) -> Self {
        let mut base = format!(
            "data: {{\"id\":\"{}\",\"object\":\"chat.completion.chunk\",\"model\":",
            completion_id()
        );
        quote(alias, &mut base);
        base.push_str(&format!(",\"created\":{},\"choices\":[", now()));
        let inner = Translation {
            base,
            family,
            names,
            secrets,
            include_usage,
            started: false,
            index: 0,
            block: None,
            calls: HashSet::new(),
            arguments: String::new(),
            reason: None,
            usage: None,
            ambiguous: false,
        };
        Self { frames: Messages::new(), inner }
    }
}

fn invalid() -> GatewayError {
    GatewayError::reply_rejected("Invalid Bedrock Converse stream")
}

impl StreamStage for Converse {
    /// Python drops the events before a bad one if they came in the same chunk. Here they are
    /// in `out`, so the result doesn't depend on the cut.
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let mut result = Ok(());
        let fed = self.frames.feed(chunk, |message| {
            result = self.inner.message(&message, out);
            result.is_ok()
        });
        result.and(fed.map_err(|_| invalid()))
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let inner = &self.inner;
        let (Some(usage), Some(reason), true) =
            (&inner.usage, inner.reason, self.frames.is_empty())
        else {
            return Err(GatewayError::reply_rejected("Incomplete Bedrock Converse stream"));
        };
        let mut end = String::new();
        inner.delta("", Some(reason), &mut end);
        if inner.include_usage {
            end.push_str(&inner.base);
            end.push_str(&format!("],\"usage\":{usage}}}\n\n"));
        }
        end.push_str("data: [DONE]\n\n");
        out.extend_from_slice(end.as_bytes());
        if inner.ambiguous {
            return Ok(UNPROVEN);
        }
        let usage = parse(usage, Mode::Trusted).ok();
        Ok(completed(inner.family, usage.as_ref()))
    }

    /// Python breaks off the connection without a word.
    fn failure(&mut self, _error: &GatewayError, _out: &mut Vec<u8>) {}
}

impl Translation {
    fn delta(&self, delta: &str, reason: Option<&str>, out: &mut String) {
        out.push_str(&self.base);
        out.push_str("{\"index\":0,\"delta\":{");
        out.push_str(delta);
        out.push_str("},\"finish_reason\":");
        match reason {
            Some(reason) => quote(reason, out),
            None => out.push_str("null"),
        }
        out.push_str("}]}\n\n");
    }

    fn arguments(&self, fragment: Text<'_>, out: &mut String) {
        let index = self.calls.len().saturating_sub(1);
        let mut delta =
            format!("\"tool_calls\":[{{\"index\":{index},\"function\":{{\"arguments\":");
        push_joined(&[fragment], &mut delta);
        delta.push_str("}}]");
        self.delta(&delta, None, out);
    }

    fn message(&mut self, message: &Message<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let kind = message.header(":message-type");
        if kind == Some(Header::Text("error")) {
            return Err(GatewayError::provider(502, "Bedrock event stream error"));
        }
        if message.header(":content-type") != Some(Header::Text("application/json")) {
            return Err(invalid());
        }
        let payload = std::str::from_utf8(message.payload).map_err(|_| invalid())?;
        let data = parse(payload, Mode::Strict).map_err(|_| invalid())?;
        if data.members().is_none() {
            return Err(invalid());
        }
        match kind {
            Some(Header::Text("exception")) => {
                let name = message.header(":exception-type").ok_or_else(invalid)?;
                Err(self.exception(name, &data).unwrap_or_else(invalid))
            }
            Some(Header::Text("event")) => {
                let Some(Header::Text(event)) = message.header(":event-type") else {
                    return Err(invalid());
                };
                let mut text = String::new();
                self.event(event, &data, &mut text).ok_or_else(invalid)?;
                out.extend_from_slice(text.as_bytes());
                Ok(())
            }
            _ => Err(invalid()),
        }
    }

    fn exception(&self, name: Header<'_>, data: &Node<'_>) -> Option<GatewayError> {
        let status = match name {
            Header::Text("throttlingException") => 429,
            Header::Text("validationException") => 400,
            Header::Text("serviceUnavailableException") => 503,
            Header::Text("internalServerException") => 500,
            Header::Text("modelStreamErrorException") => 424,
            _ => 502,
        };
        let detail = match data.get("message") {
            Some(message) => message.text()?.decode(),
            None => "Bedrock stream exception".into(),
        };
        Some(GatewayError::provider(status, hide(&detail, &self.secrets)))
    }

    fn event(&mut self, event: &str, data: &Node<'_>, out: &mut String) -> Option<()> {
        ok(!data.has("error") && self.usage.is_none())?;
        self.ambiguous |= event != "metadata" && data.has("usage");
        if !self.started {
            ok(event == "messageStart" && data.has_exactly(&["role"]))?;
            ok(data.get("role")?.is("assistant"))?;
            self.started = true;
            self.delta("\"role\":\"assistant\"", None, out);
            return Some(());
        }
        if self.reason.is_some() {
            ok(event == "metadata")?;
            self.usage = Some(usage(data.get("usage")?)?);
            return Some(());
        }
        if event == "messageStop" {
            ok(self.block.is_none() && self.index > 0)?;
            let reason = finish_reason(data.get("stopReason")?)?;
            ok(self.calls.is_empty() == (reason != "tool_calls"))?;
            self.reason = Some(reason);
            return Some(());
        }
        ok(data.get("contentBlockIndex")?.count()? == self.index.to_string())?;
        match event {
            "contentBlockStart" => {
                ok(data.has_exactly(&["contentBlockIndex", "start"]) && self.block.is_none())?;
                self.start(data.get("start")?, out)
            }
            "contentBlockDelta" => {
                ok(data.has_exactly(&["contentBlockIndex", "delta"]))?;
                self.content(data.get("delta")?, out)
            }
            "contentBlockStop" => {
                ok(data.has_exactly(&["contentBlockIndex"]))?;
                if self.block? == Block::Tool {
                    if self.arguments.is_empty() {
                        // Claude may end a call without arguments and send no input at all.
                        self.arguments(Text::plain("{}"), out);
                    } else {
                        parse(&self.arguments, Mode::Strict).ok()?.members()?;
                        self.arguments.clear();
                    }
                }
                self.block = None;
                self.index += 1;
                Some(())
            }
            _ => None,
        }
    }

    fn start(&mut self, start: &Node<'_>, out: &mut String) -> Option<()> {
        ok(start.has_exactly(&["toolUse"]))?;
        let call = start.get("toolUse")?;
        ok(call.has_exactly(&["name", "toolUseId"]))?;
        let name = call.get("name")?.text()?;
        ok(self.names.contains(&*name.decode()))?;
        let id = identifier(call.get("toolUseId")?)?;
        let index = self.calls.len();
        ok(self.calls.insert(id.clone().into_owned()))?;
        self.block = Some(Block::Tool);
        let mut delta = format!(
            "\"tool_calls\":[{{\"index\":{index},\"id\":\"{id}\",\"type\":\"function\",\"function\":{{\"name\":"
        );
        push_joined(&[name], &mut delta);
        delta.push_str(",\"arguments\":\"\"}}]");
        self.delta(&delta, None, out);
        Some(())
    }

    fn content(&mut self, delta: &Node<'_>, out: &mut String) -> Option<()> {
        if self.block == Some(Block::Tool) {
            ok(delta.has_exactly(&["toolUse"]))?;
            let part = delta.get("toolUse")?;
            ok(part.has_exactly(&["input"]))?;
            let fragment = part.get("input")?.text()?;
            self.arguments.push_str(&fragment.decode());
            self.arguments(fragment, out);
            return Some(());
        }
        // Text blocks begin with a delta and have no start event.
        ok(delta.has_exactly(&["text"]))?;
        let text = delta.get("text")?.text()?;
        self.block = Some(Block::Text);
        let mut content = String::from("\"content\":");
        push_joined(&[text], &mut content);
        self.delta(&content, None, out);
        Some(())
    }
}
