//! The stage between a provider's translator and everything that may hide or refuse its output.
//! It sees each byte before the client can, so settlement never depends on what a later stage did.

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
}

impl Watched {
    /// `tools` says whether the request declared any.
    pub fn new(inner: Box<dyn StreamStage>, call: &Call, tools: bool) -> (Self, Watch) {
        let watch = Watch(Arc::new(Mutex::new(Seen {
            observer: UsageObserver::new(call.op, call.family),
            ..Seen::default()
        })));
        let checked =
            !tools && call.op == Operation::Chat && CONTRACT_FAMILIES.contains(&call.family.0);
        let contract = checked.then(|| ReplyContract::new(false));
        (Self { inner, contract, watch: watch.clone(), raw: Vec::new() }, watch)
    }

    /// Hand on what the translator wrote. The observer sees it when the client may.
    fn pass(&mut self, last: bool, out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let start = out.len();
        let started = !self.raw.is_empty();
        let judged = self.judge(last, out);
        self.raw.clear();
        let mut seen = self.watch.lock();
        seen.started |= started;
        judged?;
        let new = out.get(start..).unwrap_or_default();
        if new.is_empty() {
            return Ok(());
        }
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
        if contract.released() {
            self.contract = None;
        }
        Ok(())
    }

    fn note(&self, result: Result<(), GatewayError>) -> Result<(), GatewayError> {
        if result.is_err() {
            self.watch.lock().failed = true;
        }
        result
    }
}

impl StreamStage for Watched {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        self.raw.clear();
        let read = self.inner.feed(chunk, &mut self.raw);
        // Events before a broken one are complete, so they count and the client gets them.
        let passed = self.pass(false, out);
        self.note(passed.and(read))
    }

    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        self.raw.clear();
        let outcome = self.inner.finish(&mut self.raw).and_then(|outcome| {
            self.pass(true, out)?;
            Ok(outcome)
        });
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
