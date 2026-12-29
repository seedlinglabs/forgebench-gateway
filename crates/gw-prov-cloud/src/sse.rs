//! Runs a translator over the events of a stream, wherever it was cut.

use gw_types::{GatewayError, Outcome, StreamStage};
use gw_wire::sse::{SseEvents, SseFrame};

/// A translator of one event stream.
pub(crate) trait Events: Send {
    /// Append the translation of one event.
    fn event(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), GatewayError>;
    /// The body ended, and every event was seen.
    fn end(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError>;
    /// The connection was lost. See [`StreamStage::failure`].
    fn broken(&mut self, _error: &GatewayError, _out: &mut Vec<u8>) {}
}

pub(crate) struct Sse<T> {
    events: SseEvents,
    inner: T,
    /// The translator itself refused the stream.
    refused: bool,
}

impl<T: Events> Sse<T> {
    pub fn new(inner: T) -> Self {
        Self { events: SseEvents::new(), inner, refused: false }
    }
}

impl<T: Events> StreamStage for Sse<T> {
    /// Python drops the events before a bad one if they came in the same chunk. Here they are
    /// in `out`, so the result doesn't depend on the cut.
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let mut result = Ok(());
        let fed = self.events.feed(chunk, |frame| {
            if result.is_ok() {
                result = self.inner.event(frame, out);
            }
        });
        let result = fed.and(result);
        self.refused |= result.is_err();
        result
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        // An unterminated last event only counts if it ends the reply.
        let before = out.len();
        let last = match self.events.finish() {
            Some(raw) => self.inner.event(SseFrame { raw: &raw }, out),
            None => Ok(()),
        };
        let result = last.and_then(|()| self.inner.end(out));
        if result.is_err() {
            self.refused = true;
            out.truncate(before);
        }
        result
    }

    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        if !self.refused {
            self.inner.broken(error, out);
        }
    }
}
