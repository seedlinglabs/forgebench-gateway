//! Section 7: the provider client and what one send leaves behind.

use crate::{BoxFuture, GatewayError, Outbound, ReplyHead, Secret, Target};
use bytes::Bytes;
use std::fmt;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

/// Did any request byte possibly reach the provider?
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Sent {
    /// Certainly not.
    No,
    /// It can't be ruled out.
    Maybe,
}

/// The facts of one send. It replaces Python's context variables.
#[derive(Debug)]
pub struct AttemptCx {
    /// Limit for the whole call.
    pub deadline: tokio::time::Instant,
    /// Applies after the first chunk, and only while waiting for the provider.
    pub stream_idle: Option<Duration>,
    /// 1 to 3. Extra tries happen only while [`Sent::No`].
    pub max_connects: u8,
    /// Whether [`Translator::recover`](crate::Translator::recover) may send a second body.
    pub allow_recover: bool,
    /// Masked in every error.
    pub secrets: Vec<Secret>,
    /// Written by the client before the first write. Never goes back to false.
    /// Use [`mark_sent`](Self::mark_sent) and [`sent`](Self::sent).
    pub sent: AtomicBool,
    /// Sends that the provider turned away because it was too busy. See [`mark_busy`](Self::mark_busy).
    pub busy: AtomicU32,
    /// The provider's request ID.
    pub evidence: Evidence,
}

impl AttemptCx {
    /// One connection try, no idle limit, no second body, nothing sent.
    pub fn new(deadline: tokio::time::Instant) -> Self {
        Self {
            deadline,
            stream_idle: None,
            max_connects: 1,
            allow_recover: false,
            secrets: Vec::new(),
            sent: AtomicBool::new(false),
            busy: AtomicU32::new(0),
            evidence: Evidence::default(),
        }
    }

    /// Call this before the first write of every send. It also counts the send in
    /// [`evidence`](Self::evidence).
    pub fn mark_sent(&self) {
        self.sent.store(true, Ordering::SeqCst);
        self.evidence.count_send();
    }

    /// The whole answer to one send was that the provider is too busy, without any usage. Only
    /// the client may say so, and only after it has read that answer to its end.
    pub fn mark_busy(&self) {
        let _ = self.busy.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_add(1));
    }

    /// Whether the provider did nothing for this attempt although it was sent: every single
    /// send of it was turned away as in [`mark_busy`](Self::mark_busy).
    pub fn turned_away(&self) -> bool {
        let busy = self.busy.load(Ordering::SeqCst);
        busy > 0 && busy == self.evidence.sends()
    }

    /// The current answer.
    pub fn sent(&self) -> Sent {
        if self.sent.load(Ordering::SeqCst) { Sent::Maybe } else { Sent::No }
    }
}

/// The provider's own request ID, kept only if exactly one send had exactly one valid ID.
#[derive(Default)]
pub struct Evidence {
    sends: AtomicU32,
    replies: AtomicU32,
    id: OnceLock<(&'static str, String)>,
}

impl Evidence {
    /// A request is about to be written. [`AttemptCx::mark_sent`] does this.
    pub fn count_send(&self) {
        // Saturate, so that a wrap can never make many sends look like one.
        let _ = self.sends.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_add(1));
    }

    /// Reply headers arrived. Call it once per reply. `id` is `None` unless the caller found
    /// exactly one header with a valid ID that shares no text with a credential.
    pub fn observe(&self, provider: &'static str, id: Option<&str>) {
        let earlier =
            self.replies.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_add(1));
        if let (Ok(0), Some(id)) = (earlier, id) {
            let _ = self.id.set((provider, id.to_owned()));
        }
    }

    /// Sends counted so far.
    pub fn sends(&self) -> u32 {
        self.sends.load(Ordering::SeqCst)
    }

    /// (provider, ID), or `None` if a match would be ambiguous.
    pub fn request_id(&self) -> Option<(&'static str, &str)> {
        if self.sends() != 1 || self.replies.load(Ordering::SeqCst) != 1 {
            return None;
        }
        self.id.get().map(|(provider, id)| (*provider, id.as_str()))
    }
}

impl fmt::Debug for Evidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Evidence")
            .field("sends", &self.sends())
            .field("request_id", &self.request_id())
            .finish_non_exhaustive()
    }
}

/// A 2xx reply whose body is still arriving.
pub struct ProviderReply {
    /// Status and headers.
    pub head: ReplyHead,
    /// The rest.
    pub body: Box<dyn ProviderBody>,
}

impl fmt::Debug for ProviderReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderReply").field("head", &self.head).finish_non_exhaustive()
    }
}

/// A body in chunks.
pub trait ProviderBody: Send {
    /// `None` at a proven end. A cut-off body is an error, never an end.
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, GatewayError>>;
    /// Drop the connection unless the body ended cleanly.
    fn close(&mut self) -> BoxFuture<'_, ()>;
}

/// Sends requests to providers. Tests use a fake one.
pub trait ProviderClient: Send + Sync {
    /// Returns only 2xx. Other statuses are errors with a bounded, masked body.
    fn send<'a>(
        &'a self,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cx() -> AttemptCx {
        AttemptCx::new(tokio::time::Instant::now())
    }

    #[test]
    fn sent_never_goes_back() {
        let cx = cx();
        assert_eq!(cx.sent(), Sent::No);
        cx.mark_sent();
        cx.mark_sent();
        assert_eq!((cx.sent(), cx.evidence.sends()), (Sent::Maybe, 2));
    }

    #[test]
    fn one_send_that_may_be_billed_outweighs_all_that_were_turned_away() {
        let cx = cx();
        assert!(!cx.turned_away());
        cx.mark_sent();
        assert!(!cx.turned_away());
        cx.mark_busy();
        assert!(cx.turned_away());
        cx.mark_sent();
        assert!(!cx.turned_away());
        cx.mark_busy();
        assert!(cx.turned_away());
    }

    #[test]
    fn an_id_needs_exactly_one_send_and_one_reply() {
        let one = cx();
        one.evidence.observe("openai", Some("early"));
        assert_eq!(one.evidence.request_id(), None);
        one.mark_sent();
        assert_eq!(one.evidence.request_id(), Some(("openai", "early")));
        one.mark_sent();
        assert_eq!(one.evidence.request_id(), None);

        let twice = cx();
        twice.mark_sent();
        twice.evidence.observe("openai", None);
        twice.evidence.observe("openai", Some("late"));
        assert_eq!(twice.evidence.request_id(), None);
    }
}
