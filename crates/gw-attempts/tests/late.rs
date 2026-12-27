//! Settle late: a paid reply arrives once and no money goes missing. Ported from the tests of
//! whole requests in Python's `tests/test_settlement.py`. Its tests of the SQLite writer itself
//! belong to gw-store-sqlite.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_store_sqlite::{SqliteBudget, prepare_budget_db};
use gw_types::*;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, Trouble, caps};
use support::{Act, Counted, Got, Hooks, Last, Provider, Writer};

const NOW: i64 = 1_797_336_000;
const REPLY: &str = r#"{"id":"c","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"}}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
const EVENTS: [&str; 3] = [
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
    "data: [DONE]\n\n",
];

type Lines = Arc<Mutex<Vec<String>>>;

struct World {
    attempts: Attempts,
    provider: Provider,
    stores: Counted,
    ledger: Model,
    lines: Lines,
}

fn paused(test: impl Future<Output = ()>) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(test);
}

fn act(stream: bool) -> Act {
    if stream { Act::events(&EVENTS, Last::Clean) } else { Act::json(200, REPLY) }
}

fn world(act: Act, ledger: Option<Arc<dyn BudgetStore>>) -> World {
    let model = Model::new(NOW, Hooks::default());
    let provider = Provider::new(vec![act], Hooks::default());
    let stores = Counted::new(Hooks::default());
    let mut parts = support::parts(&provider);
    parts.replay = Some(Arc::new(stores.clone()));
    parts.slots = Some(Arc::new(stores.clone()));
    parts.budget = Some(Budget {
        store: ledger.unwrap_or_else(|| Arc::new(model.clone())),
        buffered: None,
        caps: [("a".to_owned(), caps("a", 1_000_000_000))].into(),
        price: support::prices(&[("openai", "gpt-4o-mini")]),
        unsettled: Unsettled::default(),
        early_notes: false,
    });
    let lines = Lines::default();
    let log = lines.clone();
    let settings = Settings {
        cost_header: Some(100),
        log: Arc::new(move |line| log.lock().unwrap().push(line.to_owned())),
        ..support::settings()
    };
    let attempts = Attempts::new(settings, parts);
    World { attempts, provider, stores, ledger: model, lines }
}

async fn ask(world: &World, stream: bool) -> Got {
    let text = format!(
        r#"{{"model":"m","stream":{stream},"messages":[{{"role":"user","content":"Hi"}}]}}"#
    );
    let job = Job {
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
    };
    let mut writer = Writer::new(Hooks::default());
    let (got, lines) = (writer.got.clone(), world.lines.clone());
    let spend_is_known = world.ledger.settle_fails.load(SeqCst)
        || *world.ledger.trouble.lock().unwrap() != Trouble::None;
    writer.at_end = Some(Box::new(move || {
        // If the process died now, an operator could settle by hand.
        let lines = lines.lock().unwrap();
        assert!(!spend_is_known || lines.iter().any(|l| l.contains("still waiting to settle")));
    }));
    world.attempts.serve(job, &mut writer).await;
    std::mem::take(&mut *got.lock().unwrap())
}

fn paid(got: &Got, stream: bool) {
    assert!(got.whole && got.status == Some(200), "{got:?}");
    assert!(got.text().contains(if stream { "[DONE]" } else { "\"total_tokens\":18" }));
    // No header claims a settlement that hasn't happened.
    assert_eq!(got.header("x-litellm-response-cost"), None);
}

#[test]
fn a_paid_reply_is_delivered_once_and_settled_later() {
    for trouble in [Trouble::Down, Trouble::ReplyLost] {
        for stream in [false, true] {
            paused(async {
                let world = world(act(stream), None);
                // The store fails once the provider has answered.
                world.ledger.settle_trouble(trouble);
                let begun = tokio::time::Instant::now();
                let got = ask(&world, stream).await;
                // The first refusal is enough. The reply doesn't wait for the patience.
                assert!(begun.elapsed() < Duration::from_millis(50), "{:?}", begun.elapsed());
                paid(&got, stream);
                let lost = trouble == Trouble::ReplyLost;
                assert_eq!(world.ledger.rows()[0].1, lost.then_some(138));
                // A repeat finds the reply, or for a stream learns that it is finished.
                let ends = world.stores.ends.lock().unwrap().clone();
                match (&ends[..], stream) {
                    ([ClaimEnd::Complete(reply)], false) => assert_eq!(reply.body, got.body()),
                    ([ClaimEnd::CompleteWithoutReply], true) => {}
                    other => panic!("{other:?}"),
                }
                tokio::time::sleep(Duration::from_secs(120)).await;
                assert_eq!(world.lines.lock().unwrap().len(), 1, "it says so once");
                world.ledger.settle_trouble(Trouble::None);
                tokio::time::sleep(Duration::from_secs(6)).await;
                assert_eq!(world.ledger.rows()[0].1, Some(138));
                let lines = world.lines.lock().unwrap().clone();
                assert!(lines[0].ends_with("is still waiting to settle. Known spend: 138"));
                assert!(lines[1].ends_with("has settled"), "{lines:?}");
                assert_eq!(lines.len(), 2);
                support::settled(&world.attempts, &world.provider, Some(&world.stores)).await;
            });
        }
    }
}

#[test]
fn a_slow_store_holds_a_reply_for_two_seconds_at_most() {
    for stream in [false, true] {
        for (delay, waits, header) in [(1500, 1500, true), (30_000, 2000, false)] {
            paused(async {
                let world = world(act(stream), None);
                world.ledger.settle_delay(Duration::from_millis(delay));
                let begun = tokio::time::Instant::now();
                let got = ask(&world, stream).await;
                assert!(got.whole);
                let waited = begun.elapsed().as_millis();
                assert!((waits..waits + 50).contains(&waited), "{waited}");
                assert_eq!(got.header("x-litellm-response-cost").is_some(), header && !stream);
                assert_eq!(world.lines.lock().unwrap().is_empty(), header);
                tokio::time::sleep(Duration::from_secs(60)).await;
                assert_eq!(world.ledger.rows()[0].1, Some(138));
                support::settled(&world.attempts, &world.provider, Some(&world.stores)).await;
            });
        }
    }
}

#[test]
fn a_settled_reply_keeps_its_cost_header() {
    paused(async {
        let world = world(act(false), None);
        let got = ask(&world, false).await;
        assert_eq!(got.header("x-litellm-response-cost"), Some("1.38"));
        assert!(world.lines.lock().unwrap().is_empty());
    });
}

#[test]
fn a_shutdown_settles_or_names_what_is_left() {
    paused(async {
        let first = world(act(false), None);
        first.ledger.settle_trouble(Trouble::Down);
        paid(&ask(&first, false).await, false);
        let ledger = first.ledger.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            ledger.settle_trouble(Trouble::None);
        });
        assert!(first.attempts.shutdown(Duration::from_secs(30), Attempts::DRAIN).await);
        assert_eq!(first.ledger.rows()[0].1, Some(138));

        let second = world(act(true), None);
        second.ledger.settle_trouble(Trouble::Down);
        paid(&ask(&second, true).await, true);
        let begun = tokio::time::Instant::now();
        assert!(!second.attempts.shutdown(Duration::from_secs(30), Attempts::DRAIN).await);
        let took = begun.elapsed();
        assert!((5000..5200).contains(&took.as_millis()), "{took:?}");
        let lines = second.lines.lock().unwrap().clone();
        assert!(
            lines[1].ends_with("may still be pending (stopped). Known spend: 138"),
            "{lines:?}"
        );
        assert_eq!(second.ledger.rows()[0].1, None);
        assert_eq!(second.attempts.running(), 0);
    });
}

#[test]
fn a_provider_error_survives_a_failed_settlement() {
    paused(async {
        let refusal = r#"{"error":{"message":"Bad input","type":"invalid_request_error"}}"#;
        let world = world(Act::json(400, refusal), None);
        // There is no spend, so nothing has to be settled or logged.
        world.ledger.settle_trouble(Trouble::Down);
        let got = ask(&world, false).await;
        assert!(world.lines.lock().unwrap().is_empty());
        assert_eq!(got.status, Some(400));
        assert!(got.text().contains("Bad input"));
        assert_eq!(world.ledger.rows()[0].1, None);
    });
}

#[test]
fn a_ledger_that_contradicts_the_hold_still_fails() {
    for stream in [false, true] {
        paused(async {
            let world = world(act(stream), None);
            world.ledger.settle_refuses.store(true, SeqCst);
            let got = ask(&world, stream).await;
            assert_eq!(got.status, Some(if stream { 200 } else { 503 }));
            assert_eq!(got.whole, !stream, "a stream has to be cut");
            let lines = world.lines.lock().unwrap().clone();
            assert!(lines[0].ends_with("may still be pending (refused). Known spend: 138"));
            tokio::time::sleep(Duration::from_secs(60)).await;
            assert_eq!(lines.len(), 1);
            // The provider was paid, so the key stays blocked.
            let ends = world.stores.ends.lock().unwrap().clone();
            let want = if stream { ClaimEnd::CompleteWithoutReply } else { ClaimEnd::Uncertain };
            assert_eq!(ends, [want]);
            support::settled(&world.attempts, &world.provider, Some(&world.stores)).await;
        });
    }
}

/// A real ledger file that another process has locked, in real time.
#[test]
fn a_locked_sqlite_ledger_delays_only_the_settlement() {
    use std::os::unix::fs::PermissionsExt as _;
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    for stream in [false, true] {
        let root = std::env::temp_dir().join(format!("p13-late-{stream}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = root.join("spend.db");
        let id = prepare_budget_db(&path, None).unwrap();
        let actual = || -> Option<String> {
            let db = rusqlite::Connection::open(&path).unwrap();
            db.query_row("SELECT max(actual) FROM budget_attempts", [], |row| row.get(0)).unwrap()
        };
        runtime.block_on(async {
            let store = Arc::new(SqliteBudget::new(&path, &id).unwrap());
            let world = world(act(stream), Some(store));
            // Lock the file while the provider answers.
            let hooks = world.provider.hooks();
            hooks.pause_at(support::Point::Write);
            let locker = async {
                hooks.reached().await;
                let other = rusqlite::Connection::open(&path).unwrap();
                other.execute_batch("BEGIN IMMEDIATE").unwrap();
                hooks.resume();
                other
            };
            let begun = std::time::Instant::now();
            let (got, other) = tokio::join!(ask(&world, stream), locker);
            assert!(begun.elapsed() < Duration::from_secs(4), "{:?}", begun.elapsed());
            paid(&got, stream);
            assert_eq!(world.lines.lock().unwrap().len(), 1);
            other.execute_batch("ROLLBACK").unwrap();
            drop(other);
            assert!(world.attempts.shutdown(Duration::ZERO, Duration::from_secs(20)).await);
        });
        assert_eq!(actual().as_deref(), Some("138"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
