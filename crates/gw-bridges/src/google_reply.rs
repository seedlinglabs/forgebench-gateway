//! Chat replies as Google `GenerateContent` replies. Python's `gemini_formats.py` and
//! `providers/gemini/routes.py`.
//!
//! Like Python, it skips what it doesn't know in a reply instead of refusing it.

use crate::errors::NOT_CONVERTED;
use crate::google::new_call_id;
use crate::stage::{Broken, Convert, frames};
use crate::tree::{Bad, Mode, Node, Raw, Writer, is_int, python_str};
use gw_types::GatewayError;
use std::collections::BTreeMap;

/// Python would fail too, or would write JSON that isn't valid.
#[derive(Debug)]
struct Unusable;

type Res<T> = Result<T, Unusable>;

/// A folded signature: `ID__thought__SIGNATURE`.
const ID_SEPARATOR: &str = "__thought__";

fn finish_reason(reason: &Node<'_>) -> &'static str {
    if reason.is("length") {
        "MAX_TOKENS"
    } else if reason.is("content_filter") {
        "SAFETY"
    } else {
        "STOP"
    }
}

/// A counter: 0 for anything but a number, and never negative.
fn count(node: &Node<'_>) -> Res<u128> {
    let Node::Num(text) = node else { return Ok(0) };
    if is_int(text) {
        return if text.starts_with('-') { Ok(0) } else { text.parse().map_err(|_| Unusable) };
    }
    let value: f64 = text.parse().map_err(|_| Unusable)?;
    if value.is_finite() && value < 0.0 {
        return Ok(0);
    }
    // 2^128
    if value.is_nan() || value.abs() >= 340_282_366_920_938_463_463_374_607_431_768_211_456.0 {
        return Err(Unusable);
    }
    Ok(value as u128)
}

#[derive(Debug)]
struct Usage {
    prompt: u128,
    candidates: u128,
    total: u128,
    thoughts: u128,
    cached: u128,
}

impl Usage {
    /// Google counts thinking apart from the answer. Chat includes it in the completion.
    fn read(usage: &Node<'_>) -> Res<Option<Self>> {
        if usage.members().is_none_or(<[_]>::is_empty) {
            return Ok(None);
        }
        let prompt = count(usage.at("prompt_tokens"))?;
        let completion = count(usage.at("completion_tokens"))?;
        let thoughts = count(usage.at("completion_tokens_details").at("reasoning_tokens"))?;
        let cached = count(usage.at("prompt_tokens_details").at("cached_tokens"))?;
        let total = match count(usage.at("total_tokens"))? {
            0 => prompt.checked_add(completion).ok_or(Unusable)?,
            total => total,
        };
        let candidates = completion.saturating_sub(thoughts);
        Ok(Some(Self { prompt, candidates, total, thoughts, cached }))
    }

    fn write(&self, out: &mut Writer) {
        out.fixed(r#", "usageMetadata": {"promptTokenCount": "#);
        out.count(self.prompt);
        out.fixed(r#", "candidatesTokenCount": "#);
        out.count(self.candidates);
        out.fixed(r#", "totalTokenCount": "#);
        out.count(self.total);
        if self.thoughts > 0 {
            out.fixed(r#", "thoughtsTokenCount": "#);
            out.count(self.thoughts);
        }
        if self.cached > 0 {
            out.fixed(r#", "cachedContentTokenCount": "#);
            out.count(self.cached);
        }
        out.out.push('}');
    }
}

fn nonempty(parts: &[Raw<'_>]) -> bool {
    parts.iter().any(|part| !part.inner.is_empty())
}

/// The strings called `name` in a list of objects.
fn strings<'a>(list: &Node<'a>, name: &str) -> Vec<Raw<'a>> {
    list.items().unwrap_or_default().iter().filter_map(|item| item.at(name).raw()).collect()
}

fn text_of<'a>(content: &Node<'a>) -> Vec<Raw<'a>> {
    content.raw().map_or_else(|| strings(content, "text"), |raw| vec![raw])
}

fn thought_text<'a>(source: &Node<'a>) -> Vec<Raw<'a>> {
    match source.at("reasoning_content").raw() {
        Some(raw) if !raw.inner.is_empty() => vec![raw],
        _ => strings(source.at("thinking_blocks"), "thinking"),
    }
}

fn signature_in(source: &Node<'_>) -> Res<Option<String>> {
    let signature = source.at("provider_specific_fields").at("thought_signature").raw();
    let Some(raw) = signature.filter(|raw| !raw.inner.is_empty()) else { return Ok(None) };
    raw.text().map(|text| Some(text.into_owned())).ok_or(Unusable)
}

/// Python's `str(value)` if the value is true.
fn some_str(node: &Node<'_>) -> Res<Option<String>> {
    if node.truthy() { python_str(node).map(Some).ok_or(Unusable) } else { Ok(None) }
}

/// What is known of one tool call.
#[derive(Default, Debug)]
struct Call {
    id: Option<String>,
    name: Option<String>,
    signature: Option<String>,
    /// The inside of a JSON string. Joined before it is decoded, because a fragment can end
    /// between the two halves of a surrogate pair.
    arguments: String,
}

impl Call {
    /// Take over what a call or a fragment of one says.
    fn update(&mut self, call: &Node<'_>) -> Res<()> {
        let function = call.at("function");
        let mut signature = match signature_in(call)? {
            None => signature_in(function)?,
            found => found,
        };
        let mut id = some_str(call.at("id"))?;
        if call.at("id").raw().is_some()
            && let Some((clean, folded)) = id.as_deref().and_then(|id| id.split_once(ID_SEPARATOR))
        {
            signature = signature.or_else(|| (!folded.is_empty()).then(|| folded.to_owned()));
            id = (!clean.is_empty()).then(|| clean.to_owned());
        }
        self.id = id.or(self.id.take());
        self.signature = signature.or(self.signature.take());
        self.name = some_str(function.at("name"))?.or(self.name.take());
        if let Some(raw) = function.at("arguments").raw() {
            self.arguments.push_str(raw.inner);
        }
        Ok(())
    }

    /// `object` replaces the text if the provider sent decoded arguments.
    fn write(&self, object: Option<&Node<'_>>, out: &mut Writer) -> Res<()> {
        out.fixed(r#"{"functionCall": {"id": "#);
        match &self.id {
            Some(id) => out.text(id),
            None => out.text(&new_call_id()),
        }
        out.fixed(r#", "name": "#);
        out.text(self.name.as_deref().unwrap_or_default());
        out.fixed(r#", "args": "#);
        if let Some(object) = object {
            out.node(object);
        } else {
            let raw = Raw { inner: &self.arguments, escaped: self.arguments.contains('\\') };
            let text = raw.text().ok_or(Unusable)?;
            match Node::parse(&text, Mode::Python) {
                Ok(args @ Node::Obj(..)) => out.node(&args),
                Ok(_) | Err(Bad::Syntax) => out.out.push_str("{}"),
                Err(Bad::Unusable) => return Err(Unusable),
            }
        }
        out.out.push('}');
        if let Some(signature) = &self.signature {
            out.fixed(r#", "thoughtSignature": "#);
            out.text(signature);
        }
        out.out.push('}');
        Ok(())
    }
}

const HEAD: &str = r#"{"candidates": [{"content": {"role": "model", "parts": ["#;

/// `usage` is for buffered replies, which put it before the model.
fn tail(finish: Option<&str>, usage: Option<&Usage>, alias: &str, out: &mut Writer) {
    out.out.push_str("]}");
    if let Some(finish) = finish {
        out.fixed(r#", "finishReason": "#);
        out.text(finish);
    }
    out.fixed(r#", "index": 0}]"#);
    if let Some(usage) = usage {
        usage.write(out);
    }
    out.fixed(r#", "modelVersion": "#);
    out.text(alias);
}

fn first<'n, 'a>(choices: &'n Node<'a>) -> Option<&'n Node<'a>> {
    choices.items()?.first().filter(|choice| choice.members().is_some())
}

fn from_chat(body: &Node<'_>, alias: &str) -> Res<String> {
    if body.members().is_none() {
        return Err(Unusable);
    }
    let empty = Node::Null;
    let choice = first(body.at("choices")).unwrap_or(&empty);
    let message = choice.at("message");
    let mut out = Writer::new(false);
    out.fixed(HEAD);
    let mut parts = 0;
    let mut separate = |out: &mut Writer| {
        out.fixed(if parts > 0 { ", " } else { "" });
        parts += 1;
    };
    let thought = thought_text(message);
    if nonempty(&thought) {
        separate(&mut out);
        out.fixed(r#"{"text": "#);
        out.joined(thought);
        out.fixed(r#", "thought": true}"#);
    }
    let text = text_of(message.at("content"));
    let calls = message.at("tool_calls").items().unwrap_or_default();
    if nonempty(&text) || calls.is_empty() {
        separate(&mut out);
        let signature = if nonempty(&text) { signature_in(message)? } else { None };
        out.fixed(r#"{"text": "#);
        out.joined(text);
        if let Some(signature) = signature {
            out.fixed(r#", "thoughtSignature": "#);
            out.text(&signature);
        }
        out.out.push('}');
    }
    for item in calls {
        separate(&mut out);
        let mut call = Call::default();
        call.update(item)?;
        let arguments = item.at("function").at("arguments");
        call.write(arguments.members().map(|_| arguments), &mut out)?;
    }
    let usage = Usage::read(body.at("usage"))?;
    let finish = finish_reason(choice.at("finish_reason"));
    tail(Some(finish), usage.as_ref(), alias, &mut out);
    if let Some(id) = some_str(body.at("id"))? {
        out.fixed(r#", "responseId": "#);
        out.text(&id);
    }
    out.out.push('}');
    if out.failed { Err(Unusable) } else { Ok(out.out) }
}

/// The `GenerateContent` body for a complete Chat reply. The provider already answered, so an
/// error here must not lead to another send.
pub fn chat_to_google(body: &[u8], alias: &str) -> Result<String, GatewayError> {
    let text = String::from_utf8_lossy(body);
    let node = Node::parse(&text, Mode::Python).map_err(|_| Unusable);
    node.and_then(|node| from_chat(&node, alias))
        .map_err(|Unusable| GatewayError::reply_rejected(NOT_CONVERTED))
}

/// Turns a Chat event stream into `streamGenerateContent` events.
///
/// Text passes straight through. Tool calls leave when they are complete, because Google has no
/// partial calls. The finish waits for the end of the provider's stream, so that one last event
/// carries the reason and the usage, and only after the call was settled.
#[derive(Debug)]
pub struct GoogleStream {
    frames: gw_wire::sse::SseEvents,
    alias: String,
    response_id: Option<String>,
    calls: BTreeMap<u128, Call>,
    finish: Option<&'static str>,
    usage: Option<Usage>,
    /// The provider sent `[DONE]`.
    done: bool,
    /// The last event, held back.
    last: Option<String>,
}

impl GoogleStream {
    /// `alias` is the model name the client used.
    pub fn new(alias: &str) -> Self {
        Self {
            frames: gw_wire::sse::SseEvents::new(),
            alias: alias.to_owned(),
            response_id: None,
            calls: BTreeMap::new(),
            finish: None,
            usage: None,
            done: false,
            last: None,
        }
    }

    fn end_event(&self, finish: Option<&str>, usage: Option<&Usage>, out: &mut Writer) {
        tail(finish, None, &self.alias, out);
        if let Some(id) = &self.response_id {
            out.fixed(r#", "responseId": "#);
            out.text(id);
        }
        if let Some(usage) = usage {
            usage.write(out);
        }
        out.out.push_str("}\r\n\r\n");
    }

    fn text(&self, parts: Vec<Raw<'_>>, end: &'static str, out: &mut Writer) {
        if nonempty(&parts) {
            out.out.push_str("data: ");
            out.fixed(HEAD);
            out.fixed(r#"{"text": "#);
            out.joined(parts);
            out.fixed(end);
            self.end_event(None, None, out);
        }
    }

    fn hold_last(&mut self) {
        if let Some(finish) = self.finish.take() {
            let mut out = Writer::new(true);
            out.out.push_str("data: ");
            out.fixed(HEAD);
            out.fixed(r#"{"text": ""}"#);
            self.end_event(Some(finish), self.usage.as_ref(), &mut out);
            self.last = Some(out.out);
        }
    }

    /// One Chat event. After an error nothing of it may be sent.
    fn chunk(&mut self, event: &Node<'_>, out: &mut Writer) -> Res<()> {
        if self.last.is_some() {
            return Ok(());
        }
        if self.response_id.is_none() {
            self.response_id = some_str(event.at("id"))?;
        }
        let usage = Usage::read(event.at("usage"))?;
        let reported = usage.is_some();
        self.usage = usage.or(self.usage.take());
        if let Some(choice) = first(event.at("choices")) {
            let delta = choice.at("delta");
            self.text(thought_text(delta), r#", "thought": true}"#, out);
            self.text(text_of(delta.at("content")), "}", out);
            match delta.at("tool_calls") {
                Node::Arr(parts, _) => {
                    for part in parts.iter().filter(|part| part.members().is_some()) {
                        self.calls.entry(count(part.at("index"))?).or_default().update(part)?;
                    }
                }
                Node::Num(_) | Node::Bool(true) if delta.at("tool_calls").truthy() => {
                    return Err(Unusable);
                }
                _ => {}
            }
            let finish = choice.at("finish_reason");
            if finish.truthy() {
                let calls = std::mem::take(&mut self.calls);
                if !calls.is_empty() {
                    out.out.push_str("data: ");
                    out.fixed(HEAD);
                    for (i, call) in calls.values().enumerate() {
                        out.fixed(if i > 0 { ", " } else { "" });
                        call.write(None, out)?;
                    }
                    self.end_event(None, None, out);
                }
                self.finish = Some(finish_reason(finish));
            }
        }
        if reported {
            self.hold_last();
        }
        if out.failed { Err(Unusable) } else { Ok(()) }
    }

    fn event(&mut self, data: &[u8], out: &mut Writer) -> Result<(), Broken> {
        if self.done {
            return Err(Broken::Now);
        }
        if data == b"[DONE]" {
            self.done = true;
            return Ok(());
        }
        let text = String::from_utf8_lossy(data);
        let event = Node::parse(&text, Mode::Python).map_err(|_| Broken::Now)?;
        if event.members().is_none_or(<[_]>::is_empty) || event.get("error").is_some() {
            return Err(Broken::Now);
        }
        let mark = out.out.len();
        self.chunk(&event, out).map_err(|Unusable| {
            out.out.truncate(mark);
            Broken::ReadTail
        })
    }
}

impl Convert for GoogleStream {
    fn feed(&mut self, chunk: &[u8], out: &mut String) -> Result<(), Broken> {
        let mut writer = Writer::new(true);
        writer.out = std::mem::take(out);
        let mut events = std::mem::take(&mut self.frames);
        let result = frames(&mut events, chunk, |data| self.event(data, &mut writer));
        self.frames = events;
        *out = writer.out;
        result
    }

    fn finish(&mut self, out: &mut String) -> Result<(), Broken> {
        if !self.done || self.frames.finish().is_some() {
            return Err(Broken::Now);
        }
        self.hold_last();
        out.push_str(&self.last.take().ok_or(Broken::Now)?);
        Ok(())
    }

    fn failure(&mut self, out: &mut String) {
        out.push_str(concat!(
            r#"data: {"error": {"code": 502, "message": "Upstream stream failed", "#,
            r#""status": "UNAVAILABLE"}}"#,
            "\r\n\r\n"
        ));
    }

    fn buffered(&self, body: &[u8]) -> Result<String, GatewayError> {
        chat_to_google(body, &self.alias)
    }
}
