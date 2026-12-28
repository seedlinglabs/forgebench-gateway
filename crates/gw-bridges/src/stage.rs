//! What both reply bridges share, and the adapter that puts one behind a Chat translator.

use crate::{GoogleStream, MessagesStream, Offered};
use bytes::Bytes;
use gw_types::{BufferedReply, GatewayError, Outcome, ReplyHead, ReplyReader, StreamStage};
use gw_wire::sse::SseEvents;
use std::fmt;

/// A stream that can't be converted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Broken {
    /// End the client's stream now.
    Now,
    /// First read a bounded rest of the provider's stream ([`gw_wire::sse::TailBudget`]), without
    /// forwarding it, so that the usage observer can still settle the call.
    ReadTail,
}

/// A Chat reply on its way to another format. The input is Chat after the usage observer, with
/// the usage-only event still in it.
pub trait Convert: Send {
    /// Convert what `chunk` completes. After an error, `out` holds the events before the broken
    /// one. Write them, then [`failure`](Self::failure), and don't call `feed` again.
    fn feed(&mut self, chunk: &[u8], out: &mut String) -> Result<(), Broken>;
    /// The provider's stream ended by itself. Settle the call before writing `out`.
    fn finish(&mut self, out: &mut String) -> Result<(), Broken>;
    /// The event that ends a broken stream. It never holds anything from the provider.
    fn failure(&mut self, out: &mut String);
    /// A complete reply. The error is final: the provider may have billed the call.
    fn buffered(&self, body: &[u8]) -> Result<String, GatewayError>;
}

/// Hand the data of each complete event to `each`, up to the first failure.
pub(crate) fn frames(
    events: &mut SseEvents,
    chunk: &[u8],
    mut each: impl FnMut(&[u8]) -> Result<(), Broken>,
) -> Result<(), Broken> {
    let mut result = Ok(());
    let fed = events.feed(chunk, |frame| {
        if result.is_ok()
            && let Some(data) = frame.data()
        {
            result = each(&data);
        }
    });
    if fed.is_err() { Err(Broken::Now) } else { result }
}

/// A format that a client speaks to a Chat provider.
#[derive(Clone, Debug)]
pub enum Client {
    /// Anthropic Messages, with the names a reply may call.
    Messages(Offered),
    /// Google `generateContent` and `streamGenerateContent`.
    Google,
}

impl Client {
    /// A converter for one reply. `alias` is the model name the client used.
    pub fn converter(&self, alias: &str) -> Box<dyn Convert> {
        match self {
            Self::Messages(offered) => Box::new(MessagesStream::new(alias, offered.clone())),
            Self::Google => Box::new(GoogleStream::new(alias)),
        }
    }
}

/// Reads a Chat reply and answers in the client's format.
///
/// For callers that need nothing between the two steps. A pipeline with a usage observer or a
/// tool check in between uses [`Convert`] directly.
pub struct BridgedReader {
    inner: Box<dyn ReplyReader>,
    convert: Box<dyn Convert>,
}

impl BridgedReader {
    /// `inner` is the reader that the Chat translator returned.
    pub fn new(inner: Box<dyn ReplyReader>, client: &Client, alias: &str) -> Self {
        Self { inner, convert: client.converter(alias) }
    }
}

impl fmt::Debug for BridgedReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BridgedReader").finish_non_exhaustive()
    }
}

impl ReplyReader for BridgedReader {
    fn buffered(
        self: Box<Self>,
        head: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        let reply = self.inner.buffered(head, body)?;
        match self.convert.buffered(&reply.body) {
            Ok(body) => Ok(BufferedReply { body: body.into(), mime: "application/json", ..reply }),
            // The provider answered, and its usage may be known.
            Err(error) => Err(GatewayError { proof: reply.outcome.proof, ..error }),
        }
    }

    fn stream(self: Box<Self>, head: &ReplyHead) -> Box<dyn StreamStage> {
        bridge(self.inner.stream(head), self.convert)
    }
}

/// Put a converter behind a Chat stream. `inner` may hold a usage observer.
///
/// Feed it one event of the provider at a time. `inner` takes all of a chunk before the converter
/// can refuse any of it, so with several events the observer counts usage that came too late.
/// After [`Broken::ReadTail`] `inner` still gets what is fed, for its usage. After
/// [`Broken::Now`] it gets nothing.
pub fn bridge(inner: Box<dyn StreamStage>, convert: Box<dyn Convert>) -> Box<dyn StreamStage> {
    Box::new(BridgedStream { inner, convert, chat: Vec::new(), failed: None })
}

struct BridgedStream {
    inner: Box<dyn StreamStage>,
    convert: Box<dyn Convert>,
    chat: Vec<u8>,
    failed: Option<Broken>,
}

fn broken() -> GatewayError {
    GatewayError::reply_rejected("Upstream stream failed")
}

impl BridgedStream {
    fn pass(&mut self, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let mut text = String::new();
        let result = self.convert.feed(&self.chat, &mut text);
        self.chat.clear();
        out.extend_from_slice(text.as_bytes());
        result.map_err(|kind| {
            self.failed = Some(kind);
            broken()
        })
    }
}

impl StreamStage for BridgedStream {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if let Some(failed) = self.failed {
            if failed == Broken::ReadTail {
                let _ = self.inner.feed(chunk, &mut self.chat);
                self.chat.clear();
            }
            return Err(broken());
        }
        let result = self.inner.feed(chunk, &mut self.chat);
        self.pass(out)?;
        result
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if let Some(failed) = self.failed {
            if failed == Broken::ReadTail {
                let _ = self.inner.finish(&mut self.chat);
                self.chat.clear();
            }
            return Err(broken());
        }
        let outcome = self.inner.finish(&mut self.chat)?;
        let keep = |error| GatewayError { proof: outcome.proof, ..error };
        self.pass(out).map_err(keep)?;
        let mut text = String::new();
        self.convert.finish(&mut text).map_err(|_| keep(broken()))?;
        out.extend_from_slice(text.as_bytes());
        Ok(outcome)
    }

    fn failure(&mut self, _: &GatewayError, out: &mut Vec<u8>) {
        let mut text = String::new();
        self.convert.failure(&mut text);
        out.extend_from_slice(text.as_bytes());
    }
}
