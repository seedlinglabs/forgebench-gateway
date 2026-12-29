//! A stream from its first output to its settlement.
//!
//! The order at the end is fixed: close the provider's connection, settle, write what the
//! translator held back, release the replica, the slot and the claim, and only then end the
//! client's stream. A client that sees a proper end can rely on the ledger. If the settlement
//! fails, the stream is cut instead.

use crate::admission::Held;
use crate::cuts::{Cuts, Tail};
use crate::gateway::{Core, Left, late};
use crate::guards::Rest;
use crate::partial::Partial;
use crate::tasks::{Running, Tasks};
use crate::watch::Watch;
use bytes::Bytes;
use gw_policy_rules::Lease;
use gw_types::{
    ClaimEnd, ErrorKind, GatewayError, Gone, Outcome, Proof, ProviderBody, ResponseWriter, State,
    StreamStage,
};
use gw_wire::observe::{Ending, Evidence};
use gw_wire::sse::TailBudget;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout_at};

/// Most bytes that are still taken in after the client left, if they are there already.
const READY: usize = 4 << 20;

/// The money and the connection. They are given up together.
struct Open {
    held: Held,
    body: Box<dyn ProviderBody>,
    watch: Watch,
}

impl Open {
    async fn settle(mut self, ending: Ending) -> Result<(), GatewayError> {
        self.body.close().await;
        self.held.finish(self.watch.end(ending)).await.map(drop)
    }
}

/// What to do once the buffer is written.
#[derive(Default)]
enum Next {
    #[default]
    Read,
    /// The provider's body ended and every stage accepted it. The bytes wait for the settlement.
    Complete(Vec<u8>),
    /// A stage refused the stream. True if the provider's body had already ended.
    Refused(GatewayError, bool),
    /// The provider's connection broke.
    Broken(GatewayError),
}

/// Whether the client got a complete stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Pumped {
    Whole,
    Cut,
}

/// A stream that failed before the client could be given anything.
pub(crate) struct Failed {
    pub error: GatewayError,
    pub lease: Option<Lease>,
    /// The error came from the provider client.
    pub by_client: bool,
    /// The error came from the settlement.
    pub settled: bool,
}

/// An open stream. Dropping it anywhere settles it with what was seen so far.
pub(crate) struct Live {
    core: Arc<Core>,
    open: Option<Open>,
    watch: Watch,
    stage: Box<dyn StreamStage>,
    cuts: Cuts,
    partial: Partial,
    /// The client left before the stream opened.
    left_early: bool,
    /// What came in the same read as an event that a stage refused.
    left: Bytes,
    rest: Rest,
    buffer: Vec<u8>,
    next: Next,
    /// The provider's request ID, for the log.
    upstream: Option<String>,
    running: Option<Running>,
}

impl Live {
    pub fn new(
        core: Arc<Core>,
        held: Held,
        body: Box<dyn ProviderBody>,
        stage: Box<dyn StreamStage>,
        watch: Watch,
        (cuts, partial): (Cuts, Partial),
        lease: Option<Lease>,
    ) -> Self {
        Self {
            upstream: held.upstream_id(),
            open: Some(Open { held, body, watch: watch.clone() }),
            watch,
            stage,
            cuts,
            partial,
            left_early: false,
            left: Bytes::new(),
            rest: Rest { lease, ..Rest::default() },
            buffer: Vec::new(),
            next: Next::Read,
            running: Some(core.tasks.enter()),
            core,
        }
    }

    /// Take over the slot and the claim.
    pub fn keep(&mut self, rest: Rest) {
        self.rest.slot = rest.slot;
        self.rest.claim = rest.claim;
    }

    /// Read until the client may have the first output. Until then a failure is a plain error
    /// response, and the pool can still try another replica.
    ///
    /// If the client leaves meanwhile, the stream is as good as open: [`pump`](Self::pump) ends it.
    pub async fn open(
        mut self,
        deadline: Instant,
        started: Instant,
        left: &Left,
    ) -> Result<Self, Failed> {
        loop {
            let read = async {
                match &mut self.open {
                    Some(open) => open.body.next().await,
                    None => Ok(None),
                }
            };
            let read = timeout_at(deadline, self.core.or_stop(read));
            let read = tokio::select! {
                biased;
                read = read => read,
                () = left.told() => {
                    self.left_early = true;
                    return Ok(self);
                }
            };
            let step = match read {
                Err(_) => return Err(self.abort(late(), true).await),
                // The reply contract holds output back. The client then learns of the break
                // from the stream itself.
                Ok(Err(error)) if self.watch.started() => Next::Broken(error),
                Ok(Err(error)) => return Err(self.abort(error, true).await),
                Ok(Ok(chunk)) => self.step(chunk),
            };
            let early = self.watch.failed() && !self.watch.opened();
            let step = match step {
                Next::Refused(error, _) if early => {
                    return Err(self.abort(error, false).await);
                }
                step => step,
            };
            if self.watch.opened() || !matches!(step, Next::Read) {
                self.next = step;
                if self.watch.opened()
                    && let Some(lease) = &mut self.rest.lease
                {
                    lease.observe(started.elapsed().as_secs_f64());
                }
                return Ok(self);
            }
        }
    }

    /// Run one chunk, or the end of the body, through every stage. Each event passes all of them
    /// before the next one, so the observer never knows more than the check behind it.
    fn step(&mut self, chunk: Option<Bytes>) -> Next {
        let Some(chunk) = chunk else {
            if self.watch.release()
                && let Err(error) = self.released(true)
            {
                return Next::Refused(error, true);
            }
            let mut tail = Vec::new();
            return match self.stage.finish(&mut tail) {
                Ok(_) => Next::Complete(tail),
                Err(error) => {
                    self.buffer.append(&mut tail);
                    Next::Refused(error, true)
                }
            };
        };
        let mut at = 0;
        while let Some(rest) = chunk.get(at..).filter(|rest| !rest.is_empty()) {
            let (used, _) = self.cuts.next(rest);
            at += used;
            let event = rest.get(..used).unwrap_or(rest);
            self.partial.feed(event);
            let fed = self.stage.feed(event, &mut self.buffer);
            if let Err(error) = fed.and_then(|()| self.released(false)) {
                self.left = chunk.slice(at.min(chunk.len())..);
                return Next::Refused(error, false);
            }
        }
        Next::Read
    }

    /// Bring the events that the reply contract held back through every stage, one by one.
    fn released(&mut self, mut more: bool) -> Result<(), GatewayError> {
        while more || self.watch.waiting() > 0 {
            more = false;
            self.stage.feed(&[], &mut self.buffer)?;
        }
        Ok(())
    }

    async fn abort(mut self, error: GatewayError, by_client: bool) -> Failed {
        let lease = self.rest.lease.take();
        let lost = by_client && error.kind == ErrorKind::ReplyRejected;
        let status = error.status.filter(|_| !lost);
        let outcome = Outcome { state: State::Failed, status, proof: Proof::Unknown };
        let mut failed = Failed { error, lease, by_client, settled: false };
        if let Some(Open { mut held, mut body, .. }) = self.open.take() {
            held.searched(self.partial.searched());
            body.close().await;
            if let Err(error) = held.finish(outcome).await {
                (failed.error, failed.settled) = (error, true);
            }
        }
        failed
    }

    /// Give the stream to the client.
    pub async fn pump(
        mut self: Box<Self>,
        head: Vec<(String, String)>,
        out: &mut dyn ResponseWriter,
    ) -> Pumped {
        if self.left_early {
            return self.leave(out).await;
        }
        if let Some(open) = &mut self.open {
            open.held.note_early().await;
        }
        if out.start(200, head).await.is_err() {
            return self.leave(out).await;
        }
        loop {
            if !self.buffer.is_empty() {
                if write(&self.core.tasks, out, &self.buffer).await.is_err() {
                    return self.leave(out).await;
                }
                self.buffer.clear();
            }
            match std::mem::take(&mut self.next) {
                Next::Read => {}
                Next::Complete(tail) => return self.complete(&tail, out).await,
                Next::Refused(error, ended) => return self.refuse(&error, ended, out).await,
                Next::Broken(error) => {
                    // The client calls a lost body a rejected reply, because it may be billed.
                    // For the stages the point is that the connection broke.
                    let error = GatewayError { kind: ErrorKind::Transport, status: None, ..error };
                    return self.fail(&error, Ending::Broken, out).await;
                }
            }
            let Some(open) = &mut self.open else { return Pumped::Cut };
            let read = tokio::select! {
                biased;
                () = self.core.tasks.stopped() => None,
                () = out.gone() => None,
                read = open.body.next() => Some(read),
            };
            self.next = match read {
                None => return self.leave(out).await,
                Some(Ok(chunk)) => self.step(chunk),
                Some(Err(error)) => Next::Broken(error),
            };
        }
    }

    /// Nobody reads any more. If the gateway stops, or the provider had broken the stream off
    /// before, only verified usage is charged and everything else stays pending. A client that
    /// left pays for what the provider had sent.
    async fn leave(mut self: Box<Self>, out: &mut dyn ResponseWriter) -> Pumped {
        let cut = out.cut();
        // A client also hangs up because it got an error. That is no choice of its own.
        let broken = self.partial.failed()
            || self.watch.failed()
            || matches!(self.next, Next::Broken(_) | Next::Refused(..));
        if broken {
            out.broke_off(self.upstream.as_deref());
        }
        if cut || self.core.tasks.stopping() || broken {
            let _ = self.settle(Ending::Cancelled).await;
            self.release().await;
            return Pumped::Cut;
        }
        if self.watch.decided() {
            self.interrupted(false).await; // The body had ended. Only the client missed that.
            return Pumped::Cut;
        }
        let core = self.core.clone();
        let call = self.open.as_ref().and_then(|open| open.held.call());
        let place =
            call.and_then(|call| core.readers.place(&core.settings.read_on, &call, &core.tasks));
        match place {
            // The client's connection doesn't wait for that. Its slot does, so that nobody can
            // start more by leaving.
            Some(place) => core.tasks.spawn(async move {
                self.running = None; // This task counts already, and as a settlement.
                let limit = Instant::now() + self.core.settings.read_on.limit;
                let tasks = self.core.tasks.clone();
                let whole = tokio::select! {
                    biased;
                    () = tasks.stopped() => false,
                    whole = timeout_at(limit, self.read_on()) => whole.unwrap_or(false),
                };
                self.interrupted(whole).await;
                drop(place);
            }),
            None => {
                self.take_ready().await;
                self.interrupted(false).await;
            }
        }
        Pumped::Cut
    }

    /// Bring one chunk through the stages for its numbers. Whatever a check refuses now, nobody
    /// sees it. False once the translator can't go on.
    fn note(&mut self, chunk: Option<Bytes>) -> bool {
        self.left = Bytes::new();
        self.buffer.clear();
        let next = self.step(chunk);
        self.buffer.clear();
        !matches!(next, Next::Refused(..)) && !self.watch.failed()
    }

    /// What has come in already, without waiting for more. A client can't make output free by
    /// leaving it unread.
    async fn take_ready(&mut self) {
        let mut left = READY;
        while left > 0
            && let Some(open) = &mut self.open
            && let Ok(Ok(chunk)) = timeout_at(Instant::now(), open.body.next()).await
        {
            left = left.saturating_sub(chunk.as_ref().map_or(READY, Bytes::len));
            if !self.note(chunk) {
                return;
            }
        }
    }

    /// Read to the end of the body. True if it came and the translator accepted it.
    async fn read_on(&mut self) -> bool {
        while let Some(open) = &mut self.open {
            match open.body.next().await {
                Ok(Some(chunk)) => {
                    if !self.note(Some(chunk)) {
                        return false;
                    }
                }
                Ok(None) => return self.note(None),
                Err(_) => return false,
            }
            if self.watch.proven() {
                return false; // Its last event is in. Don't wait for the connection to close.
            }
        }
        false
    }

    /// Close the provider's connection first, so that it can stop, and then settle.
    async fn interrupted(mut self: Box<Self>, whole: bool) {
        if let Some(Open { held, mut body, watch }) = self.open.take() {
            body.close().await;
            let ending = if whole { Ending::Clean(Evidence::default()) } else { Ending::Cancelled };
            let outcome = watch.end(ending);
            let known = matches!(outcome.proof, Proof::Final(_) | Proof::FinalUnits(_));
            match held.call().filter(|_| !known) {
                None => drop(self.core.tasks.run(held.finish(outcome)).await),
                Some(call) => drop(self.partial.settle(held, &call).await),
            }
        }
        self.release().await;
    }

    /// Settle on a task of its own, so that a disconnect during the settlement changes nothing.
    async fn settle(&mut self, ending: Ending) -> Result<(), GatewayError> {
        let Some(mut open) = self.open.take() else { return Ok(()) };
        open.held.searched(self.partial.searched());
        let done = self.core.tasks.run(open.settle(ending)).await;
        done.unwrap_or_else(|| Err(GatewayError::unavailable("Gateway budget unavailable")))
    }

    async fn release(&mut self) {
        let rest = std::mem::take(&mut self.rest);
        rest.release(&self.core.tasks, Some(ClaimEnd::CompleteWithoutReply)).await;
    }

    async fn complete(mut self: Box<Self>, tail: &[u8], out: &mut dyn ResponseWriter) -> Pumped {
        if self.settle(Ending::Clean(Evidence::default())).await.is_err() {
            out.broke_off(self.upstream.as_deref());
            self.release().await;
            return Pumped::Cut;
        }
        self.last(tail, out).await
    }

    /// The last bytes and the proper end. Everything is settled.
    async fn last(mut self: Box<Self>, bytes: &[u8], out: &mut dyn ResponseWriter) -> Pumped {
        let written = bytes.is_empty() || write(&self.core.tasks, out, bytes).await.is_ok();
        self.release().await;
        if written && out.end().await.is_ok() { Pumped::Whole } else { Pumped::Cut }
    }

    /// A stage refused the stream. If it was a check behind the observer, the provider's usage
    /// may still be on its way, so read a bounded rest without showing any of it.
    async fn refuse(
        mut self: Box<Self>,
        error: &GatewayError,
        ended: bool,
        out: &mut dyn ResponseWriter,
    ) -> Pumped {
        let ending = if self.watch.failed() {
            Ending::Failed
        } else if ended && self.watch.decided() {
            Ending::Clean(Evidence::default())
        } else {
            let left = std::mem::take(&mut self.left);
            let limit = Instant::now() + Duration::from_secs(TailBudget::SECONDS);
            let drained = tokio::select! {
                biased;
                () = self.core.tasks.stopped() => None,
                () = out.gone() => None,
                drained = timeout_at(limit, drain(&mut self.open, &mut *self.stage, &mut self.cuts, left, ended)) => drained.ok(),
            };
            drained.unwrap_or(Ending::Cancelled)
        };
        self.fail(error, ending, out).await
    }

    /// Tell the client in its own format if that is possible, else cut the connection.
    async fn fail(
        mut self: Box<Self>,
        error: &GatewayError,
        ending: Ending,
        out: &mut dyn ResponseWriter,
    ) -> Pumped {
        out.broke_off(self.upstream.as_deref());
        let mut last = Vec::new();
        self.stage.failure(error, &mut last);
        if self.settle(ending).await.is_err() || last.is_empty() {
            self.release().await;
            return Pumped::Cut;
        }
        self.last(&last, out).await;
        Pumped::Cut
    }
}

async fn write(tasks: &Tasks, out: &mut dyn ResponseWriter, bytes: &[u8]) -> Result<(), Gone> {
    tokio::select! {
        biased;
        result = out.chunk(bytes) => result,
        () = tasks.stopped() => Err(Gone),
    }
}

/// Read on for the usage. The refusal stands, and only the observer inside still cares.
async fn drain(
    open: &mut Option<Open>,
    stage: &mut dyn StreamStage,
    cuts: &mut Cuts,
    mut chunk: Bytes,
    ended: bool,
) -> Ending {
    let (mut tail, mut unread) = (Tail::new(), Vec::new());
    let Some(open) = open else { return Ending::Cancelled };
    if !open.watch.wanted(stage) {
        return Ending::Cancelled;
    }
    loop {
        while let waiting @ 1.. = open.watch.waiting() {
            let _ = stage.feed(&[], &mut unread);
            unread.clear();
            if open.watch.failed() {
                return Ending::Failed;
            }
            if !tail.take(waiting, true) {
                return Ending::Cancelled;
            }
        }
        while !chunk.is_empty() {
            let (used, ended) = cuts.next(&chunk);
            let event = chunk.split_to(used.clamp(1, chunk.len()));
            let _ = stage.feed(&event, &mut unread);
            unread.clear();
            if open.watch.failed() {
                return Ending::Failed;
            }
            if !tail.take(event.len(), ended) {
                return Ending::Cancelled;
            }
        }
        match if ended { Ok(None) } else { open.body.next().await } {
            Ok(Some(next)) => chunk = next,
            Ok(None) => {
                let _ = stage.finish(&mut unread);
                return Ending::Clean(Evidence::default());
            }
            Err(_) => return Ending::Broken,
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        let (open, rest) = (self.open.take(), std::mem::take(&mut self.rest));
        if open.is_none() && rest.is_empty() {
            return;
        }
        let (tasks, searches) = (self.core.tasks.clone(), self.partial.searched());
        self.core.tasks.spawn(async move {
            if let Some(mut open) = open {
                open.held.searched(searches);
                let _ = open.settle(Ending::Cancelled).await;
            }
            rest.release(&tasks, Some(ClaimEnd::CompleteWithoutReply)).await;
        });
    }
}
