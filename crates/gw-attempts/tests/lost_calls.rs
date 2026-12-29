//! Calls that end at a bad moment: before their minute is committed, while a side store is slow,
//! or after the stop. None may lose its hold.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_store_local::{MemoryMinutes, MinuteLimits as Windows};
use gw_types::*;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, caps};
use support::{Act, Counted, Hooks, Last, Point, Provider, Writer};
use tokio::time::sleep;

const NOW: i64 = 1_797_336_000;
const REPLY: &str = r#"{"id":"c","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"}}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
const EVENTS: [&str; 3] = [
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
    "data: [DONE]\n\n",
];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    None,
    CommitPanics,
    CommitHangs,
    /// Every call after the provider's answer takes this many seconds.
    SettleTakes(u64),
}

/// Memory minutes whose later steps can fail in ways a trait can't rule out.
struct Minutes(MemoryMinutes, Fault, Arc<AtomicBool>);
impl MinuteStore for Minutes {
    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        self.0.hold(client, alias, tokens)
    }
    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.2.store(true, SeqCst);
            match self.1 {
                Fault::CommitPanics => panic!("test"),
                Fault::CommitHangs => std::future::pending().await,
                _ => self.0.commit(receipt).await,
            }
        })
    }
    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.0.release(receipt)
    }
    fn settle<'a>(
        &'a self,
        receipt: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Fault::SettleTakes(seconds) = self.1 {
                sleep(Duration::from_secs(seconds)).await;
            }
            self.0.settle(receipt, actual).await
        })
    }
    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        MinuteStore::charge(&self.0, client, alias, tokens)
    }
}

/// Slots and claims that can take their time to end.
struct Slow(Counted, u64, u64);
impl SlotStore for Slow {
    fn acquire<'a>(
        &'a self,
        client: &'a str,
    ) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>> {
        self.0.acquire(client)
    }
    fn release(&self, ticket: SlotTicket) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            sleep(Duration::from_secs(self.1)).await;
            self.0.release(ticket).await;
        })
    }
}
impl ReplayStore for Slow {
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        print: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
        self.0.claim(scope, key, print)
    }
    fn end(&self, claim: Claim, end: ClaimEnd) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            sleep(Duration::from_secs(self.2)).await;
            self.0.end(claim, end).await
        })
    }
}

/// A ledger that takes its time to note a request ID.
struct Notes(Model, u64);
impl BudgetStore for Notes {
    fn new_attempt(&self) -> AttemptId {
        self.0.new_attempt()
    }
    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
        self.0.reserve(hold)
    }
    fn settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        self.0.settle(hold, actual)
    }
    fn note_request<'a>(
        &'a self,
        hold: &'a Hold,
        provider: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            sleep(Duration::from_secs(self.1)).await;
            self.0.note_request(hold, provider, id).await;
        })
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
}

struct World {
    attempts: Attempts,
    provider: Provider,
    stores: Counted,
    ledger: Model,
    lines: Arc<Mutex<Vec<String>>>,
    /// The minute commit was reached.
    committing: Arc<AtomicBool>,
}

fn world(act: Act, fault: Fault, slow: [u64; 3], provider: Hooks, ledger: Hooks) -> World {
    let model = Model::new(NOW, ledger);
    let provider = Provider::new(vec![act], provider);
    let stores = Counted::new(Hooks::default());
    let bounds = Bounds { rpm: Some(1000), tpm: Some(1_000_000) };
    let windows =
        Windows { clients: Some([("a".to_owned(), bounds)].into()), ..Windows::default() };
    let minutes =
        MemoryMinutes::clients(&windows, Arc::new(SystemClock::new())).unwrap_or_else(|_| panic!());
    let mut parts = support::parts(&provider);
    let committing = Arc::new(AtomicBool::new(false));
    parts.minutes = Some(Arc::new(Minutes(minutes, fault, committing.clone())));
    parts.slots = Some(Arc::new(Slow(stores.clone(), slow[0], 0)));
    parts.replay = Some(Arc::new(Slow(stores.clone(), 0, slow[1])));
    parts.budget = Some(Budget {
        store: Arc::new(Notes(model.clone(), slow[2])),
        buffered: None,
        caps: [("a".to_owned(), caps("a", 1_000_000_000))].into(),
        price: support::prices(&[("openai", "gpt-4o-mini")]),
        unsettled: Unsettled::default(),
        early_notes: false,
    });
    let lines = Arc::new(Mutex::new(Vec::new()));
    let log = lines.clone();
    let settings = Settings {
        log: Arc::new(move |line| log.lock().unwrap().push(line.to_owned())),
        ..support::settings()
    };
    World {
        attempts: Attempts::new(settings, parts),
        provider,
        stores,
        ledger: model,
        lines,
        committing,
    }
}

fn job(stream: bool) -> Job {
    let text = format!(
        r#"{{"model":"m","stream":{stream},"messages":[{{"role":"user","content":"Hi"}}]}}"#
    );
    Job {
        caller: support::caller("a"),
        request: ApiRequest {
            op: Operation::Chat,
            alias: "m".into(),
            stream,
            text: JsonText::client(text.into()).unwrap(),
            upload: None,
            headers: Vec::new(),
        },
        route: Route::Direct(Arc::new(support::target("openai", "gpt-4o-mini"))),
        dialect: Dialect::OpenAi,
        hints: ClientHints::default(),
        shape: Arc::new(Plain),
        idempotency: Some(Idempotency { key: "k".into(), fingerprint: "[]".into(), recheck: None }),
        cache: None,
        full_input: None,
        headers: Vec::new(),
    }
}

fn act(stream: bool) -> Act {
    if stream { Act::events(&EVENTS, Last::Clean) } else { Act::json(200, REPLY) }
}

fn paused(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(test);
}

/// The money is held, the minute isn't committed yet, and the request ends right there. Whatever
/// ends it, the operator has to learn about the hold, or the hold has to go back.
#[test]
fn a_hold_is_never_forgotten_before_its_minute_is_committed() {
    for fault in [Fault::CommitPanics, Fault::CommitHangs] {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let world = {
            let _inside = runtime.enter();
            world(act(false), fault, [0; 3], Hooks::default(), Hooks::default())
        };
        let attempts = world.attempts.clone();
        let task = runtime.spawn(async move {
            attempts.serve(job(false), &mut Writer::new(Hooks::default())).await;
        });
        while !world.committing.load(SeqCst) {
            std::thread::sleep(Duration::from_millis(1));
        }
        if fault == Fault::CommitPanics {
            runtime.block_on(task).unwrap();
        }
        // The process ends.
        runtime.shutdown_timeout(Duration::from_secs(1));
        let (rows, lines) = (world.ledger.rows(), world.lines.lock().unwrap().clone());
        assert_eq!(rows.len(), 1);
        assert!(world.provider.seen().is_empty());
        let named = lines.iter().any(|line| line.contains("2026-12-15:"));
        assert!(
            rows[0].1 == Some(0) || named,
            "{fault:?}: {rows:?} is held and nobody says so: {lines:?}"
        );
    }
}

/// The 2 second rule is about the client, not about one of the stores. Everything after the
/// provider's answer may take that long together.
#[test]
fn no_store_holds_a_paid_reply_for_long() {
    let slow = [
        ("minutes", Fault::SettleTakes(60), [0, 0, 0]),
        ("slot", Fault::None, [60, 0, 0]),
        ("claim", Fault::None, [0, 60, 0]),
    ];
    let mut late = Vec::new();
    for stream in [false, true] {
        for (name, fault, stores) in slow {
            paused(async {
                let world = world(act(stream), fault, stores, Hooks::default(), Hooks::default());
                let mut writer = Writer::new(Hooks::default());
                let got = writer.got.clone();
                let begun = tokio::time::Instant::now();
                world.attempts.serve(job(stream), &mut writer).await;
                let took = begun.elapsed();
                assert!(got.lock().unwrap().whole);
                if took > Duration::from_millis(4100) {
                    late.push(format!("{name}, stream {stream}: {took:?}"));
                }
                sleep(Duration::from_secs(200)).await;
                assert_eq!(world.ledger.rows()[0].1, Some(138));
                support::settled(&world.attempts, &world.provider, Some(&world.stores)).await;
            });
        }
    }
    assert!(late.is_empty(), "{late:#?}");
}

/// The same for a failed call, whose hold only gets a note.
#[test]
fn a_slow_note_does_not_hold_an_error_for_long() {
    paused(async {
        let refusal = Act::Answer {
            status: 400,
            headers: vec![("x-request-id".into(), format!("req_{}", "0123456789abcdef".repeat(2)))],
            chunks: vec![r#"{"error":{"message":"no"}}"#.into()],
            last: Last::Clean,
        };
        let world = world(refusal, Fault::None, [0, 0, 60], Hooks::default(), Hooks::default());
        let begun = tokio::time::Instant::now();
        world.attempts.serve(job(false), &mut Writer::new(Hooks::default())).await;
        let took = begun.elapsed();
        assert!(took < Duration::from_millis(2100), "{took:?}");
        sleep(Duration::from_secs(100)).await;
        assert!(world.ledger.tables.lock().unwrap().attempts.values().all(|e| e.note.is_some()));
        support::settled(&world.attempts, &world.provider, Some(&world.stores)).await;
    });
}

/// A slow minute store must not keep the money from its settlement when the gateway stops.
#[test]
fn a_shutdown_settles_money_before_it_waits_for_minutes() {
    paused(async {
        let world =
            world(act(false), Fault::SettleTakes(600), [0; 3], Hooks::default(), Hooks::default());
        let attempts = world.attempts.clone();
        tokio::spawn(async move {
            attempts.serve(job(false), &mut Writer::new(Hooks::default())).await
        });
        sleep(Duration::from_millis(100)).await;
        world.attempts.shutdown(Duration::from_secs(1), Attempts::DRAIN).await;
        let lines = world.lines.lock().unwrap().clone();
        assert!(
            world.ledger.rows()[0].1 == Some(138)
                || lines.iter().any(|l| l.ends_with("Known spend: 138")),
            "paid, not settled, and not in the log: {lines:?}"
        );
    });
}

/// A request that is still waiting for its hold when the gateway stops must not be sent any more:
/// its answer would be thrown away, and the provider may charge for it.
#[test]
fn nothing_is_sent_after_the_stop() {
    for stream in [false, true] {
        paused(async {
            let hooks = Hooks::default();
            hooks.pause_at(Point::Reserve);
            let world = world(act(stream), Fault::None, [0; 3], Hooks::yielding(1), hooks.clone());
            let attempts = world.attempts.clone();
            let served = tokio::spawn(async move {
                attempts.serve(job(stream), &mut Writer::new(Hooks::default())).await
            });
            hooks.reached().await;
            let stopping = world.attempts.clone();
            let stop = tokio::spawn(async move {
                stopping.shutdown(Duration::ZERO, Duration::from_secs(5)).await
            });
            sleep(Duration::from_secs(1)).await;
            hooks.resume();
            assert!(stop.await.unwrap());
            let _ = served.await;
            assert_eq!(world.provider.seen().len(), 0, "sent after the stop");
            assert_eq!(world.ledger.rows()[0].1, Some(0));
        });
    }
}

/// The same with the real SQLite stores for minutes and claims, whose files another process has
/// locked. Each has one thread, so without a limit the waits of all requests add up.
#[test]
fn locked_side_stores_delay_paid_replies_by_seconds_at_most() {
    use gw_store_local::{ReplayCapacity, SqliteMinutes, SqliteReplay};
    use std::os::unix::fs::PermissionsExt as _;
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let root = std::env::temp_dir().join(format!("gw-attempts-lost-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    runtime.block_on(async {
        let model = Model::new(NOW, Hooks::default());
        // Every provider needs a moment, so that all requests are under way before the lock.
        let provider = Provider::choosing(Box::new(|_| (act(false), Duration::from_millis(600))));
        let bounds = Bounds { rpm: Some(1000), tpm: Some(1_000_000) };
        let windows =
            Windows { clients: Some([("a".to_owned(), bounds)].into()), ..Windows::default() };
        let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
        let report = Arc::new(|_: &str| {});
        let (minutes, replay) = (root.join("minutes.db"), root.join("replay.db"));
        let mut parts = support::parts(&provider);
        parts.minutes = Some(Arc::new(
            SqliteMinutes::open(&minutes, &windows, clock.clone(), report.clone()).unwrap(),
        ));
        parts.replay = Some(Arc::new(
            SqliteReplay::new(&replay, ReplayCapacity::default(), clock, report).unwrap(),
        ));
        parts.budget = Some(Budget {
            store: Arc::new(model.clone()),
            buffered: None,
            caps: [("a".to_owned(), caps("a", 1_000_000_000))].into(),
            price: support::prices(&[("openai", "gpt-4o-mini")]),
            unsettled: Unsettled::default(),
            early_notes: false,
        });
        let attempts = Attempts::new(support::settings(), parts);
        let ask = |n: usize| {
            let attempts = attempts.clone();
            let mut job = job(false);
            job.idempotency =
                Some(Idempotency { key: format!("k{n}"), fingerprint: "[]".into(), recheck: None });
            tokio::spawn(async move {
                let mut writer = Writer::new(Hooks::default());
                let got = writer.got.clone();
                attempts.serve(job, &mut writer).await;
                got.lock().unwrap().whole
            })
        };
        let all: Vec<_> = (0..6).map(ask).collect();
        tokio::time::sleep(Duration::from_millis(400)).await;
        let lock = |path| {
            let db = rusqlite::Connection::open(path).unwrap();
            db.execute_batch("BEGIN IMMEDIATE").unwrap();
            db
        };
        let begun = std::time::Instant::now();
        let locks = [lock(&minutes), lock(&replay)];
        let mut longest = Duration::ZERO;
        for one in all {
            assert!(one.await.unwrap());
            longest = longest.max(begun.elapsed());
        }
        drop(locks);
        assert_eq!(model.rows().iter().filter(|row| row.1 == Some(138)).count(), 6);
        assert!(longest < Duration::from_secs(6), "a paid reply waited {longest:?}");
        attempts.shutdown(Duration::ZERO, Duration::from_secs(60)).await;
    });
    let _ = std::fs::remove_dir_all(&root);
}

/// Refuses the first event, as a tool check behind the usage observer does.
struct Refusing;
struct Refused(Box<dyn StreamStage>);
impl Shape for Refusing {
    fn stream(&self, inner: Box<dyn StreamStage>) -> Box<dyn StreamStage> {
        Box::new(Refused(inner))
    }
}
impl StreamStage for Refused {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        let mut seen = Vec::new();
        self.0.feed(chunk, &mut seen)?;
        if seen.is_empty() {
            return Ok(());
        }
        out.extend_from_slice(b"data: x\n\n");
        Err(GatewayError::reply_rejected("Upstream stream failed"))
    }
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        self.0.finish(out)
    }
    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        self.0.failure(error, out);
    }
}

/// How the network cuts the rest of a refused stream must not decide who pays for it.
#[test]
fn the_usage_after_a_refusal_counts_in_single_bytes_too() {
    paused(async {
        let more = EVENTS[0].repeat(10);
        let long = EVENTS[0].repeat(200);
        let cases = [
            (EVENTS.concat(), true),
            ([EVENTS[0], &more, EVENTS[1], EVENTS[2]].concat(), true),
            // Python gives up after 128 events or 64 KiB. So does this.
            ([EVENTS[0], &long, EVENTS[1], EVENTS[2]].concat(), false),
        ];
        for (text, charged) in cases {
            for size in [1, 7, 60] {
                let chunks: Vec<_> = text.as_bytes().chunks(size).collect();
                let chunks: Vec<_> =
                    chunks.iter().map(|c| std::str::from_utf8(c).unwrap()).collect();
                let act = Act::events(&chunks, Last::Clean);
                let world = world(act, Fault::None, [0; 3], Hooks::default(), Hooks::default());
                let job = Job { shape: Arc::new(Refusing), ..job(true) };
                world.attempts.serve(job, &mut Writer::new(Hooks::default())).await;
                assert!(world.attempts.shutdown(Duration::ZERO, Attempts::DRAIN).await);
                let counts = world.attempts.counts();
                assert_eq!((counts.exact == 1, counts.pending == 0), (charged, charged), "{size}");
            }
        }
    });
}
