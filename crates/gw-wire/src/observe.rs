//! Decides, from what a provider sent, how a call ended and which usage may be charged.
//!
//! [`UsageObserver`] reads a stream in the client's base format. [`buffered`] reads a complete
//! reply. Both only watch. Neither changes nor holds back a byte.

use crate::markers::{MARKERS, found};
use crate::scan::{Want, project, some};
use crate::searches::{
    MESSAGE_SEARCHES, RESPONSE_COUNT, RESPONSE_ITEMS, in_message, in_response, tool_ran,
};
use crate::sse::{SseEvents, SseFrame};
use crate::usage::{
    CacheSplit, Counts, ResponsesDetails, cache_split, chat_counts, final_chat_usage,
    message_usage, responses_details, responses_usage, valid_message, valid_message_input,
    verified_response_usage,
};
use gw_types::{Family, GatewayError, Operation, Outcome, Proof, State, TokenUsage, Value};

/// Usage as it was reported.
#[derive(Clone, PartialEq, Debug)]
pub enum Usage {
    /// The Chat `usage` object without any check.
    Chat(Value),
    /// Messages and Responses counters.
    Counts(Counts),
}

/// The end of one reply, before money rules turn it into an [`Outcome`].
#[derive(Clone, PartialEq, Debug)]
pub struct Observed {
    /// How it ended.
    pub state: State,
    /// For metering. Not proof.
    pub usage: Option<Usage>,
    /// The counters may be charged.
    pub verified: bool,
    /// Verified Messages replies only. `None` if unavailable or conflicting.
    pub cache_split: Option<CacheSplit>,
    /// Verified Responses replies only. `None` if unavailable or impossible.
    pub details: Option<ResponsesDetails>,
    /// Web searches that the provider charges for. `None` if it doesn't tell. For Chat always.
    pub searches: Option<u64>,
}

impl Observed {
    /// What settlement may use. Anything that isn't fully verified is [`Proof::Unknown`].
    pub fn proof(&self) -> Proof {
        let counts = match &self.usage {
            Some(Usage::Chat(usage)) => chat_counts(usage),
            // Cache counts that contradict each other earn no lower price.
            Some(Usage::Counts(counts))
                if self.cache_split.or(self.details.map(|_| CacheSplit::Absent)).is_none() =>
            {
                Some(Counts {
                    cache_read: None,
                    cache_write: None,
                    cache_write_1h: None,
                    ..*counts
                })
            }
            Some(Usage::Counts(counts)) => Some(*counts),
            None => None,
        };
        counts.filter(|_| self.verified).map_or(Proof::Unknown, |c| {
            Proof::Final(TokenUsage {
                searches: self.searches.and_then(|n| u32::try_from(n).ok()),
                ..c.into()
            })
        })
    }

    /// The outcome with the provider's status.
    pub fn outcome(&self, status: Option<u16>) -> Outcome {
        Outcome { state: self.state, status, proof: self.proof() }
    }
}

/// What a translator knows after the provider's stream ended by itself.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Evidence {
    /// It verified the raw counters and the end of the provider's own format.
    pub usage_final: bool,
    /// Verified Chat usage that is not in the client's stream.
    pub private_usage: Option<Value>,
}

/// Why no further chunk will come.
#[derive(Clone, PartialEq, Debug)]
pub enum Ending {
    /// The body ended by itself. Streams that need no translator pass the default evidence.
    Clean(Evidence),
    /// The provider's connection broke or stayed idle too long.
    Broken,
    /// A stage of the gateway refused the stream.
    Failed,
    /// The client left or the gateway stopped reading.
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wire {
    Chat,
    Messages,
    Responses,
}

const COUNTS: Want = Want::Of(&[
    ("input_tokens", Want::Leaf),
    ("output_tokens", Want::Leaf),
    ("total_tokens", Want::Leaf),
    ("cache_read_input_tokens", Want::Leaf),
    ("cache_creation_input_tokens", Want::Leaf),
    (
        "cache_creation",
        Want::Of(&[
            ("ephemeral_5m_input_tokens", Want::Leaf),
            ("ephemeral_1h_input_tokens", Want::Leaf),
        ]),
    ),
    (
        "input_tokens_details",
        Want::Of(&[
            ("cached_tokens", Want::Leaf),
            ("cache_write_tokens", Want::Leaf),
            (
                "cache_write_tokens_details",
                Want::Of(&[("ttl_30m_tokens", Want::Leaf), ("ttl_12h_tokens", Want::Leaf)]),
            ),
        ]),
    ),
    (
        "output_tokens_details",
        Want::Of(&[("reasoning_tokens", Want::Leaf), ("thinking_tokens", Want::Leaf)]),
    ),
    MESSAGE_SEARCHES,
]);
const CHAT: Want = Want::Of(&[
    ("type", Want::Leaf),
    ("error", Want::Stub),
    ("choices", Want::Stub),
    ("usage", Want::All),
]);
const MESSAGES: Want = Want::Of(&[
    ("type", Want::Leaf),
    ("error", Want::Stub),
    ("usage", COUNTS),
    ("message", Want::Of(&[("usage", COUNTS)])),
    ("content_block", Want::Of(&[("type", Want::Leaf)])),
    ("delta", Want::Of(&[("stop_reason", Want::Leaf)])),
]);
const RESPONSES: Want = Want::Of(&[
    ("type", Want::Leaf),
    ("error", Want::Stub),
    ("usage", COUNTS),
    (
        "response",
        Want::Of(&[
            ("status", Want::Leaf),
            ("error", Want::Stub),
            ("incomplete_details", Want::Stub),
            ("usage", COUNTS),
            RESPONSE_COUNT,
            RESPONSE_ITEMS,
        ]),
    ),
]);

/// Watches one stream. Give it every event, including those hidden from the client later.
#[derive(Debug)]
pub struct UsageObserver {
    wire: Wire,
    family: Family,
    events: SseEvents,
    /// Chat: the last report. Messages: the merged snapshots.
    usage: Option<Value>,
    counts: Option<Counts>,
    usage_final: bool,
    /// A report was already seen where only one may come.
    reported: bool,
    input_seen: bool,
    cache_split: Option<CacheSplit>,
    details: Option<ResponsesDetails>,
    /// The provider ran a tool of its own, such as a web search.
    tool_ran: bool,
    searches: Option<u64>,
    terminal: bool,
    failed: bool,
    stream_error: bool,
    incomplete: bool,
}

impl UsageObserver {
    /// `None` for an operation that has no event stream of its own.
    pub fn new(op: Operation, family: Family) -> Option<Self> {
        let wire = match op {
            Operation::Chat => Wire::Chat,
            Operation::Messages => Wire::Messages,
            Operation::Responses => Wire::Responses,
            _ => return None,
        };
        Some(Self {
            wire,
            family,
            events: SseEvents::new(),
            usage: None,
            counts: None,
            usage_final: false,
            reported: false,
            input_seen: false,
            cache_split: None,
            details: None,
            tool_ran: false,
            searches: None,
            terminal: false,
            failed: false,
            stream_error: false,
            incomplete: false,
        })
    }

    /// Watch one chunk, cut anywhere. After an error, end with
    /// [`Ending::Failed`].
    pub fn feed(&mut self, chunk: &[u8]) -> Result<(), GatewayError> {
        if self.events.only_whole(chunk) && self.quiet(chunk) {
            return Ok(());
        }
        // Lend the buffer out, so the events can change the rest of `self`.
        let mut events = std::mem::take(&mut self.events);
        let result = events.feed(chunk, |frame| self.observe(frame));
        self.events = events;
        result
    }

    /// Watch one complete event, for a caller that already split them. Don't mix it with
    /// [`feed`](Self::feed) inside an event.
    pub fn observe(&mut self, frame: SseFrame<'_>) {
        if !self.quiet(frame.raw) {
            self.read(frame);
        }
    }

    /// True if reading these complete events could not change anything. A name that matters
    /// is either in the raw bytes or has an escape in it: joining `data:` lines inserts a line
    /// end, which no JSON string may contain.
    fn quiet(&self, raw: &[u8]) -> bool {
        let m = &*MARKERS;
        let settled = match self.wire {
            // Any later object invalidates a final report.
            Wire::Chat => self.usage_final || found(&m.done, raw),
            Wire::Messages => found(&m.message, raw) || found(&m.server_tool, raw),
            Wire::Responses => self.terminal || m.terminal.iter().any(|name| found(name, raw)),
        };
        let usage = || {
            if self.usage_final { found(&m.usage, raw) } else { m.reports_usage(raw) }
        };
        !settled && !found(&m.error, raw) && !found(&m.escape, raw) && !usage()
    }

    fn read(&mut self, frame: SseFrame<'_>) {
        let Some(data) = frame.data().filter(|d| !d.is_empty()) else { return };
        if *data == *b"[DONE]" {
            self.terminal |= self.wire == Wire::Chat;
            return;
        }
        if self.wire == Wire::Responses && self.terminal {
            // A terminal snapshot must be the last data event.
            self.usage_final = false;
        }
        let want = match self.wire {
            Wire::Chat => &CHAT,
            Wire::Messages => &MESSAGES,
            Wire::Responses => &RESPONSES,
        };
        let Some(event) = project(&data, want) else { return };
        if event.as_object().is_none_or(<[_]>::is_empty) {
            return;
        }
        let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
        if kind == "error" || event.get("error").is_some() {
            self.failed = true;
            self.stream_error = true;
        }
        match self.wire {
            Wire::Chat => self.chat(&event),
            Wire::Messages => self.messages(&event, kind),
            Wire::Responses => self.responses(&event, kind),
        }
    }

    fn chat(&mut self, event: &Value) {
        self.usage_final = false;
        let Some(usage) = some(event.get("usage")) else { return };
        if matches!(self.family.0, "openai" | "azure") {
            // Even a malformed report makes a later one ambiguous.
            self.usage_final = !self.reported && !self.terminal && final_chat_usage(event, usage);
            self.reported = true;
        }
        if usage.as_object().is_some_and(|u| !u.is_empty()) {
            self.usage = Some(usage.clone());
        }
    }

    fn responses(&mut self, event: &Value, kind: &str) {
        self.reported |= some(event.get("usage")).is_some();
        let response = event.get("response");
        if matches!(kind, "response.completed" | "response.failed" | "response.incomplete") {
            self.usage_final = matches!(self.family.0, "openai" | "azure")
                && !self.terminal
                && !self.reported
                && response.is_some_and(|r| verified_response_usage(r, kind));
            self.terminal = true;
            self.failed |= kind == "response.failed";
            self.incomplete = kind == "response.incomplete";
            self.details = response
                .and_then(|r| r.get("usage"))
                .filter(|_| self.usage_final)
                .and_then(responses_details);
            self.counts = responses_usage(event);
            self.searches = response.and_then(in_response);
        } else if kind != "response.in_progress" {
            self.reported |= response.and_then(|r| some(r.get("usage"))).is_some();
        }
    }

    fn messages(&mut self, event: &Value, kind: &str) {
        let (start, delta) = (kind == "message_start", kind == "message_delta");
        self.terminal |= kind == "message_stop";
        let block = event.get("content_block").and_then(|block| block.get("type"));
        self.tool_ran |= kind == "content_block_start"
            && block.and_then(Value::as_str) == Some("server_tool_use");
        self.input_seen &= !start;
        if start || delta || event.get("usage").is_some() {
            self.usage_final = false;
        }
        let source = if start { event.get("message") } else { Some(event) };
        let usage = source.and_then(|s| s.get("usage"));
        let Some((usage, snapshot)) = usage.and_then(|u| Some((u, u.as_object()?))) else {
            return;
        };
        // Output is cumulative. Input and cache counters come with the first event.
        let mut merged = self.usage.take().unwrap_or_else(|| Value::Object(Vec::new()));
        let fresh = merged.as_object().is_none_or(<[_]>::is_empty);
        // Only what a tool found at the provider adds input after the start, and never takes any.
        let searched = self.tool_ran || some(usage.get("server_tool_use")).is_some();
        let (mut revised, mut grew) = (false, false);
        for key in ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"] {
            let (Some(old), Some(new)) = (merged.get(key), usage.get(key)) else { continue };
            if !same(old, new) {
                let more =
                    matches!((old.as_u64(), new.as_u64()), (Some(old), Some(new)) if new > old);
                (revised, grew) = (revised || !(searched && more), true);
            }
        }
        for (key, value) in snapshot {
            merged.set(key, value.clone());
        }
        if start {
            self.input_seen = fresh && valid_message_input(usage);
            if self.input_seen {
                self.cache_split = cache_split(usage);
            }
        } else if delta {
            // A later event can't revise an input count that was already reported.
            self.input_seen &= !revised;
            if let Some(old) = self.cache_split
                && merged.get("cache_creation").is_some()
            {
                let new = cache_split(&merged);
                let grew = grew && !revised;
                self.cache_split =
                    new.filter(|new| grew || old == CacheSplit::Absent || old == *new);
            }
            let reason = event.get("delta").and_then(|d| d.get("stop_reason"));
            // The opening output count never replaces a missing final one.
            self.usage_final = matches!(self.family.0, "anthropic" | "anthropic_compatible")
                && self.input_seen
                && reason.and_then(Value::as_str).is_some_and(|s| !blank(s))
                && usage.get("output_tokens").and_then(Value::as_u64).is_some()
                && valid_message_input(&merged);
        } else {
            self.input_seen = false;
        }
        self.usage = Some(merged);
    }

    /// The last event was seen, and the usage is final whatever happens to the connection.
    pub fn proven(&self) -> bool {
        self.terminal && self.usage_final && !self.stream_error
    }

    /// Close the books. The proof is final only if the rules of the format were kept.
    pub fn end(mut self, ending: Ending) -> Observed {
        match ending {
            Ending::Clean(evidence) => self.ended(evidence),
            // The client of an OpenAI-format Chat stream gets an error event when the connection
            // breaks, so usage reported before that is not final. The other Chat families only
            // have proof after a clean end. Cohere never has any, and its stream just stops.
            Ending::Broken
                if self.wire == Wire::Chat
                    && !translated_chat(self.family)
                    && self.family.0 != "cohere" =>
            {
                self.failed = true;
                self.stream_error = true;
            }
            Ending::Broken | Ending::Failed => {
                self.stream_error |= self.wire == Wire::Responses && self.family.0 == "azure";
            }
            Ending::Cancelled => {}
        }
        let searches = match self.wire {
            Wire::Chat => None,
            Wire::Responses => self.searches,
            Wire::Messages => {
                self.usage.as_ref().and_then(|usage| in_message(usage, self.tool_ran))
            }
        };
        let usage = match self.wire {
            Wire::Chat => self.usage.map(Usage::Chat),
            Wire::Responses => self.counts.map(Usage::Counts),
            Wire::Messages => {
                message_usage(self.usage.as_ref(), self.usage_final && !self.stream_error)
                    .map(Usage::Counts)
            }
        };
        let verified = self.usage_final
            && usage.is_some()
            && !self.stream_error
            && (self.wire != Wire::Chat || self.family.0 != "azure" || self.terminal);
        Observed {
            state: if self.failed {
                State::Failed
            } else if self.incomplete {
                State::Incomplete
            } else if self.terminal {
                State::Complete
            } else {
                State::Interrupted
            },
            usage,
            verified,
            cache_split: self.cache_split.filter(|_| verified && self.terminal),
            details: self.details.filter(|_| verified),
            searches: searches.filter(|_| verified),
        }
    }

    fn ended(&mut self, evidence: Evidence) {
        let tail = self.events.finish();
        let whole = tail.is_none();
        match self.wire {
            // Vertex also serves partner models, so `[DONE]` and plausible counters are not
            // enough. The translator has to vouch for them.
            Wire::Chat if translated_chat(self.family) && self.terminal && whole => {
                self.usage_final = evidence.usage_final;
                if self.usage_final && self.usage.is_none() {
                    self.usage = evidence.private_usage;
                }
            }
            Wire::Responses if self.family.0 == "openai_compatible_responses" => {
                self.usage_final = self.terminal && whole && !self.reported && evidence.usage_final;
            }
            _ => {}
        }
        if let Some(raw) = tail {
            let frame = SseFrame { raw: &raw };
            self.observe(frame);
            // Read an unterminated last event, but never trust it.
            if self.usage_final
                && frame.data().and_then(|d| project(&d, &Want::Stub)).is_some_and(|event| {
                    event.as_object().is_some_and(|members| !members.is_empty())
                })
            {
                self.usage_final = false;
            }
        }
    }
}

/// Chat families whose own format is translated by a stage that checks the raw counters.
fn translated_chat(family: Family) -> bool {
    matches!(family.0, "gemini" | "vertex" | "vertex_express" | "anthropic" | "bedrock")
}

/// Python's `==` for two counters: `1`, `1.0` and `True` are equal.
fn same(a: &Value, b: &Value) -> bool {
    let number = |v: &Value| match v {
        Value::Bool(b) => Some(f64::from(u8::from(*b))),
        Value::Number(n) => Some(n.as_f64()),
        _ => None,
    };
    match (a.as_u64(), b.as_u64()) {
        (Some(a), Some(b)) => a == b,
        _ => match (number(a), number(b)) {
            (Some(a), Some(b)) => a == b,
            _ => a == b,
        },
    }
}

/// Python's `not text.strip()`. It also strips four separators Rust doesn't call whitespace.
fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || matches!(c, '\u{1c}'..='\u{1f}'))
}

/// The `usage` member of a buffered reply, from its raw text. Like Python it accepts `NaN`, infinities
/// and half a surrogate pair: they spoil the reply, but not the counters beside them.
pub fn usage_value(raw: &[u8]) -> Option<Value> {
    project(raw, &Want::All)
}

/// The end of a complete 2xx reply. `body` is the provider's JSON, or for Chat the body in
/// the client's format. Count endpoints report no usage.
pub fn buffered(op: Operation, family: Family, body: &Value) -> Observed {
    let usage = body.get("usage").filter(|u| u.as_object().is_some());
    let mut seen = Observed {
        state: State::Complete,
        usage: None,
        verified: false,
        cache_split: None,
        details: None,
        searches: None,
    };
    match op {
        Operation::Chat => {
            seen.usage = usage.cloned().map(Usage::Chat);
            seen.verified = seen.usage.is_some();
        }
        Operation::Messages => {
            let verified = usage.is_some_and(valid_message);
            seen.usage = message_usage(usage, verified).map(Usage::Counts);
            seen.verified = verified && seen.usage.is_some();
            seen.cache_split = usage.filter(|_| verified).and_then(cache_split);
            seen.searches = usage.and_then(|usage| in_message(usage, tool_ran(body)));
        }
        Operation::Responses | Operation::Compact => {
            // A compaction reply has no status. Its adapter checks the finished window.
            let absent = (op == Operation::Compact).then_some("completed");
            let status = body.get("status").map_or(absent, Value::as_str);
            let (state, kind) = match status {
                Some("completed") => (State::Complete, "response.completed"),
                Some("failed") => (State::Failed, "response.failed"),
                Some("incomplete") => (State::Incomplete, "response.incomplete"),
                _ => (State::Interrupted, ""),
            };
            seen.state = state;
            seen.usage = responses_usage(body).map(Usage::Counts);
            seen.verified = seen.usage.is_some()
                && body.get("response").is_none()
                && verified_response_usage(body, kind);
            seen.details = usage
                .filter(|_| seen.verified && matches!(family.0, "openai" | "azure"))
                .and_then(responses_details);
            seen.searches = in_response(body);
        }
        _ => {}
    }
    seen
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end(op: Operation, family: &'static str, events: &[&str], ending: Ending) -> Observed {
        let mut observer = UsageObserver::new(op, Family(family)).unwrap();
        for event in events {
            observer.feed(format!("data: {event}\n\n").as_bytes()).unwrap();
        }
        observer.end(ending)
    }

    fn clean() -> Ending {
        Ending::Clean(Evidence::default())
    }

    const START: &str =
        r#"{"type":"message_start","message":{"usage":{"input_tokens":4,"output_tokens":1}}}"#;
    const STOP: &str = r#"{"type":"message_stop"}"#;

    #[test]
    fn a_revised_input_count_is_never_charged() {
        let run = |usage: &str| {
            let delta = format!(
                r#"{{"type":"message_delta","delta":{{"stop_reason":"end_turn"}},"usage":{usage}}}"#
            );
            end(Operation::Messages, "anthropic", &[START, &delta, STOP], clean()).proof()
        };
        let charged = |input| {
            let counts = Counts { prompt: input, completion: 9, ..Counts::default() };
            Proof::Final(TokenUsage { searches: Some(0), ..counts.into() })
        };
        assert_eq!(run(r#"{"output_tokens":9}"#), charged(4));
        assert_eq!(run(r#"{"input_tokens":4,"output_tokens":9}"#), charged(4));
        assert_eq!(run(r#"{"input_tokens":5,"output_tokens":9}"#), Proof::Unknown);
        assert_eq!(run("{}"), Proof::Unknown);
    }

    #[test]
    fn a_chat_report_counts_once_and_only_at_the_end() {
        const REPORT: &str =
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
        const TEXT: &str = r#"{"choices":[{"delta":{"content":"a"}}],"usage":null}"#;
        let charged = |events: &[&str], ending| {
            matches!(end(Operation::Chat, "openai", events, ending).proof(), Proof::Final(_))
        };
        assert!(charged(&[TEXT, REPORT, "[DONE]"], clean()));
        assert!(charged(&[TEXT, REPORT], Ending::Cancelled));
        assert!(!charged(&[TEXT, REPORT], Ending::Broken));
        assert!(!charged(&[TEXT, REPORT, REPORT, "[DONE]"], clean()));
        assert!(!charged(&[REPORT, TEXT, "[DONE]"], clean()));
        assert!(!charged(&[TEXT, REPORT, r#"{"error":null}"#], clean()));
    }

    /// What each Chat family's stream shows a client when the provider's connection breaks. The
    /// recorded `stream/cut` cases say the same.
    #[test]
    fn cache_counts_reach_the_charge_only_if_they_add_up() {
        let none = [None; 3];
        let details = |cached: &str, written: &str, split: &str| {
            format!(r#"{{"cached_tokens":{cached}{written}{split}}}"#)
        };
        let split = |short: u64, long: u64| {
            format!(
                r#","cache_write_tokens_details":{{"ttl_30m_tokens":{short},"ttl_12h_tokens":{long}}}"#
            )
        };
        let wrote = r#","cache_write_tokens":50"#;
        for (details, wanted) in [
            (details("40", wrote, &split(20, 30)), [Some(40), Some(50), Some(30)]),
            (details("40", wrote, ""), [Some(40), Some(50), None]),
            (details("40", "", ""), [Some(40), None, None]),
            // More than the input, a split that isn't the sum, and numbers that are none.
            (details("51", wrote, ""), none),
            (details("101", "", ""), none),
            (details("40", wrote, &split(20, 29)), none),
            (details("40", "", &split(0, 1)), none),
            (details("40", r#","cache_write_tokens":-1"#, ""), none),
            (details("40", wrote, r#","cache_write_tokens_details":7"#), none),
        ] {
            let found = |seen: Observed| {
                let Proof::Final(usage) = seen.proof() else { panic!("not charged: {details}") };
                assert_eq!(usage.prompt, 100);
                [usage.cache_read, usage.cache_write, usage.cache_write_long]
            };
            let usage = format!(
                r#""usage":{{"input_tokens":100,"input_tokens_details":{details},"output_tokens":5,"total_tokens":105}}"#
            );
            let body = format!(r#"{{"status":"completed",{usage}}}"#);
            let whole = usage_value(body.as_bytes()).unwrap();
            let buffered = buffered(Operation::Responses, Family("openai"), &whole);
            assert_eq!(found(buffered), wanted, "{details}");
            let event = format!(r#"{{"type":"response.completed","response":{body}}}"#);
            let stream = end(Operation::Responses, "openai", &[&event], clean());
            assert_eq!(found(stream), wanted, "{details}");
            // Chat has the same details under another name.
            let chat = format!(
                r#"{{"usage":{{"prompt_tokens":100,"prompt_tokens_details":{details},"completion_tokens":5}}}}"#
            );
            let chat = usage_value(chat.as_bytes()).unwrap();
            let chat = super::buffered(Operation::Chat, Family("openai"), &chat);
            assert_eq!(found(chat), wanted, "{details}");
        }
        // Two names for the same count, with different numbers.
        for (more, wanted) in [
            (r#""cached_tokens":101"#, none),
            (r#""cached_tokens":10,"cache_write_tokens":0"#, [Some(10), Some(60), None]),
        ] {
            let chat = format!(
                r#"{{"usage":{{"prompt_tokens":100,"prompt_tokens_details":{{{more}}},"cache_read_input_tokens":40,"cache_creation_input_tokens":60,"completion_tokens":5}}}}"#
            );
            let chat = usage_value(chat.as_bytes()).unwrap();
            let seen = buffered(Operation::Chat, Family("openai"), &chat);
            let Proof::Final(usage) = seen.proof() else { panic!("not charged") };
            assert_eq!([usage.cache_read, usage.cache_write, usage.cache_write_long], wanted);
        }
    }

    #[test]
    fn a_broken_chat_stream_has_failed_only_if_the_client_is_told() {
        const TEXT: &str = r#"{"choices":[{"delta":{"content":"a"}}]}"#;
        const REPORT: &str =
            r#"{"choices":[],"usage":{"prompt_tokens":3,"completion_tokens":4,"total_tokens":7}}"#;
        let quiet = ["anthropic", "bedrock", "cohere", "gemini", "vertex", "vertex_express"];
        let told = [
            "azure",
            "azureai",
            "deepseek",
            "groq",
            "minimax",
            "mistral",
            "moonshot",
            "nvidia",
            "openai",
            "openai_compatible",
            "openrouter",
            "sarvam",
            "together_ai",
            "vultr",
            "xai",
            "zai",
        ];
        let all = quiet.map(|f| (f, State::Interrupted)).into_iter();
        for (family, state) in all.chain(told.map(|f| (f, State::Failed))) {
            for events in [&[TEXT][..], &[TEXT, REPORT]] {
                let seen = end(Operation::Chat, family, events, Ending::Broken);
                assert_eq!((seen.state, seen.proof()), (state, Proof::Unknown), "{family}");
            }
            let error = [TEXT, r#"{"error":{"message":"x"}}"#];
            let seen = end(Operation::Chat, family, &error, Ending::Broken);
            assert_eq!((seen.state, seen.proof()), (State::Failed, Proof::Unknown), "{family}");
        }
    }

    #[test]
    fn an_unterminated_report_is_read_but_not_trusted() {
        let mut observer = UsageObserver::new(Operation::Responses, Family("openai")).unwrap();
        let event = r#"data: {"type":"response.completed","response":{"usage":{"input_tokens":1,"output_tokens":1}}}"#;
        observer.feed(event.as_bytes()).unwrap();
        let seen = observer.end(clean());
        assert_eq!((seen.state, seen.proof()), (State::Complete, Proof::Unknown));
        assert!(seen.usage.is_some());
    }
}
