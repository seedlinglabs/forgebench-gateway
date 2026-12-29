//! What a stream is worth whose client left before its end, and whether to read on without it.
//!
//! The rule is LiteLLM's (v1.115.1): the input and the output that arrived until then are charged,
//! and the rest of the hold goes back at once. A provider that generates on regardless is read to
//! its end first, because it charges for all of it.

use crate::admission::{Held, Settled};
use crate::tasks::{Settling, Tasks};
use gw_size::PieceCount;
use gw_types::{Call, GatewayError, JsonText, Operation, Searched, TokenUsage, Value};
use gw_wire::arrived::{Arrived, Seen};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

/// **The one table of who is read to the end after the client left.**
///
/// LiteLLM reads all three on. If the gateway closes the connection instead, a provider can stop,
/// and the client pays for what arrived. Bedrock doesn't stop.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ReadOn {
    /// Chat at Bedrock.
    pub bedrock: bool,
    /// Messages, at every provider.
    pub messages: bool,
    /// Responses, at every provider.
    pub responses: bool,
    /// Streams read on at the same moment. Any more are closed and charged for what arrived.
    pub most: usize,
    /// Longest time to read on. After it, the same.
    pub limit: Duration,
}

impl Default for ReadOn {
    fn default() -> Self {
        Self {
            bedrock: true,
            messages: false,
            responses: false,
            most: 100,
            limit: Duration::from_secs(600),
        }
    }
}

impl ReadOn {
    pub(crate) fn wants(&self, call: &Call) -> bool {
        match call.op {
            Operation::Chat => self.bedrock && call.family.0 == "bedrock",
            Operation::Messages => self.messages,
            Operation::Responses => self.responses,
            _ => false,
        }
    }
}

/// Counts the streams that are read on.
#[derive(Clone, Default)]
pub(crate) struct Readers(Arc<AtomicUsize>);

/// One place among them. It counts as a settlement, so a shutdown doesn't wait for its provider.
pub(crate) struct Place {
    readers: Readers,
    _settling: Settling,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.readers.0.fetch_sub(1, SeqCst);
    }
}

impl Readers {
    /// `None` if this call isn't read on, or if there are too many already.
    pub fn place(&self, rule: &ReadOn, call: &Call, tasks: &Tasks) -> Option<Place> {
        if !rule.wants(call) {
            return None;
        }
        let free = |now: usize| (now < rule.most).then_some(now + 1);
        self.0.fetch_update(SeqCst, SeqCst, free).ok()?;
        Some(Place { readers: self.clone(), _settling: tasks.settle_apart() })
    }
}

/// Everything a provider has sent so far, as numbers.
pub(crate) struct Partial {
    arrived: Arrived,
    text: PieceCount,
    thought: PieceCount,
    /// Characters of encrypted reasoning.
    sealed: u64,
    /// Reasoning that began and wasn't sealed yet.
    thinking: u64,
    /// Any began since the last count.
    thought_of: bool,
    events: u64,
    input: Option<u64>,
    /// What the provider said about its cache: read, written, and written for longer.
    cache: [Option<u64>; 3],
    /// The provider's last count. All of the above came after it.
    output: Option<u64>,
    opening: u64,
    failed: bool,
    /// Paid web searches, and the characters they brought in after the last input count.
    searches: u64,
    found: u64,
    /// Searches whose result hasn't come. At OpenAI it never does.
    unanswered: u64,
    /// See [`may_reason`].
    may_reason: bool,
}

impl Partial {
    pub fn new(call: &Call, may_reason: bool) -> Self {
        Self {
            arrived: Arrived::new(call.op, call.family),
            text: PieceCount::default(),
            thought: PieceCount::default(),
            sealed: 0,
            thinking: 0,
            thought_of: false,
            events: 0,
            input: None,
            cache: [None; 3],
            output: None,
            opening: 0,
            failed: false,
            searches: 0,
            found: 0,
            unanswered: 0,
            may_reason,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        self.arrived.feed(chunk, |seen| match seen {
            Seen::Text(piece) => self.text.add(piece),
            Seen::Thought(piece) => self.thought.add(piece),
            Seen::Thinks => (self.thinking, self.thought_of) = (self.thinking + 1, true),
            Seen::Sealed(n) => {
                self.sealed += n;
                self.thinking = self.thinking.saturating_sub(1);
            }
            Seen::Output => self.events += 1,
            Seen::Input(n) => {
                (self.input, self.found, self.cache) = (Some(n), 0, [None; 3]);
            }
            Seen::Cache { read, written, long } => self.cache = [read, written, long],
            Seen::Total(n) => {
                self.output = Some(n);
                (self.text, self.thought) = Default::default();
                (self.sealed, self.thinking, self.events) = (0, 0, 0);
                self.thought_of = false;
            }
            Seen::Opening(n) => self.opening = n,
            Seen::Search(true) => {
                (self.searches, self.unanswered) = (self.searches + 1, self.unanswered + 1);
            }
            Seen::Search(false) => {
                self.searches = self.searches.saturating_sub(1);
                self.unanswered = self.unanswered.saturating_sub(1);
            }
            Seen::Found(n) => {
                (self.found, self.unanswered) = (self.found + n, self.unanswered.saturating_sub(1));
            }
            Seen::Failed => self.failed = true,
        });
    }

    /// The provider itself broke this stream off.
    pub fn failed(&self) -> bool {
        self.failed
    }

    /// The provider's counters win. Without them, the input is the estimate of admission, and the
    /// output is all text that arrived, at least a token for each event that had any. Reasoning
    /// counts by its text or by its encrypted copy, whichever is longer. Found pages
    /// count by their encrypted copy. OpenAI doesn't show what it found, so that part is missing.
    /// Our own count of the output stops at the client's limit, because the reply does too.
    pub fn usage(&self, call: &Call) -> TokenUsage {
        // Base64 has 3 bytes in 4 characters, and a token has about 4 bytes.
        let sealed = self.sealed.saturating_mul(3) / 16;
        let thought = self.thought.written_tokens().max(sealed);
        let since = self.text.written_tokens().saturating_add(thought).max(self.events);
        let output = self.output.unwrap_or(0);
        let left = call.requested_output.map_or(u64::MAX, |most| most.saturating_sub(output));
        let found = self.found.saturating_mul(3) / 16;
        TokenUsage {
            prompt: self.input.unwrap_or(call.prompt_tokens).saturating_add(found),
            completion: output.saturating_add(since.min(left)).max(self.opening),
            cache_read: self.cache[0],
            cache_write: self.cache[1],
            cache_write_long: self.cache[2],
            reasoning: None,
            searches: u32::try_from(self.searches).ok(),
        }
    }

    /// Paid web searches that began. Anthropic shows what each of them found, so the length of
    /// it all bounds what the model read: a token has at least a byte.
    pub fn searched(&self) -> Searched {
        let read = self
            .input
            .filter(|_| self.unanswered == 0)
            .map(|input| input.saturating_add(self.found).saturating_add(self.text.bytes()));
        Searched { searches: self.searches, read }
    }

    /// Searches ran, and the stream doesn't show what they found.
    pub fn hides_found(&self) -> bool {
        self.searches > 0 && self.unanswered > 0
    }

    /// Whether the model may have reasoned more than [`usage`](Self::usage) counts. Messages and
    /// Responses say when it begins. Chat at OpenAI says nothing at all. A seal is only a guess at
    /// the size, so without any text it doesn't settle the question.
    pub fn hides_reasoning(&self, call: &Call) -> bool {
        let silent = self.thought == PieceCount::default();
        if call.op != Operation::Chat && self.events > 0 {
            return self.thinking > 0 || (self.thought_of && silent);
        }
        self.thinking > 0 || (self.may_reason && silent && self.output.is_none())
    }
}

impl Partial {
    /// Charge what arrived and give the rest of the hold back.
    pub async fn settle(&self, held: Held, call: &Call) -> Result<Settled, GatewayError> {
        let usage = self.usage(call);
        let unseen = self.hides_reasoning(call).then(|| {
            let most = call.requested_output.unwrap_or(call.completion_tokens);
            most.saturating_sub(usage.completion)
        });
        held.finish_interrupted(usage, unseen, self.hides_found()).await
    }
}

/// Whether this request can make its model reason. Only for the log, so an unknown model may.
pub(crate) fn may_reason(request: &JsonText, call: &Call) -> bool {
    let member = |name: &str| request.member_value(name).filter(|value| !value.is_null());
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let model = call.upstream_model.rsplit('/').next().unwrap_or_default();
    if call.op == Operation::Messages {
        let asked = member("thinking").and_then(|v| v.get("type").and_then(text));
        let quiet = model.starts_with("claude-3")
            || (model.starts_with("claude-") && model.contains("-4-"));
        return asked.map_or(!quiet, |kind| kind != "disabled");
    }
    let effort = member("reasoning_effort").as_ref().and_then(text);
    let effort = effort.or_else(|| member("reasoning")?.get("effort").and_then(text));
    let quiet = ["gpt-3", "gpt-4", "chatgpt-4"].iter().any(|name| model.starts_with(name));
    effort.map_or(!quiet, |effort| effort != "none")
}
