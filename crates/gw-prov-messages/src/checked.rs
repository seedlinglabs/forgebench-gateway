//! A stream stage that lets nothing through unless a check has passed it.
//!
//! The stage before it writes into a private buffer. Only the check writes to the client, one
//! event at a time and from its own reading of that event. So no byte of a refused event, of
//! one that isn't JSON, or of an unfinished one can reach the client.

use gw_types::{GatewayError, Outcome, StreamStage, TOOL_RESPONSE_BLOCKED};
use gw_wire::sse::{SseEvents, SseFrame};

/// Why a reply is refused. The client learns no more than this.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refused {
    /// It is not a reply that this gateway knows.
    Broken,
    /// It calls a tool or holds content that the request did not allow.
    Blocked,
}

impl Refused {
    pub fn error(self) -> GatewayError {
        match self {
            Self::Broken => GatewayError {
                code: Some("upstream_stream_failed".into()),
                ..GatewayError::reply_rejected("Upstream stream failed")
            },
            Self::Blocked => blocked(),
        }
    }
}

/// The 502 for a reply with a tool call that isn't permitted. The reply may be billed.
pub(crate) fn blocked() -> GatewayError {
    GatewayError {
        code: Some(TOOL_RESPONSE_BLOCKED.into()),
        ..GatewayError::reply_rejected("Tool response not permitted")
    }
}

/// The rules of one format.
pub(crate) trait Check: Send {
    /// Append the event if the client can have it now.
    fn event(&mut self, frame: SseFrame<'_>, out: &mut Vec<u8>) -> Result<(), Refused>;
    /// The provider's stream has ended by itself. Append what was held back, or nothing if it
    /// is refused.
    fn end(&mut self, out: &mut Vec<u8>) -> Result<(), Refused>;
    /// Append the event that tells the client of a failure.
    fn failure(&self, error: &GatewayError, out: &mut Vec<u8>);
}

pub(crate) struct Checked<C> {
    inner: Box<dyn StreamStage>,
    events: SseEvents,
    /// What the inner stage wrote. Never shown to the client.
    unchecked: Vec<u8>,
    check: C,
    refused: Option<Refused>,
    failed: bool,
    outcome: Option<Outcome>,
}

impl<C: Check> Checked<C> {
    pub fn new(inner: Box<dyn StreamStage>, check: C) -> Self {
        Self {
            inner,
            events: SseEvents::new(),
            unchecked: Vec::new(),
            check,
            refused: None,
            failed: false,
            outcome: None,
        }
    }

    fn pass(&mut self, out: &mut Vec<u8>) -> Result<(), Refused> {
        let mut result = Ok(());
        let split = self.events.feed(&self.unchecked, |frame| {
            if result.is_ok() {
                result = self.check.event(frame, out);
            }
        });
        result.and(split.map_err(|_| Refused::Broken))
    }

    fn refuse(&mut self, why: Refused) -> GatewayError {
        self.refused = Some(why);
        why.error()
    }
}

impl<C: Check> StreamStage for Checked<C> {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.failed || self.outcome.is_some() {
            return Ok(());
        }
        self.unchecked.clear();
        let read = self.inner.feed(chunk, &mut self.unchecked);
        if self.refused.is_none() {
            // What came before a failure is judged like everything else.
            self.pass(out).map_err(|why| self.refuse(why))?;
        }
        if read.is_err() {
            // Something is missing now, so what follows can never be a complete reply.
            self.refused.get_or_insert(Refused::Broken);
        }
        read
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        if let Some(outcome) = self.outcome {
            return Ok(outcome);
        }
        self.unchecked.clear();
        let outcome = self.inner.finish(&mut self.unchecked)?;
        self.outcome = Some(outcome);
        if self.failed || self.refused.is_some() {
            return Ok(outcome);
        }
        let mut result = self.pass(out);
        if result.is_ok() {
            result = match self.events.finish() {
                None => self.check.end(out),
                Some(_) => Err(Refused::Broken),
            };
        }
        match result {
            Ok(()) => Ok(outcome),
            Err(why) => Err(GatewayError { proof: outcome.proof, ..self.refuse(why) }),
        }
    }

    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        if self.failed {
            return;
        }
        self.failed = true;
        if self.outcome.is_none() {
            self.unchecked.clear();
            self.inner.failure(error, &mut self.unchecked);
        }
        // Whatever the cause, the client learns only which of the two it was.
        self.check.failure(&self.refused.unwrap_or(Refused::Broken).error(), out);
    }
}
