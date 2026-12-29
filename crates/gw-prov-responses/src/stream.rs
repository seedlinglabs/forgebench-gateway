//! Event streams of OpenAI, OpenRouter, xAI, Mantle and Azure.
//!
//! Text deltas are checked and passed on as they came. Only events that name the model or report
//! a failure change.

use crate::json::{Members, encode, quoted, string, tree};
use crate::mask::{Encrypted, failed, failed_event, is_failure, mask_names, mask_value, rewrite};
use crate::reply::{Kind, Reader};
use gw_types::{Family, GatewayError, Operation, Outcome, Proof, Secret, StreamStage, Value};
use gw_wire::observe::{Ending, Evidence, UsageObserver};
use gw_wire::sse::{SseEvents, SseFrame};
use std::sync::Arc;

pub(crate) const INVALID: &str = "Invalid OpenAI Responses stream event";
const AZURE_INVALID: &str = "Invalid Azure Responses stream event";

fn error(message: &str) -> GatewayError {
    GatewayError::reply_rejected(message)
}

pub(crate) fn is_terminal(kind: &str) -> bool {
    matches!(kind, "response.completed" | "response.incomplete" | "response.failed")
}

/// Hand each frame to `each` until one fails.
pub(crate) fn frames(
    events: &mut SseEvents,
    chunk: &[u8],
    mut each: impl FnMut(SseFrame<'_>) -> Result<(), GatewayError>,
) -> Result<(), GatewayError> {
    let mut result = Ok(());
    events.feed(chunk, |frame| {
        if result.is_ok() {
            result = each(frame);
        }
    })?;
    result
}

/// Watches usage while the stream passes.
pub(crate) struct Watch(Option<UsageObserver>);

impl Watch {
    pub fn new(family: Family) -> Self {
        Self(UsageObserver::new(Operation::Responses, family))
    }

    /// Everything the client gets, in order. Judged as the client reads it, not as it came.
    pub fn see(&mut self, bytes: &[u8]) -> Result<(), GatewayError> {
        self.0.as_mut().map_or(Ok(()), |observer| observer.feed(bytes))
    }

    pub fn end(&mut self, ending: Ending) -> Outcome {
        let unknown = Outcome {
            state: gw_types::State::Interrupted,
            status: Some(200),
            proof: Proof::Unknown,
        };
        self.0.take().map_or(unknown, |observer| observer.end(ending).outcome(Some(200)))
    }

    /// Verified usage that came before the error is still owed.
    pub fn fail(&mut self, error: GatewayError) -> GatewayError {
        GatewayError { proof: self.end(Ending::Failed).proof, ..error }
    }
}

pub(crate) struct Stage {
    events: SseEvents,
    rules: Rules,
    watch: Watch,
}

struct Rules {
    azure: bool,
    /// Azure: the last event came.
    terminal: bool,
    /// The event has no blank line after it. Clients may show such a rest as text, so it is
    /// written the way Python writes it.
    tail: bool,
    alias: Arc<str>,
    secrets: Vec<Secret>,
    encrypted: Option<Encrypted>,
}

impl Stage {
    pub fn new(reader: Reader) -> Self {
        Self {
            events: SseEvents::new(),
            watch: Watch::new(reader.family),
            rules: Rules {
                azure: reader.kind == Kind::Azure,
                terminal: false,
                tail: false,
                alias: reader.alias,
                secrets: reader.secrets,
                encrypted: reader.encrypted,
            },
        }
    }
}

/// What the first look at an event found.
struct Event<'a> {
    kind: Option<&'a str>,
    /// The type is a list or an object.
    odd_kind: bool,
    error: bool,
    response: Option<&'a str>,
}

impl<'a> Event<'a> {
    /// `kind` lends its place to a decoded type.
    fn read(text: &'a str, members: &Members<'_>, kind: &'a mut String) -> Self {
        let raw = |name| members.raw(text, name);
        let odd_kind = raw("type").is_some_and(|raw| raw.starts_with(['[', '{']));
        let found = raw("type").and_then(string).map(|value| *kind = value.into_owned()).is_some();
        Self {
            kind: found.then_some(&**kind),
            odd_kind,
            error: raw("error").is_some_and(|raw| raw != "null"),
            response: raw("response").filter(|raw| raw.starts_with('{')),
        }
    }

    fn failed(&self) -> bool {
        self.error || self.kind.is_some_and(is_failure)
    }
}

impl Rules {
    fn frame(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let raw = frame.raw;
        let data = match frame.data() {
            Some(data) if self.azure || !data.is_empty() => data,
            _ => return self.pass(raw, out),
        };
        if *data == *b"[DONE]" {
            if self.azure && !self.terminal {
                return Err(error("Missing terminal Azure response"));
            }
            return self.pass(raw, out);
        }
        let text = String::from_utf8_lossy(&data);
        let members = Members::read(&text, false)
            .ok_or_else(|| error(if self.azure { AZURE_INVALID } else { INVALID }))?;
        let mut kind = String::new();
        let event = Event::read(&text, &members, &mut kind);
        if self.azure {
            self.azure(&event)?;
        }
        if event.response.is_none() {
            if event.odd_kind {
                return Err(error(INVALID)); // Python fails to look it up.
            }
            if event.kind.is_some_and(is_terminal) {
                return Err(error("Missing terminal OpenAI response"));
            }
            if !event.failed() {
                return self.pass(raw, out);
            }
        }
        if members.flags.unencodable {
            return Err(error(INVALID));
        }
        if let Some(response) = event.response.filter(|_| !event.failed())
            && let Some(inner) = Members::read(response, true)
            && inner.raw(response, "error").is_none_or(|raw| raw == "null")
            && inner.raw(response, "status").and_then(string).as_deref() != Some("failed")
        {
            let plain = !self.tail
                && !inner.flags.repeated
                && !members.flags.repeated
                && !text.contains(['\n', '\r'])
                && !raw.is_empty();
            if plain && let Some(start) = members.span("response").map(|span| span.start) {
                let model = inner.span("model").map(|s| start + s.start..start + s.end);
                write_event(
                    raw,
                    out,
                    |_| true,
                    |out| match model {
                        Some(span) => {
                            out.extend_from_slice(&text.as_bytes()[..span.start]);
                            out.extend_from_slice(quoted(&self.alias).as_bytes());
                            out.extend_from_slice(&text.as_bytes()[span.end..]);
                        }
                        None => out.extend_from_slice(text.as_bytes()),
                    },
                );
                return Ok(());
            }
        }
        self.rebuild(raw, &text, out)
    }

    /// Pass an event on as it came.
    ///
    /// Lines that end in a lone CR are one line here and many to a client, so such an event was
    /// not really read. Python passes it on. Do that only if it can't show a secret.
    fn pass(&mut self, raw: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if has_lone_cr(raw) && self.quoted_in(raw) {
            return Err(error(if self.azure { AZURE_INVALID } else { INVALID }));
        }
        out.extend_from_slice(raw);
        Ok(())
    }

    /// Whether these bytes show the key or a payload.
    fn quoted_in(&mut self, bytes: &[u8]) -> bool {
        // The key comes first.
        let key = self.secrets.first().map_or("", Secret::expose).as_bytes();
        memchr::memmem::find(bytes, key).is_some()
            || self.encrypted.as_mut().is_some_and(|encrypted| encrypted.quoted_in(bytes))
    }

    fn azure(&mut self, event: &Event<'_>) -> Result<(), GatewayError> {
        let Some(kind) = event.kind.filter(|_| !self.terminal) else {
            return Err(error(AZURE_INVALID));
        };
        if is_terminal(kind) {
            let reply = event.response.and_then(|r| Some((r, Members::read(r, false)?)));
            let word = |name| reply.as_ref().and_then(|(r, m)| m.raw(r, name)).and_then(string);
            if word("object").as_deref() != Some("response")
                || word("status").as_deref() != kind.strip_prefix("response.")
            {
                return Err(error("Invalid terminal Azure response"));
            }
            self.terminal = true;
        } else if event.failed() {
            self.terminal = true;
        }
        Ok(())
    }

    /// Decode, clean and write an event again.
    fn rebuild(&mut self, raw: &[u8], text: &str, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let (mut event, _) = tree(text).ok_or_else(|| error(INVALID))?;
        let response =
            |event: &Value| event.get("response").filter(|r| r.as_object().is_some()).is_some();
        let nested = event.get("response").filter(|_| response(&event)).is_some_and(failed);
        let failure = failed_event(&event);
        let failed = failure || nested;
        if failed && let Some(encrypted) = &mut self.encrypted {
            encrypted.withhold(&mut event);
        }
        let has_response = response(&event);
        let key = self.secrets.first().map_or("", Secret::expose);
        if let Value::Object(members) = &mut event {
            if failed {
                mask_names(members, &self.secrets);
            }
            for (name, value) in members {
                if name == "response" && has_response {
                    rewrite(value, &self.alias, &self.secrets, failure);
                } else if name != "type" || value.as_str().is_none_or(|kind| kind.contains(key)) {
                    // A short deployment name can be a part of "response.failed", so a type
                    // without the key stays. Python masks nothing here if only the response has failed. The key
                    // must go even then.
                    let secrets = if failure {
                        &self.secrets[..]
                    } else {
                        self.secrets.get(..1).unwrap_or_default()
                    };
                    if failed {
                        mask_value(value, secrets);
                    }
                }
            }
        }
        let text = encode(&event).ok_or_else(|| error(INVALID))?;
        // Other lines of a failed event can quote the request too.
        let keep = |line: &[u8]| is_field(line) && !(failed && self.quoted_in(line));
        write_event(raw, out, keep, |out| out.extend_from_slice(text.as_bytes()));
        Ok(())
    }
}

fn has_lone_cr(raw: &[u8]) -> bool {
    memchr::memchr_iter(b'\r', raw).any(|i| raw.get(i + 1).is_some_and(|b| *b != b'\n'))
}

/// A line that a client can read: a known field, a comment or the blank line.
fn is_field(line: &[u8]) -> bool {
    // The first line can have a byte order mark.
    let line = line.strip_prefix(b"\xef\xbb\xbf").unwrap_or(line).trim_ascii();
    let fields: [&[u8]; 4] = [b":", b"event:", b"id:", b"retry:"];
    line.is_empty() || fields.iter().any(|field| line.starts_with(field))
}

/// Copy an event with one new `data:` line in place of the old ones. `keep` picks other lines.
fn write_event(
    raw: &[u8],
    out: &mut Vec<u8>,
    mut keep: impl FnMut(&[u8]) -> bool,
    data: impl FnOnce(&mut Vec<u8>),
) {
    let mut data = Some(data);
    let mut at = 0;
    while at < raw.len() {
        let rest = &raw[at..];
        let end = match memchr::memchr2(b'\r', b'\n', rest) {
            Some(i) if rest[i] == b'\r' && rest.get(i + 1) == Some(&b'\n') => i + 2,
            Some(i) => i + 1,
            None => rest.len(),
        };
        let line = &rest[..end];
        at += end;
        let body = line.trim_ascii();
        if body.starts_with(b"data:") {
            if let Some(data) = data.take() {
                out.extend_from_slice(b"data: ");
                data(out);
                let text = line.iter().rposition(|b| !matches!(b, b'\r' | b'\n'));
                out.extend_from_slice(&line[text.map_or(0, |i| i + 1)..]);
            }
        } else if keep(line) {
            out.extend_from_slice(line);
        }
    }
}

impl StreamStage for Stage {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let Self { events, rules, watch } = self;
        let result = frames(events, chunk, |frame| {
            let before = out.len();
            rules.frame(frame, out)?;
            watch.see(out.get(before..).unwrap_or_default())
        });
        result.map_err(|error| self.watch.fail(error))
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let tail = self.events.finish();
        if self.rules.azure {
            let data = tail.as_ref().and_then(|raw| SseFrame { raw }.data().map(|_| ()));
            if !self.rules.terminal || data.is_some() {
                return Err(self.watch.fail(error("Incomplete Azure Responses stream")));
            }
            out.extend_from_slice(&tail.unwrap_or_default());
        } else if let Some(raw) = tail {
            let before = out.len();
            self.rules.tail = true;
            self.rules
                .frame(SseFrame { raw: &raw }, out)
                .and_then(|()| self.watch.see(out.get(before..).unwrap_or_default()))
                .map_err(|error| self.watch.fail(error))?;
        }
        Ok(self.watch.end(Ending::Clean(Evidence::default())))
    }

    /// Nothing: the pipeline breaks the connection, so no client takes the reply for complete.
    fn failure(&mut self, _error: &GatewayError, _out: &mut Vec<u8>) {}
}
