//! The stage between a provider's translator and everything that may hide or refuse its output.
//! It sees each byte before the client can, so settlement never depends on what a later stage did.

use crate::cuts::Cuts;
use gw_types::{Call, GatewayError, Operation, Outcome, Proof, State, StreamStage};
use gw_wire::contract::{ReplyContract, Verdict, violation_error};
use gw_wire::observe::{Ending, UsageObserver};
use gw_wire::sse::SseEvents;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

#[derive(Default)]
struct Seen {
    observer: Option<UsageObserver>,
    /// The translator wrote something, even if the reply contract still holds it back.
    started: bool,
    /// The client may get the first output. Until then it can still get a plain error.
    opened: bool,
    /// The translator refused the stream, not a later stage.
    failed: bool,
    /// A later stage handed on what it got. One that needs nothing more stops doing that.
    asked: bool,
    /// [`Watch::wanted`] is asking.
    asking: bool,
    /// The reply contract still holds everything back.
    held: bool,
    /// The provider's body has ended. What is held may go now.
    ending: bool,
    /// Bytes of the next released event that nobody has seen yet.
    waiting: usize,
    /// The provider's body ended by itself and the translator accepted it.
    outcome: Option<Outcome>,
}

/// What settlement knows about a stream. Shared with the [`Watched`] stage.
#[derive(Clone)]
pub(crate) struct Watch(Arc<Mutex<Seen>>);

impl Watch {
    fn lock(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn started(&self) -> bool {
        self.lock().started
    }

    pub fn opened(&self) -> bool {
        self.lock().opened
    }

    pub fn failed(&self) -> bool {
        self.lock().failed
    }

    /// Whether the stages behind the observer still want to know the usage. After a refusal by
    /// one of our own checks they do. If the reply made no sense at all, nothing that follows
    /// may count.
    pub fn wanted(&self, stage: &mut dyn StreamStage) -> bool {
        (self.lock().asked, self.lock().asking) = (false, true);
        let _ = stage.feed(&[], &mut Vec::new());
        self.lock().asking = false;
        self.lock().asked
    }

    /// The length of the next event that the contract released, or 0. An empty chunk brings it
    /// through all stages. One at a time, because the check behind the observer can refuse it.
    pub fn waiting(&self) -> usize {
        self.lock().waiting
    }

    /// The provider's body has ended. True if the contract still held the stream back. An empty
    /// chunk then releases it, and all of it has to go through before the stages may finish.
    pub fn release(&self) -> bool {
        let mut seen = self.lock();
        seen.ending = seen.held;
        seen.held
    }

    /// The translator has judged the whole body.
    pub fn decided(&self) -> bool {
        self.lock().outcome.is_some()
    }

    /// The stream has said everything, and its usage may be charged.
    pub fn proven(&self) -> bool {
        self.lock().observer.as_ref().is_some_and(UsageObserver::proven)
    }

    /// Close the books. A verdict of the translator stands. Without one, the usage seen so far
    /// decides, by the rules for this kind of ending.
    pub fn end(&self, ending: Ending) -> Outcome {
        let mut seen = self.lock();
        if let Some(outcome) = seen.outcome {
            return outcome;
        }
        let unknown =
            Outcome { state: State::Interrupted, status: Some(200), proof: Proof::Unknown };
        let outcome = match seen.observer.take() {
            // Python has no observer yet, so an early end is an ordinary failure.
            Some(observer) if seen.opened => observer.end(ending).outcome(Some(200)),
            _ => unknown,
        };
        seen.outcome = Some(outcome);
        outcome
    }
}

/// The families whose Chat replies Python checks against the request (`OpenAIChatSender`).
pub(crate) const CONTRACT_FAMILIES: [&str; 14] = [
    "openai",
    "openrouter",
    "vultr",
    "xai",
    "groq",
    "deepseek",
    "mistral",
    "moonshot",
    "minimax",
    "zai",
    "nvidia",
    "together_ai",
    "sarvam",
    "openai_compatible",
];

/// A translator's stream with the reply contract and the usage observer attached.
pub(crate) struct Watched {
    inner: Box<dyn StreamStage>,
    contract: Option<ReplyContract>,
    watch: Watch,
    raw: Vec<u8>,
    /// What the contract released, from `at` on not yet handed on.
    released: Vec<u8>,
    at: usize,
    /// What the translator said after the released events, or about the whole body.
    then: Option<Result<Option<Outcome>, GatewayError>>,
}

impl Watched {
    /// `tools` says whether the request declared any.
    pub fn new(inner: Box<dyn StreamStage>, call: &Call, tools: bool) -> (Self, Watch) {
        let checked =
            !tools && call.op == Operation::Chat && CONTRACT_FAMILIES.contains(&call.family.0);
        let watch = Watch(Arc::new(Mutex::new(Seen {
            observer: UsageObserver::new(call.op, call.family),
            held: checked,
            ..Seen::default()
        })));
        let contract = checked.then(|| ReplyContract::new(false));
        let stage = Self {
            inner,
            contract,
            watch: watch.clone(),
            raw: Vec::new(),
            released: Vec::new(),
            at: 0,
            then: None,
        };
        (stage, watch)
    }

    /// Hand on what the translator wrote. The observer sees it when the client may.
    fn pass(&mut self, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if self.contract.is_some() {
            self.hold(false)?;
            return self.next(out);
        }
        let start = out.len();
        out.append(&mut self.raw);
        self.see(out.get(start..).unwrap_or_default())
    }

    /// Give the contract what the translator wrote. What it releases waits for [`next`](Self::next).
    fn hold(&mut self, last: bool) -> Result<(), GatewayError> {
        let started = !self.raw.is_empty();
        let mut released = std::mem::take(&mut self.released);
        let judged = self.judge(last, &mut released);
        self.released = released;
        self.raw.clear();
        let mut seen = self.watch.lock();
        seen.started |= started;
        seen.held = self.contract.is_some() && !last;
        judged
    }

    /// Hand on one of the events that the contract released.
    fn next(&mut self, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let rest = self.released.get(self.at..).unwrap_or_default();
        let (length, _) = Cuts::lines().next(rest);
        let event = rest.get(..length).unwrap_or(rest);
        out.extend_from_slice(event);
        self.at += length;
        let seen = self.see(event);
        let rest = self.released.get(self.at..).unwrap_or_default();
        let (waiting, _) = Cuts::lines().next(rest);
        if waiting == 0 {
            self.released = Vec::new();
            self.at = 0;
        }
        self.watch.lock().waiting = waiting;
        seen
    }

    fn see(&self, new: &[u8]) -> Result<(), GatewayError> {
        if new.is_empty() {
            return Ok(());
        }
        let mut seen = self.watch.lock();
        seen.started = true;
        seen.opened = true;
        match &mut seen.observer {
            Some(observer) => observer.feed(new),
            None => Ok(()),
        }
    }

    /// The contract sees one event at a time, so its verdict doesn't depend on how the network
    /// cut the stream. Once it releases the stream nothing can be unsent, and it is done.
    fn judge(&mut self, last: bool, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let Some(contract) = &mut self.contract else {
            out.extend_from_slice(&self.raw);
            return Ok(());
        };
        let start = out.len();
        let mut verdict = Verdict::Hold;
        let mut events = SseEvents::new();
        events.feed(&self.raw, |frame| {
            if verdict != Verdict::Reject {
                verdict = contract.feed(frame.raw, out);
            }
        })?;
        if let Some(tail) = events.finish()
            && verdict != Verdict::Reject
        {
            verdict = contract.feed(&tail, out);
        }
        if verdict == Verdict::Reject {
            out.truncate(start);
            return Err(violation_error());
        }
        if last {
            contract.finish(out);
        }
        if last || contract.released() {
            self.contract = None;
        }
        Ok(())
    }

    /// An empty chunk: a question, or a call for the next event that waits.
    fn go_on(&mut self, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        {
            let mut seen = self.watch.lock();
            if seen.asking {
                seen.asked = true;
                return Ok(());
            }
        }
        if self.contract.is_some() && self.watch.lock().ending {
            // The end of the body can still bring a last event, and the contract judges it
            // together with what it holds.
            self.raw.clear();
            let ended = self.inner.finish(&mut self.raw).and_then(|outcome| {
                self.hold(true)?;
                Ok(outcome)
            });
            let outcome = self.note(ended)?;
            self.then = Some(Ok(Some(outcome)));
        }
        let passed = self.next(out);
        if passed.is_ok()
            && self.watch.waiting() == 0
            && let Some(Err(error)) = self.then.take_if(|then| then.is_err())
        {
            return self.note(Err(error));
        }
        self.note(passed)
    }

    fn note<T>(&self, result: Result<T, GatewayError>) -> Result<T, GatewayError> {
        if result.is_err() {
            self.watch.lock().failed = true;
        }
        result
    }
}

impl StreamStage for Watched {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        if chunk.is_empty() {
            return self.go_on(out);
        }
        self.raw.clear();
        let read = self.inner.feed(chunk, &mut self.raw);
        // Events before a broken one are complete, so they count and the client gets them.
        let passed = self.pass(out);
        if passed.is_ok() && self.watch.waiting() > 0 {
            self.then = read.is_err().then(|| read.map(|()| None));
            return Ok(());
        }
        self.note(passed.and(read))
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        let outcome = match self.then.take() {
            Some(Ok(Some(outcome))) => Ok(outcome),
            Some(Err(error)) => Err(error),
            _ => {
                self.raw.clear();
                self.inner.finish(&mut self.raw).and_then(|outcome| {
                    self.pass(out)?;
                    Ok(outcome)
                })
            }
        };
        match outcome {
            Ok(outcome) => {
                let mut seen = self.watch.lock();
                seen.opened = true;
                seen.outcome = Some(outcome);
                Ok(outcome)
            }
            Err(error) => {
                self.watch.lock().failed = true;
                Err(error)
            }
        }
    }

    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        let start = out.len();
        self.raw.clear();
        self.inner.failure(error, &mut self.raw);
        if self.judge(true, out).is_ok()
            && let Some(last) = out.get(start..).filter(|last| !last.is_empty())
        {
            // An error event is part of the stream, so it counts in the outcome too.
            let mut seen = self.watch.lock();
            seen.opened = true;
            if let Some(observer) = &mut seen.observer {
                let _ = observer.feed(last);
            }
        }
    }
}
