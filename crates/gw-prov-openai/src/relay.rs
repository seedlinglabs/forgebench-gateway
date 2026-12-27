//! Event streams: every event goes on at once, with the client's model name in it.
//!
//! Most events are small and compact. For those a few searches tell that only the model name
//! differs, and the rest is copied. Other events are read, but only what has to change is
//! written.

use crate::pyjson::{Cursor, REPEATED, Read, SURROGATE};
use crate::reply::{
    Edits, Previous, add_reasoning, copied, each_choice, provider_error, quoted, said,
};
use bytes::Bytes;
use gw_types::{
    ErrorKind, Family, GatewayError, JsonText, Operation, Outcome, Proof, PyStyle, Secret, State,
    StreamStage, Value, mask, py_dumps,
};
use gw_wire::observe::{Ending, Evidence, UsageObserver};
use gw_wire::sse::{SseEvents, SseFrame};
use memchr::memmem::Finder;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::{Arc, LazyLock};

struct Markers {
    error: Finder<'static>,
    /// An escaped ASCII letter, which could spell any of the other names.
    escaped: Finder<'static>,
    reasoning: Finder<'static>,
    usage: Finder<'static>,
}

static MARKERS: LazyLock<Markers> = LazyLock::new(|| Markers {
    error: Finder::new("\"error\""),
    escaped: Finder::new("\\u00"),
    reasoning: Finder::new("\"reasoning\""),
    usage: Finder::new("\"usage\""),
});

/// OpenAI ends every delta with this if the client asked for usage.
const NO_USAGE: &[u8] = b",\"usage\":null}\n\n";

type Check<'a> = Cursor<'a, true>;

/// One Chat stream of a provider that speaks the OpenAI format.
pub(crate) struct Relay {
    alias: Arc<str>,
    key: Secret,
    events: SseEvents,
    observer: Option<UsageObserver>,
    translator: Translator,
}

struct Translator {
    /// The alias as a JSON string.
    alias: Vec<u8>,
    /// The provider's model and `"model":` with it, as compact events have it.
    upstream: String,
    from: Option<Finder<'static>>,
    to: Vec<u8>,
    started: bool,
    /// The provider reported an error. Nothing after it goes on.
    ended: bool,
}

/// What reading an event found.
#[derive(Default)]
struct Facts<'a> {
    error: Option<Range<usize>>,
    model: Option<(Range<usize>, Cow<'a, str>)>,
    no_usage: Option<Range<usize>>,
    bad_choices: bool,
    reasoning: bool,
    copies: Vec<(usize, Range<usize>)>,
    /// Half a surrogate pair somewhere but in the model.
    surrogate: bool,
}

impl Relay {
    pub fn new(alias: Arc<str>, key: Secret, family: Family) -> Self {
        let quoted = quoted(&alias);
        // As Python writes it here.
        let ascii = py_dumps(&(*alias).into(), PyStyle::Compact).unwrap_or_default();
        Self {
            events: SseEvents::new(),
            observer: UsageObserver::new(Operation::Chat, family),
            translator: Translator {
                to: [b"\"model\":", ascii.as_bytes()].concat(),
                alias: quoted,
                upstream: String::new(),
                from: None,
                started: false,
                ended: false,
            },
            alias,
            key,
        }
    }
}

impl StreamStage for Relay {
    /// Events before a broken one are in `out` even if this fails, so that the result doesn't
    /// depend on where the network cut the stream.
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let Self { events, observer, translator, key, alias } = self;
        let mut failed = None;
        events.feed(chunk, |frame| {
            if failed.is_some() || translator.ended {
                return;
            }
            let start = out.len();
            match translator.event(frame, alias, key, out) {
                Err(error) => {
                    out.truncate(start);
                    failed = Some(error);
                }
                Ok(()) => {
                    let raw = out.get(start..).unwrap_or_default();
                    if let Some(observer) = observer.as_mut().filter(|_| !raw.is_empty()) {
                        observer.observe(SseFrame { raw });
                    }
                }
            }
        })?;
        failed.map_or(Ok(()), Err)
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let start = out.len();
        if let Some(raw) = self.events.finish()
            && !self.translator.ended
        {
            self.translator.event(SseFrame { raw: &raw }, &self.alias, &self.key, out)?;
        }
        let Some(mut observer) = self.observer.take() else {
            let state = State::Interrupted;
            return Ok(Outcome { state, status: Some(200), proof: Proof::Unknown });
        };
        // Python never trusts an event without its blank line, and neither does the observer.
        observer.feed(out.get(start..).unwrap_or_default())?;
        Ok(observer.end(Ending::Clean(Evidence::default())).outcome(Some(200)))
    }

    /// Only a lost connection is reported in the stream. After any other error the connection
    /// just ends.
    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        if error.kind == ErrorKind::Transport {
            let detail = mask(&error.message, [self.key.expose()]);
            let text = format!("provider stream for {} broke: {detail}", self.alias);
            error_event(&text, 500, out);
        }
    }
}

/// An event with an `error` and no `choices`, so that no SDK takes it for content.
fn error_event(message: &str, status: u16, out: &mut Vec<u8>) {
    let member = |name: &str, value: Value| (name.to_owned(), value);
    let error = Value::Object(vec![
        member("message", message.into()),
        member("type", Value::Null),
        member("param", Value::Null),
        member("code", status.to_string().into()),
    ]);
    let event = Value::Object(vec![member("error", error)]);
    out.extend_from_slice(b"data: ");
    out.extend_from_slice(py_dumps(&event, PyStyle::Compact).unwrap_or_default().as_bytes());
    out.extend_from_slice(b"\n\n");
}

/// Copy an event, but mask the lines that hold a key. Lines stay apart, so it stays one event.
fn hide_lines(raw: &[u8], key: &str, out: &mut Vec<u8>) {
    for line in raw.split_inclusive(|b| matches!(b, b'\n' | b'\r')) {
        let text = String::from_utf8_lossy(line);
        let hidden = mask(&text, [key]);
        out.extend_from_slice(if hidden == *text { line } else { hidden.as_bytes() });
    }
}

/// The text, with replacement characters where it isn't UTF-8.
fn decoded(data: &[u8]) -> Cow<'_, str> {
    simdutf8::basic::from_utf8(data).map_or_else(|_| String::from_utf8_lossy(data), Cow::Borrowed)
}

fn undecodable() -> GatewayError {
    GatewayError::reply_rejected("the provider's stream event could not be decoded")
}

impl Translator {
    fn event(
        &mut self,
        frame: SseFrame<'_>,
        alias: &str,
        key: &Secret,
        out: &mut Vec<u8>,
    ) -> Result<(), GatewayError> {
        let raw = frame.raw;
        // Python doesn't see an error with an escape in its name. A client would.
        let error = MARKERS.error.find(raw).is_some() || MARKERS.escaped.find(raw).is_some();
        if !error && self.compact(raw, out) {
            self.started = true;
            return Ok(());
        }
        let Some(data) = frame.data() else { return Ok(()) };
        // Python decodes with replacement characters. They reach the client only if something
        // else has to change too.
        let text = decoded(&data);
        let mut facts = None;
        if !text.is_empty() && text != "[DONE]" {
            let mut cursor = Check::new(&text);
            facts = match read(&mut cursor) {
                Ok(facts) => facts,
                Err(fault) if fault.is_depth() => return Err(undecodable()),
                // Not JSON. Python passes it on as it is. Here without keys.
                Err(_) => None,
            };
            // The marker was inside, or in a text.
            if error
                && facts.as_ref().is_some_and(|facts| facts.error.is_none())
                && self.compact(raw, out)
            {
                self.started = true;
                return Ok(());
            }
            if let Some(facts) = &facts
                && cursor.seen & REPEATED != 0
                && (!error || facts.error.is_none())
            {
                self.started = true;
                return self.repeated(raw, &text, facts, alias, out);
            }
        }
        if error && let Some(span) = facts.as_ref().and_then(|f| f.error.clone()) {
            let (status, message) = provider_error(&text, span);
            let message = mask(&message, [key.expose()]);
            if !self.started {
                return Err(GatewayError::provider(status, message));
            }
            error_event(&message, status, out);
            self.ended = true;
            return Ok(());
        }
        self.started = true;
        let Some(facts) = facts else {
            // Text that isn't a JSON object is often a provider's or a proxy's error.
            let mut renamed = Vec::new();
            let raw = if error && self.compact(raw, &mut renamed) { &renamed } else { raw };
            hide_lines(raw, key.expose(), out);
            return Ok(());
        };
        let mut edits = Edits::default();
        if let Some((span, model)) = &facts.model {
            self.learn(model);
            if *model != alias {
                edits.replace(span.clone(), &self.alias[..]);
            }
        }
        if let Some(cut) = &facts.no_usage {
            edits.replace(cut.clone(), &b""[..]);
        }
        if facts.bad_choices {
            return Err(bad_choices());
        }
        for (at, span) in &facts.copies {
            edits.replace(*at..*at, copied(&text, span));
        }
        if edits.is_empty() && !facts.reasoning {
            out.extend_from_slice(raw);
            return Ok(());
        }
        if facts.surrogate {
            return Err(undecodable());
        }
        replace_data(raw, out, |out| {
            let start = out.len();
            edits.write(text.as_bytes(), out);
            // Valid JSON has line ends only between its tokens. In an event they would end the
            // line.
            let new = out.get_mut(start..).unwrap_or_default();
            if memchr::memchr2(b'\n', b'\r', new).is_some() {
                new.iter_mut().filter(|b| matches!(b, b'\n' | b'\r')).for_each(|b| *b = b' ');
            }
        });
        Ok(())
    }

    /// Remember how this provider writes its model, for the next compact event.
    fn learn(&mut self, model: &str) {
        if self.from.is_none() || self.upstream != model {
            model.clone_into(&mut self.upstream);
            let quoted = py_dumps(&model.into(), PyStyle::Compact).unwrap_or_default();
            self.from = Some(Finder::new(&format!("\"model\":{quoted}")).into_owned());
        }
    }

    /// Compact events have the model before any nested object or list, and `usage` last. A model
    /// or usage further inside belongs to a tool or a vendor and is left alone.
    fn compact(&self, raw: &[u8], out: &mut Vec<u8>) -> bool {
        let Some(from) = self.from.as_ref().filter(|_| raw.starts_with(b"data: {")) else {
            return false;
        };
        let Some(at) = from.find(raw).filter(|at| *at >= 7) else { return false };
        let nested = |b: &u8| matches!(b, b'{' | b'[');
        if raw.get(7..at).is_none_or(|head| head.iter().any(nested))
            || MARKERS.reasoning.find(raw).is_some()
        {
            return false;
        }
        let (body, end) = match raw.strip_suffix(NO_USAGE) {
            Some(body) => (body, &b"}\n\n"[..]),
            None if MARKERS.usage.find(raw).is_some() => return false,
            None => (raw, &b""[..]),
        };
        let (head, rest) = body.split_at(at.min(body.len()));
        out.reserve(raw.len() + self.to.len());
        out.extend_from_slice(head);
        out.extend_from_slice(&self.to);
        out.extend_from_slice(rest.get(from.needle().len()..).unwrap_or_default());
        out.extend_from_slice(end);
        true
    }

    /// An event with repeated names. Python keeps the last of each when it writes the event
    /// again, and passes it on untouched otherwise.
    fn repeated(
        &mut self,
        raw: &[u8],
        text: &str,
        facts: &Facts<'_>,
        alias: &str,
        out: &mut Vec<u8>,
    ) -> Result<(), GatewayError> {
        let mut changed = facts.no_usage.is_some() || facts.reasoning;
        if let Some((_, model)) = &facts.model {
            self.learn(model);
            changed |= *model != alias;
        }
        if facts.bad_choices {
            return Err(bad_choices());
        }
        if !changed {
            out.extend_from_slice(raw);
            return Ok(());
        }
        let event = JsonText::provider(Bytes::copy_from_slice(text.as_bytes()));
        let mut event = event.map_err(|_| undecodable())?.value();
        if facts.model.is_some() {
            event.set("model", alias.into());
        }
        if event.get("usage").is_some_and(Value::is_null) {
            event.remove("usage");
        }
        each_choice(&mut event, "delta", add_reasoning);
        let text = py_dumps(&event, PyStyle::CompactUnicode).map_err(|_| undecodable())?;
        replace_data(raw, out, |out| out.extend_from_slice(text.as_bytes()));
        Ok(())
    }
}

fn bad_choices() -> GatewayError {
    GatewayError::reply_rejected("the provider's stream event has invalid choices")
}

/// Read an event. `None` if it is no object.
fn read<'a>(c: &mut Check<'a>) -> Read<Option<Facts<'a>>> {
    c.space();
    if c.peek() != b'{' {
        c.skip()?;
        c.end()?;
        return Ok(None);
    }
    let mut facts = Facts::default();
    let mut previous = Previous::default();
    c.object(|c, key| {
        match &*key.name {
            b"error" => facts.error = Some(c.span()?),
            b"model" => {
                facts.model = None;
                let seen = c.seen;
                if c.peek() == b'"' {
                    let start = c.at;
                    let model = c.string()?;
                    facts.model = Some((start..c.at, c.decode(&model)));
                    // It is replaced, whatever is in it.
                    c.seen = seen;
                } else {
                    c.skip()?;
                }
            }
            b"usage" => {
                let null = c.peek() == b'n';
                c.skip()?;
                facts.no_usage = null.then(|| previous.cut(key.at, c));
            }
            b"choices" => {
                (facts.copies, facts.reasoning) = (Vec::new(), false);
                facts.bad_choices = choices(c, &mut facts)?;
            }
            _ => c.skip()?,
        }
        previous.passed(c.at);
        Ok(())
    })?;
    c.end()?;
    facts.surrogate = c.seen & SURROGATE != 0;
    Ok(Some(facts))
}

/// Returns whether they are neither a list nor empty.
fn choices(c: &mut Check<'_>, facts: &mut Facts<'_>) -> Read<bool> {
    if c.peek() != b'[' {
        return c.truthy();
    }
    c.array(|c| {
        if c.peek() != b'{' {
            return c.skip();
        }
        let mut last = None;
        c.object(|c, key| {
            if &*key.name == b"delta" {
                last = Some(said(c)?);
                return Ok(());
            }
            c.skip()
        })?;
        if let Some(said) = last {
            facts.reasoning |= said.reasoning;
            facts.copies.extend(said.copy);
        }
        Ok(())
    })?;
    Ok(false)
}

/// Write an event with new data, keeping its other fields, such as `id` and `event`. Data over
/// several lines becomes one line. Python's `_replace_event_data`.
fn replace_data(raw: &[u8], out: &mut Vec<u8>, data: impl FnOnce(&mut Vec<u8>)) {
    let body = raw.strip_suffix(b"\n\n");
    if raw.starts_with(b"data:") && body.is_some_and(|b| memchr::memchr(b'\n', b).is_none()) {
        out.extend_from_slice(b"data: ");
        data(out);
        out.extend_from_slice(b"\n\n");
        return;
    }
    let mut data = Some(data);
    let mut rest = raw;
    while !rest.is_empty() {
        // Lines end in LF, CR or both.
        let end = memchr::memchr2(b'\n', b'\r', rest)
            .map_or(rest.len(), |i| i + 1 + usize::from(rest.get(i..i + 2) == Some(b"\r\n")));
        let (line, tail) = rest.split_at(end);
        rest = tail;
        let space = |b: &u8| matches!(b, b' ' | 9..=13);
        let start = line.iter().position(|b| !space(b)).unwrap_or(line.len());
        if !line.get(start..).unwrap_or_default().starts_with(b"data:") {
            out.extend_from_slice(line);
        } else if let Some(data) = data.take() {
            out.extend_from_slice(b"data: ");
            data(out);
            let ends = line.iter().rev().take_while(|b| matches!(b, b'\r' | b'\n')).count();
            out.extend_from_slice(line.get(line.len() - ends..).unwrap_or_default());
        }
    }
}

/// Removes the usage event that the gateway asked for, unless the client asked for it too.
///
/// Runs last, after the tool checks. Give it whole events, as [`StreamStage::feed`] writes them.
#[derive(Clone, Copy, Debug)]
pub struct HideUsage {
    hide: bool,
}

impl HideUsage {
    /// For one streamed Chat request.
    pub fn new(request: &JsonText) -> Self {
        let options = request.member_value("stream_options");
        let asked = options.as_ref().and_then(|o| o.get("include_usage")) == Some(&true.into());
        Self { hide: !asked }
    }

    /// `events` without a usage-only event. Borrowed if there is none.
    pub fn apply<'a>(&self, events: &'a [u8]) -> Cow<'a, [u8]> {
        let escape = || memchr::memmem::find(events, b"\\u").is_some();
        if !self.hide || (MARKERS.usage.find(events).is_none() && !escape()) {
            return Cow::Borrowed(events);
        }
        let mut kept = Vec::with_capacity(events.len());
        let mut keep = |frame: SseFrame<'_>| {
            if !usage_only(frame) {
                kept.extend_from_slice(frame.raw);
            }
        };
        let mut split = SseEvents::new();
        if split.feed(events, &mut keep).is_err() {
            return Cow::Borrowed(events);
        }
        if let Some(raw) = split.finish() {
            keep(SseFrame { raw: &raw });
        }
        if kept.len() == events.len() { Cow::Borrowed(events) } else { Cow::Owned(kept) }
    }
}

fn usage_only(frame: SseFrame<'_>) -> bool {
    let Some(data) = frame.data() else { return false };
    let text = decoded(&data);
    let mut c = Check::new(&text);
    c.space();
    if c.peek() != b'{' {
        return false;
    }
    let (mut only, mut empty, mut usage) = (true, false, false);
    let read = c.object(|c, key| {
        match &*key.name {
            b"choices" => empty = c.peek() == b'[' && !c.truthy()?,
            b"usage" => {
                usage = c.peek() == b'{';
                c.skip()?;
            }
            b"id"
            | b"object"
            | b"created"
            | b"model"
            | b"service_tier"
            | b"system_fingerprint"
            | b"obfuscation" => c.skip()?,
            _ => {
                only = false;
                c.skip()?;
            }
        }
        Ok(())
    });
    read.and_then(|()| c.end()).is_ok() && only && empty && usage
}
