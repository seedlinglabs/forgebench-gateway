//! What is left of a request around its money: replays, caches, minute limits, pools, headers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use bytes::Bytes;
use gw_attempts::*;
use gw_policy_rules::{PoolConfig, Replica, Strategy, SystemClock as PoolClock, SystemRandom};
use gw_types::*;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, caps};
use support::{Act, Counted, Got, Hooks, Last, Provider, Writer};

const NOW: i64 = 1_797_336_000;
const REPLY: &str = r#"{"id":"c","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"}}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;

fn paused(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(test);
}

fn budget(ledger: &Model, model: &str) -> Budget {
    Budget {
        store: Arc::new(ledger.clone()),
        buffered: None,
        caps: [("a".to_owned(), caps("a", 1_000_000))].into(),
        price: support::prices(&[("openai", model)]),
        unsettled: Unsettled::Withhold,
        early_notes: false,
    }
}

fn job(op: Operation, body: &str) -> Job {
    let text = JsonText::client(body.to_owned().into()).unwrap();
    let stream = text.member_value("stream") == Some(true.into());
    Job {
        caller: support::caller("a"),
        request: ApiRequest {
            op,
            alias: "m".into(),
            stream,
            text,
            upload: None,
            headers: Vec::new(),
        },
        route: Route::Direct(Arc::new(support::target("openai", "gpt-4o-mini"))),
        dialect: Dialect::OpenAi,
        hints: ClientHints::default(),
        shape: Arc::new(Plain),
        idempotency: None,
        cache: None,
        full_input: None,
        headers: Vec::new(),
    }
}

fn chat(stream: bool) -> Job {
    let body = format!(
        r#"{{"model":"m","stream":{stream},"messages":[{{"role":"user","content":"Say hello."}}]}}"#
    );
    job(Operation::Chat, &body)
}

async fn serve(attempts: &Attempts, job: Job) -> Got {
    let mut writer = Writer::new(Hooks::default());
    let got = writer.got.clone();
    attempts.serve(job, &mut writer).await;
    std::mem::take(&mut *got.lock().unwrap())
}

fn keyed(job: Job) -> Job {
    let idempotency =
        Some(Idempotency { key: "k".into(), fingerprint: "[]".into(), recheck: None });
    Job { idempotency, ..job }
}

struct Blocking;
impl Shape for Blocking {
    fn buffered(&self, _: Bytes) -> Result<Bytes, GatewayError> {
        Err(GatewayError {
            code: Some(TOOL_RESPONSE_BLOCKED.into()),
            ..GatewayError::reply_rejected("Tool response not permitted")
        })
    }
}

#[test]
fn every_end_of_a_claim() {
    let events = ["data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n", "data: [DONE]\n\n"];
    let stored = ClaimEnd::Complete(StoredReply {
        status: 200,
        mime: "application/json".into(),
        body: REPLY.into(),
    });
    let cases: Vec<(Act, Job, Option<ClaimEnd>)> = vec![
        (Act::json(200, REPLY), chat(false), Some(stored)),
        (Act::json(400, "{}"), chat(false), Some(ClaimEnd::Uncertain)),
        // The client may send it again: a busy provider did nothing.
        (Act::json(429, "{}"), chat(false), Some(ClaimEnd::Release)),
        (Act::json(429, r#"{"usage":{"total_tokens":3}}"#), chat(false), Some(ClaimEnd::Uncertain)),
        (Act::json(503, "{}"), chat(true), Some(ClaimEnd::Uncertain)),
        (Act::Fail("read".into()), chat(false), Some(ClaimEnd::Uncertain)),
        // Nothing was sent, so a repeat is safe.
        (Act::Fail("connect".into()), chat(false), Some(ClaimEnd::Release)),
        (Act::events(&events, Last::Clean), chat(true), Some(ClaimEnd::CompleteWithoutReply)),
        (Act::events(&events[..1], Last::Cut), chat(true), Some(ClaimEnd::CompleteWithoutReply)),
        (
            Act::json(200, REPLY),
            Job { shape: Arc::new(Blocking), ..chat(false) },
            Some(ClaimEnd::CompleteWithoutReply),
        ),
        (Act::json(200, REPLY), job(Operation::Chat, r#"{"model":"m"}"#), Some(ClaimEnd::Release)),
    ];
    for (act, job, want) in cases {
        paused(async {
            let provider = Provider::new(vec![act.clone()], Hooks::default());
            let stores = Counted::new(Hooks::default());
            let mut parts = support::parts(&provider);
            parts.replay = Some(Arc::new(stores.clone()));
            let attempts = Attempts::new(support::settings(), parts);
            serve(&attempts, keyed(job)).await;
            support::settled(&attempts, &provider, Some(&stores)).await;
            let ends = stores.ends.lock().unwrap().clone();
            match (&ends[..], want) {
                // The alias is written into the reply, so compare the kind and the status.
                ([ClaimEnd::Complete(a)], Some(ClaimEnd::Complete(b))) => {
                    assert_eq!((a.status, &a.mime), (b.status, &b.mime));
                }
                (ends, want) => assert_eq!(ends, want.as_slice(), "{act:?}"),
            }
        });
    }
}

#[test]
fn a_stored_reply_is_shown_again_unless_the_policy_changed() {
    #[derive(Clone)]
    struct Kept;
    impl ReplayStore for Kept {
        fn claim<'a>(
            &'a self,
            scope: &'a str,
            _: &'a str,
            _: &'a str,
        ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
            assert_eq!(scope, "client:a");
            let reply =
                StoredReply { status: 200, mime: "application/json".into(), body: REPLY.into() };
            Box::pin(async move { Ok(ClaimAnswer::Replay(reply)) })
        }
        fn end(&self, _: Claim, _: ClaimEnd) -> BoxFuture<'_, Result<(), StoreError>> {
            unreachable!()
        }
    }
    paused(async {
        let provider = Provider::new(vec![], Hooks::default());
        let mut parts = support::parts(&provider);
        parts.replay = Some(Arc::new(Kept));
        let attempts = Attempts::new(support::settings(), parts);
        let got = serve(&attempts, keyed(chat(false))).await;
        assert_eq!((got.status, got.text()), (Some(200), REPLY.to_owned()));
        assert_eq!(got.header("idempotent-replayed"), Some("true"));
        let mut job = keyed(chat(false));
        job.idempotency.as_mut().unwrap().recheck = Some(Arc::new(|_| false));
        let got = serve(&attempts, job).await;
        assert_eq!(got.status, Some(502));
        assert!(got.text().contains("tool_response_blocked"));
        assert_eq!(provider.seen().len(), 0);
    });
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Says {
    Hit,
    Miss,
    Bypass,
    TooLate,
}
struct Cache {
    says: Says,
    done: Mutex<Vec<Option<String>>>,
}
impl LocalReplies for Cache {
    fn acquire<'a>(
        &'a self,
        upstream: Upstream<'a>,
        _: tokio::time::Instant,
    ) -> BoxFuture<'a, Result<LocalAnswer, GatewayError>> {
        // The provider's model, not the alias.
        assert_eq!(upstream.model, "gpt-4o-mini");
        assert!(upstream.body.windows(11).any(|w| w == b"gpt-4o-mini"));
        let answer = match self.says {
            Says::Hit => Ok(LocalAnswer::Hit { body: REPLY.into(), delivered: 18 }),
            Says::Miss => Ok(LocalAnswer::Miss),
            Says::Bypass => Ok(LocalAnswer::Bypass),
            Says::TooLate => Err(GatewayError {
                status: Some(504),
                sent: Sent::No,
                ..GatewayError::transport("Chat cache wait exceeded the request timeout")
            }),
        };
        Box::pin(async move { answer })
    }
    fn done(&self, reply: Option<Filled<'_>>) {
        let seen = reply.map(|reply| {
            assert_eq!((reply.raw, reply.model), (&Bytes::from(REPLY), "gpt-4o-mini"));
            reply.head.header("cache-control").unwrap_or_default().to_owned()
        });
        self.done.lock().unwrap().push(seen);
    }
}

#[test]
fn a_cache_is_asked_after_admission_and_filled_after_settlement() {
    let fine = || {
        let mut act = Act::json(200, REPLY);
        if let Act::Answer { headers, .. } = &mut act {
            headers.push(("cache-control".into(), "no-store".into()));
        }
        act
    };
    let stored = vec![Some("no-store".to_owned())];
    for (says, act, settle_fails, status, charged, done, header, minute) in [
        (Says::Hit, fine(), false, 200, Some(0), vec![], Some("hit"), Some("settle 18")),
        (Says::Miss, fine(), false, 200, Some(138), stored, Some("miss"), Some("settle 18")),
        (Says::Miss, Act::json(500, "{}"), false, 500, None, vec![None], None, None),
        (Says::Miss, fine(), true, 503, None, vec![None], None, Some("settle 18")),
        (Says::Bypass, fine(), false, 200, Some(138), vec![], None, Some("settle 18")),
        // Waiting for another request costs nothing and counts nothing.
        (Says::TooLate, fine(), false, 504, Some(0), vec![], None, Some("settle 0")),
    ] {
        paused(async {
            let provider = Provider::new(vec![act], Hooks::default());
            let ledger = Model::new(NOW, Hooks::default());
            ledger.settle_fails.store(settle_fails, SeqCst);
            let minutes = Arc::new(Minutes::default());
            let mut parts = support::parts(&provider);
            parts.minutes = Some(minutes.clone());
            parts.budget = Some(budget(&ledger, "gpt-4o-mini"));
            let attempts = Attempts::new(support::settings(), parts);
            let cache = Arc::new(Cache { says, done: Mutex::default() });
            let got = serve(&attempts, Job { cache: Some(cache.clone()), ..chat(false) }).await;
            assert_eq!((got.status, ledger.rows()[0].1), (Some(status), charged), "{says:?}");
            assert_eq!(*cache.done.lock().unwrap(), done, "{says:?}");
            assert_eq!(got.header("x-forgebench-cache"), header, "{says:?}");
            let sends = usize::from(matches!(says, Says::Miss | Says::Bypass));
            assert_eq!(provider.seen().len(), sends);
            let log = minutes.log.lock().unwrap().clone();
            assert_eq!(log.get(2).map(String::as_str), minute, "{says:?} {log:?}");
            support::settled(&attempts, &provider, None).await;
        });
    }
}

/// Minutes that remember every call.
#[derive(Default)]
struct Minutes {
    log: Mutex<Vec<String>>,
    refuse: bool,
}
impl Minutes {
    fn answer(&self) -> MinuteAnswer {
        let bounds = Bounds { rpm: Some(10), tpm: Some(1000) };
        let windows = vec![Window { bounds, requests: 2, tokens: 100 }];
        if self.refuse {
            return MinuteAnswer::Refused { retry_after: Some(7), windows };
        }
        MinuteAnswer::Held { receipt: Some(MinuteReceipt("r".into())), windows }
    }
    fn note<T: Send + 'static>(&self, what: String, answer: T) -> BoxFuture<'_, T> {
        self.log.lock().unwrap().push(what);
        Box::pin(async move { answer })
    }
}
impl MinuteStore for Minutes {
    fn hold<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        self.note(format!("hold {tokens}"), Ok(self.answer()))
    }
    fn commit<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.note("commit".into(), Ok(()))
    }
    fn release<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.note("release".into(), Ok(()))
    }
    fn settle<'a>(
        &'a self,
        _: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        self.note(format!("settle {actual}"), Ok(()))
    }
    fn charge<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        self.note(format!("charge {tokens}"), Ok(self.answer()))
    }
}

async fn minutes(act: Act, job: Job, priced: bool, refuse: bool) -> (Got, Vec<String>, usize) {
    let provider = Provider::new(vec![act], Hooks::default());
    let store = Arc::new(Minutes { refuse, ..Minutes::default() });
    let mut parts = support::parts(&provider);
    parts.minutes = Some(store.clone());
    if priced {
        let mut budget = budget(&Model::new(NOW, Hooks::default()), "gpt-4o-mini");
        budget.caps.clear(); // Refuses everyone.
        parts.budget = Some(budget);
    }
    let attempts = Attempts::new(support::settings(), parts);
    let got = serve(&attempts, job).await;
    support::settled(&attempts, &provider, None).await;
    let log = store.log.lock().unwrap().clone();
    (got, log, provider.seen().len())
}

#[test]
fn minute_limits_are_written_once_and_corrected() {
    paused(async {
        let fine = || Act::json(200, REPLY);
        let (got, log, _) = minutes(fine(), chat(false), false, false).await;
        assert_eq!(log, ["charge 19", "settle 18"].map(str::to_owned));
        assert_eq!(got.header("x-ratelimit-remaining-requests"), Some("7"));
        assert_eq!(got.header("x-ratelimit-remaining-tokens"), Some("881"));

        // With a budget the minute waits for its answer.
        let (got, log, sends) = minutes(fine(), chat(false), true, false).await;
        assert_eq!((got.status, sends), (Some(403), 0));
        assert_eq!(log, ["hold 19", "release"].map(str::to_owned));

        let (got, log, sends) = minutes(fine(), chat(false), false, true).await;
        assert_eq!((got.status, sends, log.len()), (Some(429), 0, 1));
        assert_eq!(got.header("retry-after"), Some("7"));

        // Only a total: no price, but the minute follows it.
        let total = REPLY.replace(r#""prompt_tokens":11,"completion_tokens":7,"#, "");
        let (_, log, _) = minutes(Act::json(200, &total), chat(false), false, false).await;
        assert_eq!(log[1..], ["settle 18".to_owned()]);
        // A provider that was too busy gives the tokens back. The request stays counted.
        for (status, body, left) in [
            (429, r#"{"error":{"message":"slow"}}"#, Some("settle 0")),
            (503, r#"{"error":{"code":"server_is_overloaded","message":"no"}}"#, Some("settle 0")),
            (503, "{}", None),
            (500, r#"{"error":{"message":"no"}}"#, None),
        ] {
            let (_, log, _) = minutes(Act::json(status, body), chat(false), false, false).await;
            assert_eq!(log.get(1).map(|l| &**l), left, "{status} {body}: {log:?}");
            assert_eq!(log[0], "charge 19");
        }
        // Without usage the estimate stands.
        let none = REPLY.replace(r#","usage""#, r#","other""#);
        let (_, log, _) = minutes(Act::json(200, &none), chat(false), false, false).await;
        assert_eq!(log.len(), 1);
    });
}

#[test]
fn unit_calls_are_measured_for_the_minute_limit() {
    paused(async {
        let mut rerank = job(
            Operation::Rerank,
            r#"{"model":"m","query":"what","documents":["one","two three"]}"#,
        );
        rerank.route = Route::Direct(Arc::new(support::target("cohere", "rerank-v3.5")));
        let reply = r#"{"id":"r","results":[{"index":0,"relevance_score":0.5},{"index":1,"relevance_score":0.4}],"meta":{"billed_units":{"search_units":1},"tokens":{"input_tokens":21}}}"#;
        let (got, log, _) = minutes(Act::json(200, reply), rerank, false, false).await;
        assert_eq!(got.status, Some(200), "{}", got.text());
        assert_eq!(log[1..], ["settle 21".to_owned()], "{log:?}");
    });
}

#[test]
fn the_early_note_is_written_before_the_stream_and_only_once() {
    paused(async {
        let id = format!("req_{}", "ab".repeat(16));
        let mut act =
            Act::events(&["data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n"], Last::Hang);
        if let Act::Answer { headers, .. } = &mut act {
            headers.push(("x-request-id".into(), id.clone()));
        }
        let hooks = Hooks::default();
        let provider = Provider::new(vec![act], hooks.clone());
        let ledger = Model::new(NOW, Hooks::default());
        let mut parts = support::parts(&provider);
        parts.budget = Some(Budget { early_notes: true, ..budget(&ledger, "gpt-4o-mini") });
        let attempts = Attempts::new(support::settings(), parts);
        hooks.pause_at(support::Point::Start);
        let mut writer = Writer::new(hooks.clone());
        let mut work = Box::pin(attempts.serve(chat(true), &mut writer));
        tokio::select! {
            () = hooks.reached() => {}
            _ = &mut work => panic!("not paused"),
        }
        let noted = ledger.tables.lock().unwrap().attempts.values().next().unwrap().note.clone();
        assert_eq!(noted, Some(format!("openai:{id}")));
        hooks.resume();
        work.await;
        support::settled(&attempts, &provider, None).await;
        // The client left: 3 tokens of input and one of output.
        assert_eq!(ledger.rows()[0].1, Some(24));
    });
}

#[test]
fn encrypted_reasoning_never_reaches_an_error() {
    paused(async {
        let secret = "gAAAAAB".to_owned() + &"Qx7".repeat(30);
        let body = format!(
            r#"{{"model":"m","store":false,"include":["reasoning.encrypted_content"],"input":[{{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"{secret}"}},{{"role":"user","content":"hi"}}]}}"#
        );
        let refusal = format!(r#"{{"error":{{"message":"cannot decrypt {secret}"}}}}"#);
        let provider = Provider::new(vec![Act::json(400, &refusal)], Hooks::default());
        let attempts = Attempts::new(support::settings(), support::parts(&provider));
        let mut job = job(Operation::Responses, &body);
        job.route = Route::Direct(Arc::new(support::target("openai", "gpt-5")));
        let got = serve(&attempts, job).await;
        assert_eq!((got.status, provider.seen().len()), (Some(400), 1), "{}", got.text());
        assert!(!got.text().contains("Qx7Qx7"), "{}", got.text());
    });
}

#[test]
fn priced_only_operations_need_a_budget() {
    paused(async {
        let provider = Provider::new(vec![], Hooks::default());
        let attempts = Attempts::new(support::settings(), support::parts(&provider));
        let got = serve(&attempts, job(Operation::Compact, r#"{"model":"m","input":"x"}"#)).await;
        assert_eq!(got.status, Some(400));
        assert!(got.text().contains("no price for this operation"));
    });
}

#[test]
fn a_reply_that_is_too_large_keeps_its_hold() {
    paused(async {
        let mut act = Act::json(200, "");
        if let Act::Answer { chunks, .. } = &mut act {
            *chunks = vec![Bytes::from(vec![b' '; 700]); 4];
        }
        let provider = Provider::new(vec![act], Hooks::default());
        let ledger = Model::new(NOW, Hooks::default());
        let mut parts = support::parts(&provider);
        parts.budget = Some(budget(&ledger, "gpt-4o-mini"));
        let settings = Settings { max_reply: 1000, ..support::settings() };
        let attempts = Attempts::new(settings, parts);
        let got = serve(&attempts, chat(false)).await;
        assert_eq!((got.status, got.header("x-should-retry")), (Some(502), Some("false")));
        assert_eq!(ledger.rows()[0].1, None);
        support::settled(&attempts, &provider, None).await;
    });
}

#[test]
fn a_shorter_client_timeout_ends_a_silent_call() {
    for stream in [false, true] {
        paused(async {
            let provider = Provider::new(vec![Act::events(&[], Last::Hang)], Hooks::default());
            let ledger = Model::new(NOW, Hooks::default());
            let mut parts = support::parts(&provider);
            parts.budget = Some(budget(&ledger, "gpt-4o-mini"));
            let attempts = Attempts::new(support::settings(), parts);
            let hints = ClientHints { timeout: Some(2.0), no_retries: false };
            let begun = tokio::time::Instant::now();
            let got = serve(&attempts, Job { hints, ..chat(stream) }).await;
            assert_eq!(begun.elapsed().as_secs(), 2);
            assert_eq!(got.status, Some(502));
            assert_eq!(ledger.rows()[0].1, None);
            support::settled(&attempts, &provider, None).await;
        });
    }
}

#[test]
fn a_pool_leaves_a_replica_only_after_an_unmetered_429() {
    let limit = r#"{"error":{"message":"slow"}}"#;
    let route = |retry_on_429| {
        let replica = Replica {
            weight: Some(1),
            max_parallel_requests: Some(1),
            rpm: None,
            tpm: None,
            max_input_tokens: None,
            order: None,
            routing_tag: None,
        };
        let config = PoolConfig {
            strategy: Strategy::RoundRobin,
            cooldown_seconds: 30,
            allowed_fails: None,
            retry_on_429,
            replicas: vec![replica; 2],
        };
        let clock: Arc<dyn Clock> = Arc::new(PoolClock::default());
        let random: Arc<dyn gw_policy_rules::RandomSource> = Arc::new(SystemRandom::default());
        let group = Arc::new(config.bind(&clock, &random).unwrap().remove(0));
        let targets = vec![support::target("openai", "gpt-4o-mini"); 2].into();
        (Route::Pool { targets, group: group.clone() }, group)
    };
    let cases = [
        (true, vec![Act::json(429, limit), Act::json(200, REPLY)], 200, vec![Some(0), Some(138)]),
        (true, vec![Act::json(429, limit), Act::json(429, limit)], 429, vec![Some(0), Some(0)]),
        (
            true,
            vec![Act::json(429, limit), Act::Fail("connect".into())],
            429,
            vec![Some(0), Some(0)],
        ),
        (true, vec![Act::json(429, limit), Act::json(500, limit)], 500, vec![Some(0), None]),
        (true, vec![Act::json(500, limit)], 500, vec![None]),
        (false, vec![Act::json(429, limit)], 429, vec![Some(0)]),
    ];
    for (retry, script, status, charged) in cases {
        paused(async {
            let sends = script.len();
            let provider = Provider::new(script, Hooks::default());
            let ledger = Model::new(NOW, Hooks::default());
            let mut parts = support::parts(&provider);
            parts.budget = Some(budget(&ledger, "gpt-4o-mini"));
            let settings = Settings { cost_header: Some(1000), ..support::settings() };
            let attempts = Attempts::new(settings, parts);
            let (route, group) = route(retry);
            let got = serve(&attempts, Job { route, ..chat(false) }).await;
            assert_eq!((got.status, provider.seen().len()), (Some(status), sends));
            let rows: Vec<_> = ledger.rows().into_iter().map(|r| r.1).collect();
            assert_eq!(rows, charged);
            // Two sends make the cost of the answer ambiguous.
            assert_eq!(got.header("x-litellm-response-cost"), None);
            support::settled(&attempts, &provider, None).await;
            // Every place is free again. The failed replicas are cooling, not busy.
            let free = group.pool.acquire(None, None, None);
            assert!(!matches!(free, Err(gw_policy_rules::PoolRefusal::Busy)));
        });
    }
}

#[test]
fn the_cost_header_has_no_trailing_zeros() {
    paused(async {
        for (units, want) in [(1000, "0.138"), (100, "1.38"), (1, "138"), (1_000_000, "0.000138")] {
            let provider = Provider::new(vec![Act::json(200, REPLY)], Hooks::default());
            let ledger = Model::new(NOW, Hooks::default());
            let mut parts = support::parts(&provider);
            parts.budget = Some(budget(&ledger, "gpt-4o-mini"));
            let settings = Settings { cost_header: Some(units), ..support::settings() };
            let got = serve(&Attempts::new(settings, parts), chat(false)).await;
            assert_eq!(got.header("x-litellm-response-cost"), Some(want));
        }
    });
}

/// The answer future has to be `Send`, or no server can run it.
#[test]
fn serving_can_move_between_threads() {
    fn send<T: Send>(_: &T) {}
    paused(async {
        let provider = Provider::new(vec![Act::json(200, REPLY)], Hooks::default());
        let attempts = Attempts::new(support::settings(), support::parts(&provider));
        let mut writer = Writer::new(Hooks::default());
        let work = attempts.serve(chat(false), &mut writer);
        send(&work);
        work.await;
    });
}

#[test]
fn the_buffered_view_serves_buffered_text_only() {
    struct View(Model, Arc<AtomicUsize>);
    impl BudgetStore for View {
        fn new_attempt(&self) -> AttemptId {
            self.0.new_attempt()
        }
        fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
            self.1.fetch_add(1, SeqCst);
            self.0.reserve(hold)
        }
        fn settle<'a>(
            &'a self,
            hold: &'a Hold,
            actual: Units,
        ) -> BoxFuture<'a, Result<(), StoreError>> {
            self.1.fetch_add(10, SeqCst);
            self.0.settle(hold, actual)
        }
        fn note_request<'a>(&'a self, _: &'a Hold, _: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
            unreachable!()
        }
        fn balances<'a>(
            &'a self,
            caps: &'a [Cap],
        ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>> {
            self.0.balances(caps)
        }
        fn close(&self, limit: Duration) -> BoxFuture<'_, ()> {
            self.0.close(limit)
        }
        fn leave_pending<'a>(&'a self, _: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
            self.1.fetch_add(100, SeqCst);
            Box::pin(async { Ok(()) })
        }
    }
    let events = ["data: {\"choices\":[{\"delta\":{\"content\":\"a\"}}]}\n\n", "data: [DONE]\n\n"];
    for (act, stream, own, shared) in [
        (Act::json(200, REPLY), false, 11, 0),
        (Act::json(500, "{}"), false, 101, 0),
        (Act::events(&events, Last::Clean), true, 0, 101),
    ] {
        paused(async {
            let provider = Provider::new(vec![act], Hooks::default());
            let ledger = Model::new(NOW, Hooks::default());
            let (exact, view) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let mut parts = support::parts(&provider);
            parts.budget = Some(Budget {
                store: Arc::new(View(ledger.clone(), exact.clone())),
                buffered: Some(Arc::new(View(ledger.clone(), view.clone()))),
                ..budget(&ledger, "gpt-4o-mini")
            });
            let attempts = Attempts::new(support::settings(), parts);
            serve(&attempts, chat(stream)).await;
            support::settled(&attempts, &provider, None).await;
            assert_eq!((view.load(SeqCst), exact.load(SeqCst)), (own, shared));
        });
    }
}

/// After the final report, a lost connection keeps an Azure Responses hold and a client that
/// leaves is charged (`execution.py`, `_ObservedStream.__anext__`). Azure writes no error event
/// into the stream, so only the kind of ending can tell the two apart.
#[test]
fn how_a_stream_ends_decides_for_azure_responses() {
    let events = [
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"r\",\"object\":\"response\",\"status\":\"in_progress\",\"model\":\"d\",\"output\":[]}}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"object\":\"response\",\"status\":\"completed\",\"model\":\"d\",\"output\":[],\"usage\":{\"input_tokens\":11,\"output_tokens\":7,\"total_tokens\":18,\"input_tokens_details\":{\"cached_tokens\":0},\"output_tokens_details\":{\"reasoning_tokens\":0}}}}\n\n",
    ];
    for (last, charged) in [(Last::Cut, None), (Last::Hang, Some(138)), (Last::Clean, Some(138))] {
        paused(async {
            let hooks = Hooks::default();
            let provider = Provider::new(vec![Act::events(&events, last)], hooks.clone());
            let ledger = Model::new(NOW, Hooks::default());
            let mut parts = support::parts(&provider);
            let price = support::prices(&[("azure", "gpt-4.1")]);
            parts.budget = Some(Budget { price, ..budget(&ledger, "x") });
            let attempts = Attempts::new(support::settings(), parts);
            let mut target = support::target("azure", "gpt-4.1");
            target.destination =
                Destination::Azure { resource: "resource".into(), api_version: Some("v1".into()) };
            let body =
                r#"{"model":"m","stream":true,"store":false,"max_output_tokens":50,"input":"hi"}"#;
            let mut job = job(Operation::Responses, body);
            job.route = Route::Direct(Arc::new(target));
            let mut writer = Writer::new(hooks);
            let got = writer.got.clone();
            attempts.serve(job, &mut writer).await;
            let got = got.lock().unwrap().clone();
            assert_eq!(got.status, Some(200), "{}", got.text());
            assert_eq!(ledger.rows()[0].1, charged);
            support::settled(&attempts, &provider, None).await;
        });
    }
}

#[test]
fn a_released_attempt_leaves_a_line_that_a_bill_can_be_matched_with() {
    paused(async {
        let busy = |body: &str| {
            let mut act = Act::json(429, body);
            if let Act::Answer { headers, .. } = &mut act {
                headers.push(("x-request-id".into(), "req-7".into()));
            }
            act
        };
        for (body, lines) in [("{}", 1), (r#"{"usage":{"total_tokens":3}}"#, 0)] {
            let provider = Provider::new(vec![busy(body)], Hooks::default());
            let ledger = Model::new(NOW, Hooks::default());
            let mut parts = support::parts(&provider);
            parts.budget = Some(budget(&ledger, "gpt-4o-mini"));
            let log: Arc<Mutex<Vec<String>>> = Arc::default();
            let sink = log.clone();
            let settings = Settings {
                log: Arc::new(move |line| sink.lock().unwrap().push(line.to_owned())),
                ..support::settings()
            };
            let attempts = Attempts::new(settings, parts);
            let headers = vec![("x-request-id".to_owned(), "ours-1".to_owned())];
            let got = serve(&attempts, Job { headers, ..chat(false) }).await;
            assert_eq!(got.status, Some(429));
            assert_eq!(got.header("x-request-id"), Some("ours-1"));
            assert_eq!(got.header("x-upstream-request-id"), Some("req-7"));
            let log = log.lock().unwrap();
            assert_eq!(log.len(), lines, "{log:?}");
            assert!(
                log.iter().all(|l| l.contains(
                    "openai was too busy. Status 429, its request req-7, our request ours-1"
                )),
                "{log:?}"
            );
        }
    });
}
