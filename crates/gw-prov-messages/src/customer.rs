//! Text-only Messages at an operator's own compatible server.
//!
//! The server isn't trusted to report honestly or to keep the key to itself. So both directions
//! follow a closed list: anything not named here is refused, and the final counters are held
//! back until the stream has ended properly.

use crate::json::{Node, blank, client, compact, quoted, strict};
use crate::native::{Usage, validate, with_model};
use crate::sizing::Scan;
use crate::unprintable::printable;
use crate::{headers, sizing};
use bytes::Bytes;
use gw_types::{
    ApiRequest, AuthStyle, BufferedReply, Destination, Family, GatewayError, Operation, Outbound,
    Outcome, Prepared, ReplyHead, ReplyReader, Secret, StreamStage, Target, Translator, Value,
};
use gw_wire::observe::{Ending, Evidence, buffered};
use gw_wire::sse::{SseEvents, SseFrame};

pub(crate) const FAMILY: Family = Family("anthropic_compatible");
const REQUEST: [&str; 9] = [
    "model",
    "messages",
    "system",
    "max_tokens",
    "stream",
    "stop_sequences",
    "temperature",
    "top_p",
    "top_k",
];
const MESSAGE: [&str; 8] =
    ["type", "id", "model", "role", "content", "stop_reason", "stop_sequence", "usage"];
const REASONS: [&str; 5] =
    ["end_turn", "max_tokens", "stop_sequence", "refusal", "model_context_window_exceeded"];
/// The largest count that every client reads.
const MAX: u64 = i32::MAX as u64;

const INCOMPLETE: &str = "Incomplete customer Messages stream";
/// After the first byte the SDK needs the failure in the stream. It names no detail.
const FAILED_EVENT: &[u8] =
    b"event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"api_error\",\
    \"message\":\"Incomplete customer Messages stream\"}}\n\n";

/// `anthropic_compatible` Messages.
#[derive(Clone, Copy, Debug)]
pub struct CustomerMessages;

/// True for a value that breaks no rule. `None` marks a broken one.
type Valid = Option<()>;

fn require(valid: bool) -> Valid {
    valid.then_some(())
}

/// A string with something in it besides space.
fn has_text(node: &Node<'_>) -> bool {
    // Nearly every text says so with its first character. Don't decode the rest.
    let plain = |b: &u8| b.is_ascii_graphic() && *b != b'\\';
    node.is_text()
        && (node.inner().first().is_some_and(plain)
            || node.string().is_some_and(|text| !blank(&text)))
}

/// A text, or a list of plain text blocks.
fn inline(content: &Node<'_>) -> bool {
    match content.array() {
        Some(parts) => {
            !parts.is_empty()
                && parts.iter().all(|part| {
                    part.exactly(&["type", "text"])
                        && part.get("type").is_some_and(|kind| kind.is("text"))
                        && part.get("text").is_some_and(has_text)
                })
        }
        None => has_text(content),
    }
}

/// The host and the client's output limit.
fn check_request(req: &ApiRequest, target: &Target) -> Option<(String, u64)> {
    let key = target.key.expose();
    require(target.replicas.is_empty() && CustomerMessages.supports(&target.model))?;
    require(!key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()))?;
    require(!target.timeout.is_zero())?;
    let Destination::Customer { host } = &target.destination else { return None };
    require(valid_host(host))?;

    let body = client(&req.text)?;
    require(body.only(&REQUEST))?;
    let model = body.get("model")?.string()?;
    require(!blank(&model) && model.chars().all(printable))?;
    let turns = body.get("messages")?.array()?;
    require(
        !turns.is_empty()
            && turns.iter().all(|turn| {
                turn.exactly(&["role", "content"])
                    && turn.get("role").is_some_and(|r| r.is("user") || r.is("assistant"))
                    && turn.get("content").is_some_and(inline)
            }),
    )?;
    require(body.get("system").is_none_or(inline))?;
    if let Some(stops) = body.get("stop_sequences") {
        require(stops.array()?.iter().all(|stop| stop.is_text() && stop.truthy()))?;
    }
    let limited = |node: &Node<'_>| node.count().filter(|n| (1..=MAX).contains(n));
    let limit = limited(body.get("max_tokens")?)?;
    require(body.get("top_k").is_none_or(|k| limited(k).is_some()))?;
    for name in ["temperature", "top_p"] {
        let share = |node: &Node<'_>| node.number().is_some_and(|x| (0.0..=1.0).contains(&x));
        require(body.get(name).is_none_or(share))?;
    }
    Some((host.to_ascii_lowercase(), limit))
}

/// A DNS name with at least two labels. The last one starts with a letter.
fn valid_host(host: &str) -> bool {
    let label = |label: &str| {
        let ends = |b: Option<&u8>| b.is_some_and(u8::is_ascii_alphanumeric);
        let bytes = label.as_bytes();
        bytes.len() <= 63
            && ends(bytes.first())
            && ends(bytes.last())
            && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    };
    let last = host.rsplit('.').next().unwrap_or_default();
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(label)
        && last.len() > 1
        && last.starts_with(|c: char| c.is_ascii_alphabetic())
}

impl Translator for CustomerMessages {
    fn supports(&self, model: &str) -> bool {
        !model.is_empty()
            && model == model.trim_matches(crate::json::is_space)
            && model.chars().all(printable)
    }

    /// Python also hides the customer's host and model.
    fn secrets(&self, target: &Target) -> Vec<Secret> {
        let mut all = vec![target.key.clone(), Secret::new(&target.model)];
        if let Destination::Customer { host } = &target.destination {
            all.push(Secret::new(&host.to_ascii_lowercase()));
        }
        all
    }

    fn prepare(&self, req: &ApiRequest, target: &Target) -> Result<Prepared, GatewayError> {
        if req.op != Operation::Messages {
            return Err(GatewayError::unsupported("Unsupported provider operation"));
        }
        // The pipeline checks this earlier. Never drop a beta if it didn't.
        headers::require_customer_messages(&req.headers, false)?;
        let scan = Scan::customer(req);
        validate(req, &scan)?;
        let (host, limit) = check_request(req, target)
            .ok_or_else(|| GatewayError::unsupported("Unsupported customer Messages request"))?;
        Ok(Prepared {
            out: Outbound {
                url: format!("https://{host}/v1/messages"),
                headers: headers::plain(),
                auth: AuthStyle::XApiKey,
                body: with_model(&req.text, &target.model)?,
            },
            call: sizing::customer(req, target, scan)?,
            reply: Box::new(CustomerReply {
                rules: Rules { alias: quoted(&req.alias), limit, key: target.key.clone() },
            }),
        })
    }
}

/// What a reply is held against.
struct Rules {
    /// As JSON.
    alias: Vec<u8>,
    /// The client's `max_tokens`.
    limit: u64,
    key: Secret,
}

/// Input counters of the first event. The end of the stream may repeat them, not change them.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
struct Counters {
    /// `input_tokens`, cache reads, cache writes.
    inputs: [Option<u64>; 3],
    output: Option<u64>,
    split: Option<[Option<u64>; 2]>,
}

const INPUTS: [&str; 3] =
    ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"];
const SPLIT: [&str; 2] = ["ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"];

/// The counter, if it is there. `None` outside if it is there but isn't a count.
fn counter(node: &Node<'_>, name: &str) -> Option<Option<u64>> {
    match node.get(name) {
        None => Some(None),
        Some(value) => value.count().map(Some),
    }
}

impl Counters {
    fn read(node: &Node<'_>) -> Option<Self> {
        let names = [&INPUTS[..], &["output_tokens", "cache_creation", "service_tier"]].concat();
        require(node.only(&names))?;
        require(node.get("service_tier").is_none_or(|tier| tier.is("standard")))?;
        let split = match node.get("cache_creation") {
            None => None,
            Some(split) => {
                require(split.only(&SPLIT))?;
                Some([counter(split, SPLIT[0])?, counter(split, SPLIT[1])?])
            }
        };
        let [input, read, written] = INPUTS;
        Some(Self {
            inputs: [counter(node, input)?, counter(node, read)?, counter(node, written)?],
            output: counter(node, "output_tokens")?,
            split,
        })
    }

    /// The final counters after `opening`.
    fn after(self, opening: Self) -> Option<Self> {
        let mut inputs = opening.inputs;
        for (seen, old) in self.inputs.iter().zip(&mut inputs) {
            if let Some(seen) = seen {
                require(*seen == old.unwrap_or(0))?;
                *old = Some(*seen);
            }
        }
        require(self.split.is_none() || self.split == opening.split)?;
        require(self.output? >= opening.output.unwrap_or(0))?;
        Some(Self { inputs, output: self.output, split: opening.split })
    }

    fn check(&self, limit: u64, start: bool) -> Valid {
        require(self.inputs[0].is_some() && (start || self.output.is_some()))?;
        let output = self.output.unwrap_or(0);
        require(output <= limit)?;
        if let Some(split) = self.split {
            let sum = split[0].unwrap_or(0).checked_add(split[1].unwrap_or(0))?;
            require(sum == self.inputs[2].unwrap_or(0))?;
        }
        let mut sum = output;
        for count in self.inputs.into_iter().flatten() {
            sum = sum.checked_add(count)?;
        }
        // Each part is then within the limit too.
        require(sum <= MAX)
    }
}

/// `value or None` for an empty list.
fn no_citations(block: &Node<'_>) -> bool {
    block.some("citations").is_none_or(|list| list.array().is_some_and(<[_]>::is_empty))
}

/// The text of a text block.
fn block_text<'a>(block: &Node<'a>) -> Option<std::borrow::Cow<'a, str>> {
    require(block.only(&["type", "text", "citations"]) && no_citations(block))?;
    require(block.get("type")?.is("text"))?;
    block.get("text")?.string()
}

impl Rules {
    fn leaks(&self, text: &str) -> bool {
        text.contains(self.key.expose())
    }

    fn stop(&self, data: &Node<'_>) -> Valid {
        data.get("stop_reason")?.one_of(&REASONS)?;
        match data.some("stop_sequence") {
            None => Some(()),
            Some(stop) => require(!self.leaks(&stop.string()?)),
        }
    }

    /// Check a message. Returns its counters.
    fn message(&self, data: &Node<'_>, start: bool) -> Option<Counters> {
        require(data.only(&MESSAGE))?;
        require(data.get("type")?.is("message") && data.get("role")?.is("assistant"))?;
        let id = data.get("id")?;
        require(has_text(id) && !self.leaks(&id.string()?) && has_text(data.get("model")?))?;
        let content = data.get("content")?.array()?;
        if start {
            let unset = |name| data.some(name).is_none();
            require(content.is_empty() && unset("stop_reason") && unset("stop_sequence"))?;
        } else {
            self.stop(data)?;
            let mut all = String::new();
            for block in content {
                all.push_str(&block_text(block)?);
            }
            require(!self.leaks(&all))?;
        }
        let counters = Counters::read(data.get("usage")?)?;
        counters.check(self.limit, start)?;
        Some(counters)
    }

    /// Write `raw` compactly with the alias in place of `model`.
    fn rename(&self, raw: &[u8], model: &Node<'_>, out: &mut Vec<u8>) {
        compact(raw.get(..model.at).unwrap_or_default(), out);
        out.extend_from_slice(&self.alias);
        compact(raw.get(model.at + model.raw.len()..).unwrap_or_default(), out);
    }
}

/// The server reported a failure inside a 2xx.
fn reported(event: &Node<'_>) -> bool {
    event.get("error").is_some_and(Node::truthy)
        || event.get("type").is_some_and(|kind| kind.is("error"))
}

fn failed(what: &str) -> GatewayError {
    GatewayError::provider(502, what)
}

struct CustomerReply {
    rules: Rules,
}

impl ReplyReader for CustomerReply {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        const WHAT: &str = "Invalid customer Messages reply";
        let refuse = || GatewayError::reply_rejected(WHAT);
        let data = strict(&body).filter(|_| head.status == 200).ok_or_else(refuse)?;
        if reported(&data) {
            return Err(failed(WHAT));
        }
        self.rules.message(&data, false).ok_or_else(refuse)?;
        let (Some(model), Some(usage)) = (data.get("model"), data.get("usage")) else {
            return Err(refuse());
        };
        let usage = gw_types::JsonText::provider(Bytes::copy_from_slice(usage.raw))
            .map_err(|_| refuse())?
            .value();
        let seen = Value::Object(vec![("usage".into(), usage)]);
        let outcome = buffered(Operation::Messages, FAMILY, &seen).outcome(Some(200));
        let mut out = Vec::with_capacity(body.len() + self.rules.alias.len());
        self.rules.rename(&body, model, &mut out);
        Ok(BufferedReply { status: 200, mime: "application/json", body: out.into(), outcome })
    }

    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage> {
        Box::new(CustomerStream {
            events: SseEvents::new(),
            text: TextStream {
                rules: self.rules,
                opening: None,
                index: 0,
                in_block: false,
                terminal: Vec::new(),
                stopped: false,
                suffix: String::new(),
            },
            usage: Usage::new(FAMILY),
            status: head.status,
            broken: false,
        })
    }
}

/// The state of the text stream.
struct TextStream {
    rules: Rules,
    opening: Option<Counters>,
    index: u64,
    in_block: bool,
    /// The final counters and the end, held until the server closed the stream properly.
    terminal: Vec<u8>,
    stopped: bool,
    /// The end of the text so far. A key could be split over two events.
    suffix: String,
}

impl TextStream {
    fn text(&mut self, text: &str) -> Valid {
        let keep = self.rules.key.expose().len();
        self.suffix.push_str(text);
        require(!self.rules.leaks(&self.suffix))?;
        let mut from = self.suffix.len().saturating_sub(keep);
        while !self.suffix.is_char_boundary(from) {
            from -= 1;
        }
        self.suffix.drain(..from);
        Some(())
    }

    fn event(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        const WHAT: &str = "Invalid customer Messages stream";
        let lines = || frame.raw.split(|b| matches!(b, b'\n' | b'\r'));
        let data = frame.data();
        if data.is_none() && lines().all(|line| line.is_empty() || line.starts_with(b":")) {
            return Ok(());
        }
        let refuse = || GatewayError::reply_rejected(WHAT);
        let data = data.unwrap_or_default();
        let event = strict(&data).ok_or_else(refuse)?;
        if reported(&event) {
            return Err(failed(WHAT));
        }
        let mut names = lines().filter_map(|line| line.strip_prefix(b"event:"));
        let name = names.next();
        let several = names.next().is_some();
        self.typed(&event, &data, name.filter(|_| !several), several, out).ok_or_else(refuse)
    }

    fn typed(
        &mut self,
        event: &Node<'_>,
        data: &[u8],
        name: Option<&[u8]>,
        several: bool,
        out: &mut Vec<u8>,
    ) -> Valid {
        require(event.object().is_some() && !self.stopped && !several)?;
        let kind = event.get("type")?.one_of(&[
            "ping",
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ])?;
        let name = name.map(|name| String::from_utf8_lossy(name));
        require(
            name.is_none_or(|name| name.trim_matches(|c| matches!(c, '\t'..='\r' | ' ')) == kind),
        )?;
        let mut model = None;
        match kind {
            "ping" => return require(event.exactly(&["type"])),
            "message_start" => {
                require(self.opening.is_none() && event.exactly(&["type", "message"]))?;
                let message = event.get("message")?;
                self.opening = Some(self.rules.message(message, true)?);
                model = message.get("model");
            }
            _ if self.opening.is_none() => return None,
            "message_stop" => {
                require(!self.terminal.is_empty() && event.exactly(&["type"]))?;
                self.stopped = true;
            }
            _ if !self.terminal.is_empty() => return None,
            "message_delta" => {
                require(!self.in_block && event.exactly(&["type", "delta", "usage"]))?;
                let delta = event.get("delta")?;
                require(delta.only(&["stop_reason", "stop_sequence"]))?;
                self.rules.stop(delta)?;
                let last = Counters::read(event.get("usage")?)?;
                last.after(self.opening?)?.check(self.rules.limit, false)?;
            }
            _ => {
                require(event.get("index")?.count() == Some(self.index))?;
                match kind {
                    "content_block_start" => {
                        require(!self.in_block)?;
                        require(event.exactly(&["type", "index", "content_block"]))?;
                        self.text(&block_text(event.get("content_block")?)?)?;
                        self.in_block = true;
                    }
                    "content_block_delta" => {
                        require(self.in_block && event.exactly(&["type", "index", "delta"]))?;
                        let delta = event.get("delta")?;
                        require(delta.exactly(&["type", "text"]))?;
                        require(delta.get("type")?.is("text_delta"))?;
                        self.text(&delta.get("text")?.string()?)?;
                    }
                    _ => {
                        require(self.in_block && event.exactly(&["type", "index"]))?;
                        self.index += 1;
                        self.in_block = false;
                    }
                }
            }
        }
        let held = matches!(kind, "message_delta" | "message_stop");
        let out = if held { &mut self.terminal } else { out };
        out.extend_from_slice(b"event: ");
        out.extend_from_slice(kind.as_bytes());
        out.extend_from_slice(b"\ndata: ");
        match model {
            Some(model) => self.rules.rename(data, model, out),
            None => compact(data, out),
        }
        out.extend_from_slice(b"\n\n");
        Some(())
    }
}

struct CustomerStream {
    events: SseEvents,
    text: TextStream,
    usage: Usage,
    status: u16,
    /// Nothing after the first bad event is read, whatever the caller does.
    broken: bool,
}

impl CustomerStream {
    /// Only 200 starts a stream.
    fn status(&self) -> Result<(), GatewayError> {
        if self.status == 200 {
            Ok(())
        } else {
            Err(GatewayError::reply_rejected("Invalid customer Messages status"))
        }
    }
}

impl StreamStage for CustomerStream {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.broken || self.usage.ended().is_some() {
            return Ok(());
        }
        let from = out.len();
        // Every early return below is a failure.
        self.broken = true;
        let mut result = Ok(());
        let split = self.events.feed(chunk, |frame| {
            // Events before a bad one may go on, however the stream was cut.
            if result.is_ok() {
                result = self.text.event(frame, out);
            }
        });
        let new = out.get(from..).unwrap_or_default();
        if !new.is_empty()
            && let Err(error) = self.status()
        {
            out.truncate(from);
            return Err(error);
        }
        self.usage.feed(new)?;
        result.and(split)?;
        self.broken = false;
        Ok(())
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if let Some(outcome) = self.usage.ended() {
            return Ok(outcome);
        }
        if self.broken || !self.text.stopped || self.events.finish().is_some() {
            return Err(GatewayError::reply_rejected(INCOMPLETE));
        }
        self.status()?;
        self.usage.feed(&self.text.terminal)?;
        out.append(&mut self.text.terminal);
        Ok(self.usage.end(Ending::Clean(Evidence::default())))
    }

    fn failure(&mut self, _: &GatewayError, out: &mut Vec<u8>) {
        if self.usage.ended().is_none() {
            // The books record what the client was told.
            let _ = self.usage.feed(FAILED_EVENT);
            self.usage.end(Ending::Clean(Evidence::default()));
            out.extend_from_slice(FAILED_EVENT);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_dns_names() {
        for good in ["a.example", "A-1.b.Example", "1.co"] {
            assert!(valid_host(good), "{good}");
        }
        let long = format!("{}.example", "a".repeat(64));
        for bad in
            ["", "localhost", "a.1b", "a..b", "-a.example", "a.example.", "a.b", "1.2.3.4", &long]
        {
            assert!(!valid_host(bad), "{bad}");
        }
    }
}
