//! The client leaves a stream. It pays for the input and for the output that the provider had
//! sent, the rest of the hold goes back at once, and nothing else counts as leaving.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_types::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, caps};
use support::{Act, Hooks, Last, Provider, Writer};

const NOW: i64 = 1_797_336_000;
/// Prices of the ledger, per token.
const IN: u128 = 3;
const OUT: u128 = 15;

type Settled = Arc<Mutex<Vec<(Proof, u64)>>>;

struct World {
    attempts: Attempts,
    provider: Provider,
    ledger: Model,
    hooks: Hooks,
    lines: Arc<Mutex<Vec<String>>>,
    /// What was settled, with the input that admission had estimated.
    settled: Settled,
}

fn world(acts: Vec<Act>, hooks: Hooks, read_on: ReadOn) -> World {
    let provider = Provider::new(acts, hooks.clone());
    let ledger = Model::new(NOW, hooks.clone());
    let mut parts = support::parts(&provider);
    let models = [
        ("openai", "gpt-4o-mini"),
        ("openai", "gpt-5"),
        ("anthropic", "claude-sonnet-5-6"),
        ("bedrock", "anthropic.claude-3-haiku-20240307-v1:0"),
        ("gemini", "gemini-2.5-flash"),
    ];
    parts.budget = Some(Budget {
        store: Arc::new(ledger.clone()),
        buffered: None,
        caps: [("a".to_owned(), caps("a", 100_000_000))].into(),
        price: support::prices(&models),
        unsettled: Unsettled::Withhold,
        early_notes: false,
    });
    let (lines, settled) = (Arc::<Mutex<Vec<String>>>::default(), Settled::default());
    let settings = Settings {
        log: Arc::new({
            let lines = lines.clone();
            move |line| lines.lock().unwrap().push(line.to_owned())
        }),
        read_on,
        on_settled: Some(Arc::new({
            let settled = settled.clone();
            move |call: &Call, outcome: &Outcome, _| {
                settled.lock().unwrap().push((outcome.proof, call.prompt_tokens));
            }
        })),
        ..support::settings()
    };
    World { attempts: Attempts::new(settings, parts), provider, ledger, hooks, lines, settled }
}

fn job(op: Operation, family: &'static str, model: &str) -> Job {
    let ask = r#"[{"role":"user","content":"Say hello to the harbour."}]"#;
    let text = match op {
        Operation::Responses => format!(
            r#"{{"model":"m","stream":true,"store":false,"max_output_tokens":500,"input":{ask}}}"#
        ),
        _ => format!(r#"{{"model":"m","stream":true,"max_tokens":500,"messages":{ask}}}"#),
    };
    let mut target = support::target(family, model);
    if family == "bedrock" {
        target.destination = Destination::Bedrock { region: "us-east-1".into() };
    }
    Job {
        caller: support::caller("a"),
        request: ApiRequest {
            op,
            alias: "m".into(),
            stream: true,
            text: JsonText::client(text.into()).unwrap(),
            upload: None,
            headers: Vec::new(),
        },
        route: Route::Direct(Arc::new(target)),
        dialect: if op == Operation::Messages { Dialect::Anthropic } else { Dialect::OpenAi },
        hints: ClientHints::default(),
        shape: Arc::new(Plain),
        idempotency: None,
        cache: None,
        full_input: None,
        headers: Vec::new(),
    }
}

fn paused(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(test);
}

impl World {
    /// Serve a client that writes `patience` times, and return what the ledger says.
    async fn leave(&self, job: Job, patience: usize) -> Option<u128> {
        self.leave_as(job, patience, false).await
    }
    async fn leave_as(&self, job: Job, patience: usize, cut: bool) -> Option<u128> {
        let mut writer = Writer::new(self.hooks.clone());
        (writer.patience, writer.cut) = (patience, cut);
        let served = self.attempts.serve(job, &mut writer).await;
        assert!(!served.delivered);
        self.row().await
    }
    async fn row(&self) -> Option<u128> {
        for _ in 0..10_000 {
            if self.attempts.running() == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        support::settled(&self.attempts, &self.provider, None).await;
        let rows = self.ledger.rows();
        rows.last().unwrap().1
    }
    fn input(&self) -> u128 {
        self.settled.lock().unwrap().last().unwrap().1.into()
    }
    fn log(&self) -> String {
        self.lines.lock().unwrap().join("\n")
    }
}

const FOREVER: usize = usize::MAX;

fn with_id(mut act: Act, name: &str) -> Act {
    if let Act::Answer { headers, .. } = &mut act {
        headers.push((name.into(), "req_7".into()));
    }
    act
}

fn chat(text: &str) -> String {
    format!(
        "data: {{\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"m\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{text}\"}}}}]}}\n\n"
    )
}
const CHAT_END: &str = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"m\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\ndata: [DONE]\n\n";

const START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"m\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"m\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":9,\"cache_read_input_tokens\":100,\"output_tokens\":1}}}\n\n";
fn event(kind: &str, rest: &str) -> String {
    format!("event: {kind}\ndata: {{\"type\":\"{kind}\",{rest}}}\n\n")
}
fn say(text: &str) -> String {
    event(
        "content_block_delta",
        &format!(r#""index":0,"delta":{{"type":"text_delta","text":"{text}"}}"#),
    )
}
fn message_end() -> String {
    event(
        "message_delta",
        r#""delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":44}"#,
    ) + "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
}

fn response(kind: &str, rest: &str) -> String {
    event(kind, rest)
}
fn created() -> String {
    response(
        "response.created",
        r#""response":{"id":"resp_1","object":"response","status":"in_progress","model":"gpt-5","output":[],"usage":null}"#,
    )
}
fn delta(text: &str) -> String {
    response(
        "response.output_text.delta",
        &format!(r#""item_id":"i","output_index":0,"content_index":0,"delta":"{text}""#),
    )
}
fn completed() -> String {
    response(
        "response.completed",
        r#""response":{"id":"resp_1","object":"response","status":"completed","model":"gpt-5","output":[],"error":null,"incomplete_details":null,"usage":{"input_tokens":12,"input_tokens_details":{"cached_tokens":0},"output_tokens":90,"output_tokens_details":{"reasoning_tokens":80},"total_tokens":102}}"#,
    )
}

fn acts(events: &[String], last: Last) -> Vec<Act> {
    let events: Vec<&str> = events.iter().map(String::as_str).collect();
    vec![with_id(with_id(Act::events(&events, last), "x-request-id"), "request-id")]
}

fn long(n: usize) -> String {
    "abcd".repeat(n)
}

#[test]
fn before_the_first_event_only_the_input_is_charged() {
    for (op, family, model) in [
        (Operation::Chat, "openai", "gpt-4o-mini"),
        (Operation::Messages, "anthropic", "claude-sonnet-5-6"),
        (Operation::Responses, "openai", "gpt-5"),
    ] {
        paused(async {
            let world = world(acts(&[], Last::Hang), Hooks::default(), ReadOn::default());
            let charged = world.leave(job(op, family, model), FOREVER).await;
            assert_eq!(charged, Some(IN * world.input()), "{op:?}");
            assert!(world.log().contains("estimated after interruption"), "{}", world.log());
            assert!(world.log().contains("req_7"), "{}", world.log());
        });
    }
}

#[test]
fn a_send_without_an_answer_is_given_up_too() {
    paused(async {
        let mut world = world(Vec::new(), Hooks::default(), ReadOn::default());
        let slow = |_: &support::Request| {
            (acts(&[chat("Hi")], Last::Clean).remove(0), Duration::from_secs(200))
        };
        world.provider = Provider::choosing(Box::new(slow));
        let mut parts = support::parts(&world.provider);
        parts.budget = Some(Budget {
            store: Arc::new(world.ledger.clone()),
            buffered: None,
            caps: [("a".to_owned(), caps("a", 100_000_000))].into(),
            price: support::prices(&[("openai", "gpt-4o-mini")]),
            unsettled: Unsettled::Withhold,
            early_notes: false,
        });
        world.attempts = Attempts::new(support::settings(), parts);
        let started = tokio::time::Instant::now();
        let hooks = world.hooks.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            hooks.leave();
        });
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), FOREVER).await;
        // Six tokens of input.
        assert_eq!(charged, Some(IN * 6));
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
    });
}

#[test]
fn what_arrived_is_charged_and_the_connection_is_closed_at_once() {
    paused(async {
        let events = [chat(&long(10)), chat(&long(30))];
        let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
        let started = tokio::time::Instant::now();
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), FOREVER).await;
        assert_eq!(charged, Some(IN * world.input() + OUT * 40));
        assert_eq!(world.provider.open(), 0);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
        assert!(!world.log().contains("Reasoning"), "gpt-4o doesn't reason");
        assert_eq!((world.attempts.counts().estimated, world.attempts.counts().unseen), (1, 0));
    });
    paused(async {
        let block =
            event("content_block_start", r#""index":0,"content_block":{"type":"text","text":""}"#);
        let events = [START.to_owned(), block, say(&long(10)), say("a"), say("b")];
        let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
        let job = job(Operation::Messages, "anthropic", "claude-sonnet-5-6");
        // The provider's own input count, with what came from its cache.
        assert_eq!(world.leave(job, FOREVER).await, Some(IN * 109 + OUT * 11));
    });
    paused(async {
        // Many tiny events: a token each.
        let mut events = vec![created()];
        events.extend((0..50).map(|_| delta("a")));
        let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
        let job = job(Operation::Responses, "openai", "gpt-5");
        let charged = world.leave(job, FOREVER).await;
        assert_eq!(charged, Some(IN * world.input() + OUT * 50));
    });
}

#[test]
fn output_that_the_client_left_unread_is_charged_too() {
    paused(async {
        // Everything is there already, but the client takes only the head and one write.
        let events = [chat("abcd"), chat(&long(20)), chat(&long(20))];
        let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), 2).await;
        assert_eq!(charged, Some(IN * world.input() + OUT * 41));
    });
}

#[test]
fn an_impossible_count_charges_nothing_and_keeps_the_hold() {
    let wrong = START.replace("\"input_tokens\":9,", "\"input_tokens\":2147483648,");
    let endless = event(
        "message_delta",
        r#""delta":{"stop_reason":null,"stop_sequence":null},"usage":{"output_tokens":2147483648}"#,
    );
    for events in [vec![wrong.clone()], vec![wrong, say("Hi")], vec![START.into(), endless]] {
        paused(async {
            let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
            let job = job(Operation::Messages, "anthropic", "claude-sonnet-5-6");
            assert_eq!(world.leave(job, FOREVER).await, None);
        });
    }
}

#[test]
fn our_own_count_stops_at_the_limit_of_the_reply() {
    paused(async {
        let events = [chat(&long(700))];
        let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), FOREVER).await;
        assert_eq!(charged, Some(IN * world.input() + OUT * 500));
    });
}

#[test]
fn usage_that_the_provider_sent_wins() {
    paused(async {
        let events = [chat("Hi"), CHAT_END.to_owned()];
        let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), FOREVER).await;
        assert_eq!(charged, Some(IN * 11 + OUT * 7));
        assert_eq!(world.log(), "", "nothing was estimated");
    });
    paused(async {
        let part = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hi\"}]},\"index\":0}],\"usageMetadata\":{\"promptTokenCount\":13,\"candidatesTokenCount\":2,\"thoughtsTokenCount\":300,\"totalTokenCount\":315}}\n\n";
        let world =
            world(acts(&[part.to_owned()], Last::Hang), Hooks::default(), ReadOn::default());
        let charged =
            world.leave(job(Operation::Chat, "gemini", "gemini-2.5-flash"), FOREVER).await;
        assert_eq!(charged, Some(IN * 13 + OUT * 302), "hidden thoughts are in Gemini's count");
        assert!(!world.log().contains("Reasoning"), "{}", world.log());
    });
}

#[test]
fn hidden_reasoning_is_bounded_by_its_seal_or_reported() {
    let thinking = event(
        "content_block_start",
        r#""index":0,"content_block":{"type":"thinking","thinking":"","signature":""}"#,
    );
    let nothing = event(
        "content_block_delta",
        r#""index":0,"delta":{"type":"thinking_delta","thinking":""}"#,
    );
    let seal = event(
        "content_block_delta",
        &format!(r#""index":0,"delta":{{"type":"signature_delta","signature":"{}"}}"#, long(400)),
    );
    let shown = event(
        "content_block_delta",
        r#""index":0,"delta":{"type":"thinking_delta","thinking":"abcdabcd"}"#,
    );
    for (events, output, unseen) in [
        (vec![START.to_owned(), thinking.clone(), nothing.clone()], 1, Some(499)),
        (vec![START.to_owned(), thinking.clone(), nothing, seal.clone()], 300, Some(200)),
        (vec![START.to_owned(), thinking, shown, seal], 300, None),
        (vec![START.to_owned()], 1, Some(499)),
    ] {
        paused(async {
            let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
            let job = job(Operation::Messages, "anthropic", "claude-sonnet-5-6");
            assert_eq!(world.leave(job, FOREVER).await, Some(IN * 109 + OUT * output));
            let counts = world.attempts.counts();
            assert_eq!(
                (counts.unseen > 0, counts.unseen_tokens),
                (unseen.is_some(), unseen.unwrap_or(0))
            );
            let line = unseen.map(|most| format!("Reasoning not counted, at most {most} output"));
            assert!(world.log().contains(&line.unwrap_or_default()), "{}", world.log());
        });
    }
}

#[test]
fn reading_on_charges_the_real_usage() {
    let all = ReadOn { messages: true, responses: true, ..ReadOn::default() };
    for (op, family, model, events, cost) in [
        (
            Operation::Messages,
            "anthropic",
            "claude-sonnet-5-6",
            vec![START.to_owned(), say("a"), say("b"), say("c"), message_end()],
            IN * 109 + OUT * 44,
        ),
        (
            Operation::Responses,
            "openai",
            "gpt-5",
            vec![created(), delta("a"), delta("b"), delta("c"), completed()],
            IN * 12 + OUT * 90,
        ),
    ] {
        // Every place to leave, with a provider that always lets us wait a little.
        for patience in 0..5 {
            for (rule, read) in [(all, true), (ReadOn::default(), false)] {
                paused(async {
                    let world = world(acts(&events, Last::Clean), Hooks::yielding(1), rule);
                    let charged = world.leave(job(op, family, model), patience).await.unwrap();
                    if read {
                        assert_eq!(charged, cost, "{op:?} {patience}");
                        assert_eq!(world.log(), "");
                    } else if patience < 4 {
                        assert!(charged < cost, "{op:?} {patience}: {charged}");
                    }
                });
            }
        }
    }
}

/// One AWS event stream message.
fn frame(kind: &str, payload: &str) -> bytes::Bytes {
    fn crc(data: &[u8]) -> [u8; 4] {
        let mut all = u32::MAX;
        for byte in data {
            all ^= u32::from(*byte);
            for _ in 0..8 {
                all = (all >> 1) ^ (0xEDB8_8320 & (all & 1).wrapping_neg());
            }
        }
        (!all).to_be_bytes()
    }
    let mut headers = Vec::new();
    for (name, value) in
        [(":message-type", "event"), (":event-type", kind), (":content-type", "application/json")]
    {
        headers.push(name.len() as u8);
        headers.extend(name.as_bytes());
        headers.push(7);
        headers.extend((value.len() as u16).to_be_bytes());
        headers.extend(value.as_bytes());
    }
    let mut out = Vec::new();
    out.extend(((16 + headers.len() + payload.len()) as u32).to_be_bytes());
    out.extend((headers.len() as u32).to_be_bytes());
    out.extend(crc(&out));
    out.extend(headers);
    out.extend(payload.as_bytes());
    out.extend(crc(&out));
    out.into()
}

fn bedrock(last: Last) -> Act {
    let mut chunks = vec![frame("messageStart", r#"{"role":"assistant"}"#)];
    chunks.extend((0..4).map(|_| {
        frame("contentBlockDelta", r#"{"contentBlockIndex":0,"delta":{"text":"abcdabcd"}}"#)
    }));
    if matches!(last, Last::Clean) {
        chunks.push(frame("contentBlockStop", r#"{"contentBlockIndex":0}"#));
        chunks.push(frame("messageStop", r#"{"stopReason":"end_turn"}"#));
        chunks.push(frame("metadata", r#"{"usage":{"inputTokens":21,"outputTokens":600,"totalTokens":621},"metrics":{"latencyMs":5}}"#));
    }
    let headers = vec![("content-type".into(), "application/vnd.amazon.eventstream".into())];
    Act::Answer { status: 200, headers, chunks, last }
}
const HAIKU: &str = "anthropic.claude-3-haiku-20240307-v1:0";

#[test]
fn bedrock_is_read_to_its_end_within_bounds() {
    for patience in 0..4 {
        paused(async {
            let world = world(vec![bedrock(Last::Clean)], Hooks::yielding(1), ReadOn::default());
            let charged = world.leave(job(Operation::Chat, "bedrock", HAIKU), patience).await;
            assert_eq!(charged, Some(IN * 21 + OUT * 600), "left after {patience} writes");
        });
    }
    // It never ends: after ten minutes, what arrived.
    paused(async {
        let world = world(vec![bedrock(Last::Hang)], Hooks::default(), ReadOn::default());
        let started = tokio::time::Instant::now();
        let charged = world.leave(job(Operation::Chat, "bedrock", HAIKU), FOREVER).await;
        assert_eq!(charged, Some(IN * world.input() + OUT * 8));
        assert!((600..602).contains(&started.elapsed().as_secs()), "{:?}", started.elapsed());
    });
    // Its connection breaks after the client left.
    paused(async {
        let world = world(vec![bedrock(Last::Cut)], Hooks::yielding(1), ReadOn::default());
        let charged = world.leave(job(Operation::Chat, "bedrock", HAIKU), 2).await;
        assert_eq!(charged, Some(IN * world.input() + OUT * 8));
    });
    // No place is left for it.
    paused(async {
        let none = ReadOn { most: 0, ..ReadOn::default() };
        let world = world(vec![bedrock(Last::Hang)], Hooks::default(), none);
        let started = tokio::time::Instant::now();
        let charged = world.leave(job(Operation::Chat, "bedrock", HAIKU), FOREVER).await;
        assert_eq!(charged, Some(IN * world.input() + OUT * 8));
        assert!(started.elapsed() < Duration::from_secs(1));
    });
}

#[test]
fn places_come_back() {
    paused(async {
        let rule = ReadOn { most: 1, ..ReadOn::default() };
        let world = world(vec![bedrock(Last::Clean); 5], Hooks::yielding(1), rule);
        for _ in 0..5 {
            let charged = world.leave(job(Operation::Chat, "bedrock", HAIKU), 1).await;
            assert_eq!(charged, Some(IN * 21 + OUT * 600));
        }
    });
}

#[test]
fn a_stop_ends_reading_on_and_charges_what_arrived() {
    paused(async {
        let world = world(vec![bedrock(Last::Hang)], Hooks::default(), ReadOn::default());
        let mut writer = Writer::new(world.hooks.clone());
        world.attempts.serve(job(Operation::Chat, "bedrock", HAIKU), &mut writer).await;
        let started = tokio::time::Instant::now();
        assert!(world.attempts.shutdown(Duration::from_secs(60), Attempts::DRAIN).await);
        assert!(started.elapsed() < Duration::from_secs(1), "a stop waits for nobody's reply");
        assert_eq!(world.row().await, Some(IN * world.input() + OUT * 8));
    });
}

#[test]
fn the_gateway_and_the_provider_are_not_the_client() {
    // The server ends the connection, before and after the first event.
    for events in [vec![], vec![chat("Hi")]] {
        paused(async {
            let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
            let mut writer = Writer::new(world.hooks.clone());
            writer.cut = true;
            {
                let serve = world
                    .attempts
                    .serve(job(Operation::Chat, "openai", "gpt-4o-mini"), &mut writer);
                tokio::pin!(serve);
                let _ = tokio::time::timeout(Duration::from_secs(5), &mut serve).await;
                world.attempts.shutdown(Duration::ZERO, Attempts::DRAIN).await;
            }
            assert_eq!(world.row().await, None);
        });
    }
    // The client hangs up because the provider sent an error.
    paused(async {
        let error = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";
        let events = [START.to_owned(), say("a"), error.to_owned()];
        let world = world(acts(&events, Last::Hang), Hooks::default(), ReadOn::default());
        let job = job(Operation::Messages, "anthropic", "claude-sonnet-5-6");
        assert_eq!(world.leave(job, FOREVER).await, None);
    });
    // The provider breaks off.
    paused(async {
        let world = world(acts(&[chat("Hi")], Last::Cut), Hooks::default(), ReadOn::default());
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), FOREVER).await;
        assert_eq!(charged, None);
    });
}

#[test]
fn a_request_that_was_never_sent_is_free() {
    paused(async {
        let world = world(acts(&[chat("Hi")], Last::Clean), Hooks::yielding(3), ReadOn::default());
        world.hooks.leave();
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), FOREVER).await;
        assert_eq!(charged, Some(0));
        assert!(world.provider.seen().is_empty());
        assert!(!world.log().contains("estimated"), "{}", world.log());
    });
    // The provider can't be reached, and the client leaves while the gateway still tries.
    paused(async {
        let world = world(vec![Act::Fail("connect".into())], Hooks::default(), ReadOn::default());
        world.hooks.pause_at(support::Point::Connect);
        let (hooks, resume) = (world.hooks.clone(), world.hooks.clone());
        tokio::spawn(async move {
            hooks.reached().await;
            hooks.leave();
            resume.resume();
        });
        let charged = world.leave(job(Operation::Chat, "openai", "gpt-4o-mini"), FOREVER).await;
        assert_eq!(charged, Some(0));
    });
}

struct Minutes(Mutex<Vec<u64>>);
impl MinuteStore for Minutes {
    fn hold<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        let bounds = Bounds { rpm: None, tpm: Some(1_000_000) };
        let windows = vec![Window { bounds, requests: 1, tokens: 1 }];
        let receipt = Some(MinuteReceipt("r".into()));
        Box::pin(std::future::ready(Ok(MinuteAnswer::Held { receipt, windows })))
    }
    fn commit<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn release<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    fn settle<'a>(
        &'a self,
        _: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        self.0.lock().unwrap().push(actual);
        Box::pin(std::future::ready(Ok(())))
    }
}

#[test]
fn minute_limits_follow_the_charge() {
    paused(async {
        let hooks = Hooks::default();
        let events = [START.to_owned(), say(&long(10))];
        let provider = Provider::new(acts(&events, Last::Hang), hooks.clone());
        let minutes = Arc::new(Minutes(Mutex::default()));
        let mut parts = support::parts(&provider);
        parts.minutes = Some(minutes.clone());
        let attempts = Attempts::new(support::settings(), parts);
        let mut writer = Writer::new(hooks);
        attempts
            .serve(job(Operation::Messages, "anthropic", "claude-sonnet-5-6"), &mut writer)
            .await;
        support::settled(&attempts, &provider, None).await;
        assert_eq!(*minutes.0.lock().unwrap(), [109 + 10]);
    });
}

/// A Messages request that may search, and a stream that breaks or whose client leaves.
fn searching(last: Last) -> (World, Job) {
    let ran = |id: &str| {
        event(
            "content_block_start",
            &format!(
                r#""index":1,"content_block":{{"type":"server_tool_use","id":"{id}","name":"web_search","input":{{}}}}"#
            ),
        )
    };
    let page = event(
        "content_block_start",
        &format!(
            r#""index":2,"content_block":{{"type":"web_search_tool_result","tool_use_id":"a","content":[{{"type":"web_search_result","title":"","url":"","encrypted_content":"{}"}}]}}"#,
            long(1600)
        ),
    );
    let failed = event(
        "content_block_start",
        r#""index":4,"content_block":{"type":"web_search_tool_result","tool_use_id":"b","content":{"type":"web_search_tool_result_error","error_code":"unavailable"}}"#,
    );
    let events = [START.to_owned(), ran("a"), page, ran("b"), failed, ran("c")];
    let mut world = world(acts(&events, last), Hooks::default(), ReadOn::default());
    let mut job = job(Operation::Messages, "anthropic", "claude-sonnet-5-6");
    let text = r#"{"model":"m","stream":true,"max_tokens":500,"messages":[{"role":"user","content":"When?"}],"tools":[{"type":"web_search_20250305","name":"web_search","max_uses":3}]}"#;
    job.request.text = JsonText::client(text.into()).unwrap();
    // The server sets the number of searches. Here the price does, for the same call.
    let mut book = gw_policy_rules::PriceBook::default();
    let key = ("anthropic".to_owned(), "claude-sonnet-5-6".to_owned());
    let rates = gw_policy_rules::TextRates {
        window: 1_000_000,
        ..gw_policy_rules::TextRates::flat(IN, OUT)
    };
    book.text.insert(key.clone(), gw_policy_rules::TextPrice::Flat(rates));
    let search = gw_policy_rules::SearchPrice {
        per_search: 1000,
        block: 0,
        window: 1_000_000,
        most_found: None,
    };
    book.searches.insert(key, search);
    world.attempts = world.rebuilt(Arc::new(Searching(book)));
    (world, job)
}

struct Searching(gw_policy_rules::PriceBook);
fn three(call: &Call) -> Call {
    let mut call = call.clone();
    call.bound.searches = Searches::AtMost(3);
    call
}
impl Price for Searching {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError> {
        self.0.estimate(&three(call))
    }
    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge {
        self.0.charge(&three(call), outcome)
    }
    fn most_after(&self, call: &Call, seen: Searched) -> Option<Units> {
        self.0.most_after(&three(call), seen)
    }
}

impl World {
    /// The same world with another price.
    fn rebuilt(&self, price: Arc<dyn Price>) -> Attempts {
        let mut parts = support::parts(&self.provider);
        parts.budget = Some(Budget {
            store: Arc::new(self.ledger.clone()),
            buffered: None,
            caps: [("a".to_owned(), caps("a", 5_000_000))].into(),
            price,
            unsettled: Unsettled::Withhold,
            early_notes: false,
        });
        let lines = self.lines.clone();
        let settings = Settings {
            log: Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
            ..support::settings()
        };
        Attempts::new(settings, parts)
    }
}

#[test]
fn searches_that_ran_are_paid_after_an_interruption() {
    paused(async {
        let (world, job) = searching(Last::Hang);
        // Two of three were paid, with 1,200 tokens of found text. The names are the output.
        let charged = world.leave(job, FOREVER).await;
        assert_eq!(charged, Some(IN * (109 + 1200) + OUT * 7 + 2000));
        assert_eq!(world.ledger.rows().len(), 1);
    });
}

#[test]
fn a_stream_that_breaks_after_searches_holds_what_they_can_have_cost() {
    paused(async {
        let (world, job) = searching(Last::Cut);
        let mut writer = Writer::new(world.hooks.clone());
        world.attempts.serve(job, &mut writer).await;
        support::settled(&world.attempts, &world.provider, None).await;
        let rows = world.ledger.rows();
        assert_eq!(rows.len(), 2, "{rows:?} {}", world.log());
        assert!(rows.iter().all(|row| row.1.is_none()));
        // Three windows of a million tokens are more than the budget has, so it is full now.
        assert_eq!(rows.iter().map(|row| row.0).sum::<u128>(), 5_000_000);
        assert!(world.log().contains("broke off after 2 web searches"), "{}", world.log());
    });
}
