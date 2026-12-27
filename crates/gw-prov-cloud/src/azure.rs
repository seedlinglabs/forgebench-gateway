//! Azure OpenAI v1. The operator picks the resource and the deployment.

use crate::node::{Fault, Kind, Mode, Node, Text, escape, parse, parse_reply, quote};
use crate::reply::{completed, finish};
use crate::request::{Chat, is_alias, ok, open, with};
use crate::sse::{Events, Sse};
use crate::text::{hide, secrets};
use crate::tools::{clean, strip};
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, Body, BufferedReply, Destination, Family, GatewayError, Operation,
    Outbound, Outcome, Prepared, ReplyHead, ReplyReader, Secret, Splice, StreamStage, Target,
    Translator,
};
use gw_wire::observe::{Ending, Evidence, UsageObserver};
use gw_wire::sse::SseFrame;
use std::collections::HashSet;
use std::sync::Arc;

const FIELDS: [&str; 19] = [
    "model",
    "messages",
    "stream",
    "stream_options",
    "temperature",
    "top_p",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "presence_penalty",
    "frequency_penalty",
    "seed",
    "response_format",
    "user",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "store",
    "prompt_cache_key",
];

/// Chat for `azure/DEPLOYMENT`.
///
/// [`prepare`](Translator::prepare) builds the request for the target itself. Its replicas share
/// the deployment name, so only the address and the key differ: use [`replica`] for them.
#[derive(Clone, Copy, Debug, Default)]
pub struct AzureChat;

impl Translator for AzureChat {
    fn supports(&self, model: &str) -> bool {
        is_deployment(model)
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        let chat = open(req, target)?;
        let url = url(target)?;
        check_target(req, target, "Azure")?;
        let body = encode(&chat, &target.model).ok_or_else(|| {
            GatewayError::unsupported("Invalid or unsupported Azure chat request")
        })?;
        Ok(Prepared {
            out: Outbound { url, headers: headers(&chat), auth: AuthStyle::Bearer, body },
            call: chat.call(req, target)?,
            reply: Box::new(Reader::new(req, target, "Invalid Azure chat response")),
        })
    }

    fn chat_options(&self, _model: &str) -> &'static [&'static str] {
        &[
            "frequency_penalty",
            "max_completion_tokens",
            "max_tokens",
            "parallel_tool_calls",
            "presence_penalty",
            "prompt_cache_key",
            "response_format",
            "seed",
            "stop",
            "store",
            "stream",
            "stream_options",
            "temperature",
            "tool_choice",
            "tools",
            "top_p",
            "user",
        ]
    }
}

/// The same request for one of the target's replicas.
///
/// # Errors
/// If the replica isn't an Azure OpenAI resource with the same deployment name.
pub fn replica(
    out: &Outbound,
    target: &Target,
    replica: &Target,
) -> Result<Outbound, GatewayError> {
    if replica.model != target.model || replica.family != target.family {
        return Err(GatewayError::unsupported("Invalid Azure deployment"));
    }
    Ok(Outbound { url: url(replica)?, ..out.clone() })
}

fn url(target: &Target) -> Result<String, GatewayError> {
    match &target.destination {
        Destination::Azure { resource, .. } if is_resource(resource) => {
            // Host names ignore case, and connections are shared by host.
            let host = resource.to_ascii_lowercase();
            Ok(format!("https://{host}.openai.azure.com/openai/v1/chat/completions"))
        }
        _ => Err(GatewayError::unsupported("Invalid Azure resource name")),
    }
}

/// 2 to 63 letters, digits and dashes, with no dash at either end.
pub(crate) fn is_resource(name: &str) -> bool {
    (2..=63).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

pub(crate) fn is_deployment(name: &str) -> bool {
    name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// What only a wrong configuration can break.
pub(crate) fn check_target(
    req: &ApiRequest,
    target: &Target,
    service: &str,
) -> Result<(), GatewayError> {
    let refuse = |what: String| Err(GatewayError::unsupported(what));
    if !is_deployment(&target.model) {
        return refuse(format!("Invalid {service} deployment"));
    }
    let key = target.key.expose();
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return refuse(format!("Invalid {service} credential"));
    }
    if target.timeout.is_zero() {
        return refuse(format!("Invalid {service} timeout"));
    }
    if !is_alias(&req.alias) {
        return refuse(format!("Expected {service} model alias"));
    }
    Ok(())
}

pub(crate) fn headers(chat: &Chat<'_>) -> Vec<(&'static str, String)> {
    let accept = if chat.stream { "text/event-stream" } else { "application/json" };
    vec![("content-type", "application/json".into()), ("accept", accept.into())]
}

fn is_filled(node: Option<&Node<'_>>) -> bool {
    node.and_then(Node::text).is_some_and(|text| !text.is_blank())
}

fn is_text(node: Option<&Node<'_>>) -> bool {
    node.is_some_and(|node| node.text().is_some())
}

/// Not both limits, and each an integer above zero.
pub(crate) fn check_limits(body: &Node<'_>) -> Option<()> {
    let limits = (body.get("max_tokens"), body.get("max_completion_tokens"));
    ok(limits.0.is_none() || limits.1.is_none())?;
    ok(limits.0.or(limits.1).is_none_or(Node::is_positive))
}

fn encode(chat: &Chat<'_>, deployment: &str) -> Option<Body> {
    let body = &chat.body;
    ok(body.has_only(&FIELDS))?;
    let options = body.get("stream_options");
    if let Some(options) = options {
        ok(options.has_only(&["include_usage", "include_obfuscation"]))?;
        ok(options.members()?.iter().all(|(_, value)| value.as_bool().is_some()))?;
    }
    check_limits(body)?;
    let parallel = body.get("parallel_tool_calls");
    ok(parallel.is_none_or(|p| p.as_bool().is_some()))?;

    let messages: Vec<_> = chat.messages().iter().map(message).collect::<Option<_>>()?;
    let tools = body.get("tools");
    let choice = body.get("tool_choice");
    let names = tools.map_or(Some(HashSet::new()), tool_names)?;
    ok(!names.is_empty() || (choice.is_none() && parallel.is_none()))?;
    ok(choice.is_none_or(|choice| is_choice(choice, &names)))?;
    // Checks the patterns too, so it runs even if nothing has to change.
    let cleaned = tools.map_or(Some(None), clean)?;
    let tools = match (tools, cleaned) {
        (Some(_), Some(cleaned)) => Some(strip(&cleaned, "cache_control").unwrap_or(cleaned)),
        (Some(tools), None) => strip(tools, "cache_control"),
        (None, _) => None,
    };

    let rebuilt = messages.iter().any(Option::is_some) || tools.is_some();
    if !rebuilt && !chat.dropped && !chat.replayed && options.is_none() {
        return splice(chat, deployment, chat.stream.then_some("{\"include_usage\":true}"));
    }
    // Deployment names are opaque. No rule for a model is ever derived from one.
    let mut out = with(body, "model", Node::plain(deployment));
    if messages.iter().any(Option::is_some) {
        let old = chat.messages().iter();
        let list = old.zip(messages).map(|(old, new)| new.unwrap_or_else(|| old.clone()));
        out = with(&out, "messages", Node::array(list.collect()));
    }
    if let Some(tools) = tools {
        out = with(&out, "tools", tools);
    }
    let mut members = out.members()?.to_vec();
    members.retain(|(key, _)| !key.is("stream_options"));
    if chat.stream {
        // The gateway accounts for every stream, whatever the client asked for.
        let empty = Node::object(Vec::new());
        let yes = parse("true", Mode::Trusted).ok()?;
        let options = with(options.unwrap_or(&empty), "include_usage", yes);
        members.push((Text::plain("stream_options"), options));
    }
    Some(Body::Owned(written(&Node::object(members), chat.source().len())))
}

pub(crate) fn written(node: &Node<'_>, size: usize) -> Bytes {
    let mut out = String::with_capacity(size + 64);
    node.write(&mut out);
    out.into()
}

/// The client's text with another model and, for a stream, more options at its end.
pub(crate) fn splice(chat: &Chat<'_>, model: &str, options: Option<&'static str>) -> Option<Body> {
    let mut source = Splice::new(Bytes::copy_from_slice(chat.source().as_bytes()));
    let mut replace = |at: usize, len: usize, text: String| {
        source.replace(at..at + len, Bytes::from(text));
    };
    let old = chat.body.get("model")?;
    let mut name = String::new();
    quote(model, &mut name);
    replace(old.at, old.len(), name);
    if let Some(options) = options {
        match chat.body.get("stream_options") {
            Some(old) => replace(old.at, old.len(), options.into()),
            None => {
                let end = chat.source().rfind('}')?;
                replace(end, 0, format!(",\"stream_options\":{options}"));
            }
        }
    }
    source.is_valid().then_some(Body::Spliced(source))
}

/// Check one message and translate it. `Some(None)` if it goes out as it is.
fn message<'a>(message: &Node<'a>) -> Option<Option<Node<'a>>> {
    let role = message.get("role")?.text()?.decode();
    let assistant = role == "assistant";
    ok(assistant || matches!(&*role, "user" | "system" | "developer" | "tool"))?;
    let content = message.get("content");
    let calls = message.get("tool_calls");
    if !is_text(content) {
        ok(assistant && content.is_none_or(Node::is_null) && calls.is_some_and(Node::truthy))?;
    }
    ok(role != "tool" || is_filled(message.get("tool_call_id")))?;
    if let Some(calls) = calls {
        let calls = calls.items()?;
        ok(assistant && !calls.is_empty())?;
        for call in calls {
            let function = call.get("function")?;
            ok(call.get("type")?.is("function") && is_filled(call.get("id")))?;
            ok(is_text(function.get("name")) && is_text(function.get("arguments")))?;
        }
    }
    if role == "developer" {
        let members = vec![
            (Text::plain("role"), Node::plain("system")),
            (Text::plain("content"), content?.clone()),
        ];
        return Some(Some(Node::object(members)));
    }
    // Only an assistant's content may be null. It is then left out.
    let members = message.members()?;
    ok(members.iter().all(|(key, value)| !value.is_null() || (assistant && key.is("content"))))?;
    let kept = content.filter(|c| c.is_null()).map(|_| {
        Node::object(members.iter().filter(|(key, _)| !key.is("content")).cloned().collect())
    });
    let stripped = strip(kept.as_ref().unwrap_or(message), "cache_control");
    Some(stripped.or(kept))
}

fn tool_names(tools: &Node<'_>) -> Option<HashSet<String>> {
    let mut names = HashSet::new();
    for tool in tools.items()? {
        ok(tool.get("type")?.is("function"))?;
        let function = tool.get("function")?;
        let name = crate::bedrock::identifier(function.get("name")?)?;
        ok(function.get("parameters").is_none_or(|p| p.members().is_some()))?;
        ok(names.insert(name.into_owned()))?;
    }
    Some(names)
}

fn is_choice(choice: &Node<'_>, names: &HashSet<String>) -> bool {
    let named = || {
        ok(choice.has_exactly(&["type", "function"]) && choice.get("type")?.is("function"))?;
        let function = choice.get("function")?;
        ok(function.has_exactly(&["name"]))?;
        ok(names.contains(&*function.get("name")?.text()?.decode()))
    };
    ["auto", "none", "required"].iter().any(|word| choice.is(word)) || named().is_some()
}

/// Reads replies in the OpenAI format, for Azure OpenAI and Foundry.
pub(crate) struct Reader {
    alias: Arc<str>,
    family: Family,
    secrets: Vec<Secret>,
    /// For a body that isn't JSON.
    invalid: &'static str,
}

impl Reader {
    pub fn new(req: &ApiRequest, target: &Target, invalid: &'static str) -> Self {
        let secrets = secrets(target);
        Self { alias: req.alias.clone(), family: target.family, secrets, invalid }
    }
}

impl ReplyReader for Reader {
    fn buffered(
        self: Box<Self>,
        _head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let data = parse_reply(&body).map_err(|_| GatewayError::reply_rejected(self.invalid))?;
        let mut alias = String::new();
        escape(&self.alias, &mut alias);
        let reply = translate(&data, Text::escaped(&alias), &self.secrets, false)?;
        let mut out = String::with_capacity(body.len() + 64);
        reply.write(&mut out);
        let usage = reply.get("usage").filter(|usage| usage.members().is_some());
        finish(out, reply.odd, completed(self.family, usage))
    }

    fn stream(self: Box<Self>, _head: &ReplyHead) -> Box<dyn StreamStage> {
        let mut alias = String::new();
        escape(&self.alias, &mut alias);
        Box::new(Sse::new(AzureStream {
            observer: UsageObserver::new(Operation::Chat, self.family),
            reader: *self,
            alias,
            started: false,
            ended: false,
        }))
    }
}

fn shapeless() -> GatewayError {
    GatewayError::reply_rejected("Invalid Azure chat response")
}

/// Restore the alias, and show reasoning under the name that clients know.
fn translate<'a>(
    event: &Node<'a>,
    alias: Text<'a>,
    secrets: &[Secret],
    stream: bool,
) -> Result<Node<'a>, GatewayError> {
    if let Some(error) = event.get("error") {
        let (status, message) = provider_error(error);
        return Err(GatewayError::provider(status, hide(&message, secrets)));
    }
    let choices = event.get("choices").and_then(Node::items).ok_or_else(shapeless)?;
    if choices.is_empty() && !stream {
        return Err(shapeless());
    }
    let name = if stream { "delta" } else { "message" };
    let mut changed = false;
    let mut out = Vec::with_capacity(choices.len());
    for choice in choices {
        choice.members().ok_or_else(shapeless)?;
        let part = choice.get(name);
        // Azure can send filter results without a delta.
        let absent = stream && part.is_none_or(Node::is_null);
        if !absent && part.is_none_or(|part| part.members().is_none()) {
            return Err(shapeless());
        }
        let reasoning = part
            .filter(|part| !part.has("reasoning_content"))
            .and_then(|part| Some((part, part.get("reasoning")?.text()?)));
        out.push(match reasoning {
            None => choice.clone(),
            Some((part, text)) => {
                changed = true;
                with(choice, name, with(part, "reasoning_content", Node::string(text)))
            }
        });
    }
    let event = with(event, "model", Node::string(alias));
    Ok(if changed { with(&event, "choices", Node::array(out)) } else { event })
}

/// Status and message of an error inside a 2xx reply.
fn provider_error(error: &Node<'_>) -> (u16, String) {
    let mut message = String::new();
    if error.members().is_none() {
        error.python_str(false, &mut message);
        return (502, message);
    }
    let code = error.get("code").and_then(Node::count).and_then(|code| code.parse().ok());
    let status = code.filter(|code| (400..=599).contains(code)).unwrap_or(502);
    error.get("message").filter(|m| m.truthy()).unwrap_or(error).python_str(false, &mut message);
    (status, message)
}

/// A failure inside a stream: an `error` object and no `choices`.
fn error_event(message: &str, status: u16) -> String {
    let mut out = String::from("data: {\"error\":{\"message\":");
    quote(message, &mut out);
    out.push_str(&format!(",\"type\":null,\"param\":null,\"code\":\"{status}\"}}}}\n\n"));
    out
}

/// Why an event can't be passed on.
enum Unusable {
    /// The client gets this error. If the stream has begun, as an event.
    Reported(GatewayError),
    /// The stream breaks off.
    Broken,
}

struct AzureStream {
    reader: Reader,
    /// Escaped for JSON.
    alias: String,
    observer: Option<UsageObserver>,
    started: bool,
    /// The terminator or an error was passed on. Anything later is ignored.
    ended: bool,
}

impl AzureStream {
    fn send(&mut self, text: &str, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        out.extend_from_slice(text.as_bytes());
        self.observer.as_mut().map_or(Ok(()), |observer| observer.feed(text.as_bytes()))
    }

    fn translated(&self, data: &[u8]) -> Result<String, Unusable> {
        let text = String::from_utf8_lossy(data);
        let event = match parse(&text, Mode::Lenient) {
            Ok(event) if event.members().is_some() => event,
            Err(Fault::Depth) => return Err(Unusable::Broken),
            _ => return Err(Unusable::Reported(shapeless())),
        };
        let mut event = translate(&event, Text::escaped(&self.alias), &self.reader.secrets, true)
            .map_err(Unusable::Reported)?;
        if event.get("usage").is_some_and(Node::is_null)
            && let Kind::Obj(members) = &mut event.kind
        {
            // `event` was built above, so it is written from its members.
            members.retain(|(key, _)| !key.is("usage"));
        }
        if event.odd {
            return Err(Unusable::Broken);
        }
        let mut out = String::with_capacity(data.len() + 64);
        out.push_str("data: ");
        event.write(&mut out);
        if text.contains(['\n', '\r']) {
            // Copied line ends would split the event. In JSON they are only ever between tokens.
            out.retain(|c| c != '\n' && c != '\r');
        }
        out.push_str("\n\n");
        Ok(out)
    }
}

impl Events for AzureStream {
    fn event(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let Some(data) = frame.data().filter(|_| !self.ended) else { return Ok(()) };
        if *data == *b"[DONE]" {
            self.ended = true;
            return self.send("data: [DONE]\n\n", out);
        }
        match self.translated(&data) {
            Ok(text) => {
                self.started = true;
                self.send(&text, out)
            }
            Err(Unusable::Reported(error)) if self.started => {
                self.ended = true;
                self.send(&error_event(&error.message, error.http_status()), out)
            }
            // Before the first event, another provider can still answer.
            Err(Unusable::Reported(error)) => Err(error),
            Err(Unusable::Broken) => Err(GatewayError::reply_rejected("Invalid Azure stream")),
        }
    }

    fn end(&mut self, _out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if !self.ended {
            return Err(GatewayError::reply_rejected("Incomplete Azure stream"));
        }
        let observer = self.observer.take();
        let seen = observer.map(|o| o.end(Ending::Clean(Evidence::default())));
        Ok(seen.map_or(crate::reply::UNPROVEN, |seen| seen.outcome(Some(200))))
    }

    fn broken(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        let detail = hide(&error.message, &self.reader.secrets);
        let message = format!("provider stream for {} broke: {detail}", self.reader.alias);
        out.extend_from_slice(error_event(&message, 500).as_bytes());
    }
}
