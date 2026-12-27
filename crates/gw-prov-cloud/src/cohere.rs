//! Cohere v2 Chat. Text only. The field names follow LiteLLM 1.105.1.

use crate::bedrock::stop_list;
use crate::foundry::{TEXT_OPTIONS, check_stream_options, is_plain_text};
use crate::node::{Mode, Node, Text, parse, parse_reply, quote, sum};
use crate::reply::{UNPROVEN, completed, finish, now, push_joined, reported_error};
use crate::request::{Chat, ok, open};
use crate::sse::{Events, Sse};
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, Body, BufferedReply, Family, GatewayError, Outbound, Outcome, Prepared,
    ReplyHead, ReplyReader, StreamStage, Target, Translator,
};
use gw_wire::sse::SseFrame;
use std::sync::Arc;

const URL: &str = "https://api.cohere.com/v2/chat";
const FIELDS: [&str; 13] = [
    "temperature",
    "top_p",
    "frequency_penalty",
    "presence_penalty",
    "model",
    "messages",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "seed",
    "n",
];

/// Chat for `cohere/MODEL`.
#[derive(Clone, Copy, Debug, Default)]
pub struct CohereChat;

impl Translator for CohereChat {
    fn supports(&self, model: &str) -> bool {
        crate::is_model_id(model)
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let chat = open(req, target)?;
        let refuse = |what: &str| Err(GatewayError::unsupported(what));
        let model = target.model.as_str();
        if !model.starts_with(|c: char| c.is_ascii_alphanumeric())
            || !model.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
        {
            return refuse("Invalid Cohere model ID");
        }
        let key = target.key.expose();
        if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
            return refuse("Invalid Cohere credential");
        }
        if Text::plain(&req.alias).is_blank() {
            return refuse("Expected Cohere model alias");
        }
        let Some(body) = encode(&chat, model) else {
            return refuse("Invalid or unsupported Cohere chat request");
        };
        Ok(Prepared {
            out: Outbound {
                url: URL.into(),
                headers: crate::azure::headers(&chat),
                auth: AuthStyle::Bearer,
                body: Body::Owned(body.into()),
            },
            call: chat.call(req, target)?,
            reply: Box::new(Reader { alias: req.alias.clone(), family: target.family }),
        })
    }

    fn chat_options(&self, _model: &str) -> &'static [&'static str] {
        TEXT_OPTIONS
    }
}

fn encode(chat: &Chat<'_>, model: &str) -> Option<String> {
    let body = &chat.body;
    ok(body.has_only(&FIELDS) && is_plain_text(chat.messages()))?;
    ok(body.get("n").is_none_or(|n| n.count() == Some("1")))?;
    check_stream_options(chat)?;
    let mut out = String::with_capacity(chat.source().len() + 64);
    out.push_str("{\"model\":");
    quote(model, &mut out);
    out.push_str(",\"messages\":");
    body.get("messages")?.write(&mut out);
    out.push_str(if chat.stream { ",\"stream\":true" } else { ",\"stream\":false" });
    let mut push = |name: &str, value: &Node<'_>| {
        out.push(',');
        quote(name, &mut out);
        out.push(':');
        value.write(&mut out);
    };
    // Python takes these four from a set, so their order changes from process to process.
    for (source, target) in [
        ("temperature", "temperature"),
        ("top_p", "p"),
        ("frequency_penalty", "frequency_penalty"),
        ("presence_penalty", "presence_penalty"),
    ] {
        if let Some(value) = body.get(source) {
            value.number()?;
            push(target, value);
        }
    }
    crate::azure::check_limits(body)?;
    if let Some(limit) = body.get("max_tokens").or_else(|| body.get("max_completion_tokens")) {
        push("max_tokens", limit);
    }
    if let Some(seed) = body.get("seed") {
        ok(seed.is_int())?;
        push("seed", seed);
    }
    if let Some(stop) = body.get("stop") {
        push("stop_sequences", &stop_list(stop, 5)?);
    }
    out.push('}');
    Some(out)
}

/// Finish reason and usage.
fn ending(data: &Node<'_>) -> Option<(&'static str, String)> {
    let tokens = data.get("usage")?.get("tokens")?;
    let (input, output) =
        (tokens.get("input_tokens")?.count()?, tokens.get("output_tokens")?.count()?);
    let reason = match &*data.get("finish_reason")?.text()?.decode() {
        "COMPLETE" | "STOP_SEQUENCE" => "stop",
        "MAX_TOKENS" => "length",
        _ => return None,
    };
    let total = sum(input, output);
    let usage = format!(
        "{{\"prompt_tokens\":{input},\"completion_tokens\":{output},\"total_tokens\":{total}}}"
    );
    Some((reason, usage))
}

fn part_text<'a>(part: &Node<'a>) -> Option<Text<'a>> {
    ok(part.get("type").is_none_or(|kind| kind.is("text")))?;
    part.get("text")?.text()
}

/// Nothing but text: an answer with more in it can't be passed on whole.
fn check_message(message: &Node<'_>) -> Option<()> {
    message.members()?;
    ok(message.get("role").is_none_or(|role| role.is("assistant")))?;
    let extra = ["tool_calls", "tool_plan", "citations", "thinking"];
    ok(!extra.iter().any(|name| message.get(name).is_some_and(Node::truthy)))
}

/// `"id":...,"model":...,"created":...`
fn metadata(data: &Node<'_>, alias: &str) -> Option<(String, bool)> {
    let id = data.get("id")?.text()?;
    ok(!id.is_empty())?;
    let mut out = String::from("\"id\":");
    push_joined(&[id], &mut out);
    out.push_str(",\"model\":");
    quote(alias, &mut out);
    out.push_str(&format!(",\"created\":{}", now()));
    Some((out, id.lone()))
}

struct Reader {
    alias: Arc<str>,
    family: Family,
}

impl ReplyReader for Reader {
    fn buffered(
        self: Box<Self>,
        _head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        const INVALID: &str = "Invalid Cohere response";
        let rejected = || GatewayError::reply_rejected(INVALID);
        let data = parse_reply(&body).map_err(|_| rejected())?;
        reported_error(&data, INVALID)?;
        let (out, usage, odd) = self.decode(&data).ok_or_else(rejected)?;
        let usage = parse(&usage, Mode::Trusted).ok();
        finish(out, odd, completed(self.family, usage.as_ref()))
    }

    fn stream(self: Box<Self>, _head: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(Sse::new(CohereStream {
            alias: self.alias,
            meta: None,
            ended: false,
            has_text: false,
        }))
    }
}

impl Reader {
    fn decode(&self, data: &Node<'_>) -> Option<(String, String, bool)> {
        let message = data.get("message")?;
        check_message(message)?;
        let parts = message.get("content")?.items()?;
        ok(!data.has("error") && !parts.is_empty())?;
        let texts: Vec<_> = parts.iter().map(part_text).collect::<Option<_>>()?;
        let (reason, usage) = ending(data)?;
        let (meta, odd) = metadata(data, &self.alias)?;
        let mut out = format!(
            "{{{meta},\"object\":\"chat.completion\",\"usage\":{usage},\"choices\":[{{\"index\":0,\"finish_reason\":\"{reason}\",\"message\":{{\"role\":\"assistant\",\"content\":"
        );
        push_joined(&texts, &mut out);
        out.push_str("}}]}");
        Some((out, usage, odd || texts.iter().any(|text| text.lone())))
    }
}

struct CohereStream {
    alias: Arc<str>,
    /// Set by the first event. Every event of the client begins with it.
    meta: Option<String>,
    ended: bool,
    has_text: bool,
}

impl CohereStream {
    fn chunk(&self, choices: &str, extra: &str) -> Option<String> {
        let meta = self.meta.as_deref()?;
        Some(format!(
            "data: {{{meta},\"object\":\"chat.completion.chunk\",\"choices\":[{choices}]{extra}}}\n\n"
        ))
    }

    fn delta(&self, delta: &str) -> Option<String> {
        self.chunk(&format!("{{\"index\":0,\"delta\":{{{delta}}},\"finish_reason\":null}}"), "")
    }

    fn translate(&mut self, data: &Node<'_>) -> Option<String> {
        ok(!data.members()?.is_empty() && !self.ended && !data.has("error"))?;
        let kind = data.get("type")?.text()?.decode();
        let nothing = Some(String::new());
        if self.meta.is_none() {
            ok(kind == "message-start")?;
            let (meta, _) = metadata(data, &self.alias)?;
            if let Some(delta) = data.get("delta") {
                delta.members()?;
                delta.get("message").map_or(Some(()), check_message)?;
            }
            self.meta = Some(meta);
            return self.delta("\"role\":\"assistant\"");
        }
        match &*kind {
            "content-start" | "content-delta" => {
                let message = data.get("delta")?.get("message")?;
                check_message(message)?;
                let part = message.get("content")?;
                if kind == "content-start"
                    && part.get("type").is_some_and(|kind| kind.is("text"))
                    && !part.has("text")
                {
                    return nothing;
                }
                let text = part_text(part)?;
                if text.is_empty() {
                    return nothing;
                }
                self.has_text = true;
                let mut delta = String::from("\"content\":");
                push_joined(&[text], &mut delta);
                self.delta(&delta)
            }
            "content-end" => nothing,
            "message-end" if self.has_text => {
                let (reason, usage) = ending(data.get("delta")?)?;
                self.ended = true;
                let last = format!("{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"{reason}\"}}");
                Some(self.chunk(&last, "")? + &self.chunk("", &format!(",\"usage\":{usage}"))?)
            }
            _ => None,
        }
    }
}

impl Events for CohereStream {
    fn event(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        const INVALID: &str = "Invalid Cohere stream";
        let rejected = || GatewayError::reply_rejected(INVALID);
        let Some(data) = frame.data() else {
            // Comments and empty lines are fine. Other fields need data.
            let lines = frame.raw.split(|b| matches!(b, b'\n' | b'\r'));
            let quiet = lines.into_iter().all(|line| line.first().is_none_or(|c| *c == b':'));
            return if quiet { Ok(()) } else { Err(rejected()) };
        };
        let text = String::from_utf8_lossy(&data);
        let data = parse(&text, Mode::Lenient).map_err(|_| rejected())?;
        reported_error(&data, INVALID)?;
        let text = self.translate(&data).ok_or_else(rejected)?;
        out.extend_from_slice(text.as_bytes());
        Ok(())
    }

    fn end(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if !self.ended {
            return Err(GatewayError::reply_rejected("Incomplete Cohere stream"));
        }
        out.extend_from_slice(b"data: [DONE]\n\n");
        Ok(UNPROVEN)
    }
}
