//! The client's future is dropped at every single await point, and separately the client leaves,
//! the provider fails and the gateway stops there. Whatever happens, each hold ends exactly once,
//! nothing leaks, and money is released only if nothing was sent.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_types::*;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::task::{Context, Poll};
use std::time::Duration;
use support::ledger::{Model, caps};
use support::{Act, Counted, Hooks, Last, Point, Provider, Writer};

const NOW: i64 = 1_797_336_000;
const EVENTS: [&str; 4] = [
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
    "data: [DONE]\n\n",
];
const REPLY: &str = r#"{"id":"c","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"}}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;

struct World {
    attempts: Attempts,
    provider: Provider,
    stores: Counted,
    ledger: Model,
    hooks: Hooks,
}

fn world(stream: bool, last: Last, unsettled: Unsettled) -> World {
    let hooks = Hooks::yielding(1);
    let act = if stream {
        Act::events(&EVENTS, last)
    } else {
        let mut act = Act::json(200, REPLY);
        if let Act::Answer { chunks, last: end, .. } = &mut act {
            *chunks = vec![REPLY[..30].into(), REPLY[30..].into()];
            *end = last;
        }
        act
    };
    let provider = Provider::new(vec![act], hooks.clone());
    let stores = Counted::new(hooks.clone());
    let ledger = Model::new(NOW, hooks.clone());
    let mut parts = support::parts(&provider);
    parts.slots = Some(Arc::new(stores.clone()));
    parts.replay = Some(Arc::new(stores.clone()));
    parts.budget = Some(Budget {
        store: Arc::new(ledger.clone()),
        buffered: None,
        caps: [("a".to_owned(), caps("a", 1_000_000))].into(),
        price: support::prices(&[("openai", "gpt-4o-mini")]),
        unsettled,
        early_notes: false,
    });
    let attempts = Attempts::new(support::settings(), parts);
    World { attempts, provider, stores, ledger, hooks }
}

fn job(stream: bool) -> Job {
    let text = format!(
        r#"{{"model":"m","stream":{stream},"messages":[{{"role":"user","content":"Say hello."}}]}}"#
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

/// Gives the inner future at most `left` polls. `true` if it finished.
struct Polls<F> {
    inner: Pin<Box<F>>,
    left: usize,
}
impl<F: Future> Future for Polls<F> {
    type Output = bool;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<bool> {
        if self.left == 0 {
            return Poll::Ready(false);
        }
        self.left -= 1;
        self.inner.as_mut().poll(cx).map(|_| true)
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

/// One hold at most, ended once, and released only if no byte was sent.
async fn check(world: &World, what: &str) -> Option<(u128, Option<u128>)> {
    support::settled(&world.attempts, &world.provider, Some(&world.stores)).await;
    let rows = world.ledger.rows();
    assert!(rows.len() <= 1, "{what}: {rows:?}");
    let sent = world.hooks.seen().contains(&Point::Write);
    if let Some((_, actual)) = rows.first() {
        match actual {
            Some(0) => assert!(!sent, "{what}: released although it was sent"),
            Some(138) => {}
            // The input and what had arrived.
            Some(1..138) if sent && world.hooks.has_left() => {}
            None => assert!(sent, "{what}: pending although nothing was sent"),
            other => panic!("{what}: charged {other:?}"),
        }
    } else {
        assert!(!sent, "{what}: sent without a hold");
    }
    let ends = world.stores.ends.lock().unwrap().clone();
    assert!(ends.len() <= 1, "{what}: {ends:?}");
    if sent {
        assert_ne!(ends, [ClaimEnd::Release], "{what}: the key is free although it was sent");
    }
    rows.first().copied()
}

/// How many polls an undisturbed request takes, and then one run for each.
fn at_every_poll(stream: bool) {
    let mut outcomes = std::collections::BTreeMap::<Option<Option<u128>>, usize>::new();
    let mut drops = 0;
    for polls in 0.. {
        let mut finished = false;
        paused(async {
            let world = world(stream, Last::Clean, Unsettled::Withhold);
            let mut writer = Writer::new(world.hooks.clone());
            let work = world.attempts.serve(job(stream), &mut writer);
            finished = Polls { inner: Box::pin(work), left: polls }.await;
            let row = check(&world, &format!("dropped after {polls} polls")).await;
            *outcomes.entry(row.map(|r| r.1)).or_default() += 1;
            if polls > 0 && !stream {
                // A buffered call goes on without its client and is charged, as in Python.
                assert_eq!(row.map(|r| r.1), Some(Some(138)), "{polls}");
            }
        });
        if finished {
            break;
        }
        drops += 1;
    }
    println!("stream {stream}: dropped at {drops} points, {outcomes:?}");
    // A buffered request is only awaited twice. Its own points are paused below.
    assert!(drops > if stream { 12 } else { 1 });
}

#[test]
fn a_dropped_stream_settles_at_every_await() {
    at_every_poll(true);
}

#[test]
fn a_dropped_buffered_call_finishes_at_every_await() {
    at_every_poll(false);
}

const POINTS: [Point; 12] = [
    Point::Claim,
    Point::Slot,
    Point::Reserve,
    Point::Connect,
    Point::Write,
    Point::FirstChunk,
    Point::MidBody,
    Point::EndOfBody,
    Point::Settle,
    Point::Start,
    Point::Chunk,
    Point::Release,
];

/// Stop a request at `point`, do `what`, and let it go on.
fn at_each_point(what: impl Fn(&World, Point, bool), drop_future: bool) {
    let mut reached = 0;
    for stream in [false, true] {
        for point in POINTS {
            if !stream && point == Point::Chunk {
                continue;
            }
            paused(async {
                let world = world(stream, Last::Clean, Unsettled::Withhold);
                world.hooks.pause_at(point);
                let mut writer = Writer::new(world.hooks.clone());
                {
                    let mut work = Box::pin(world.attempts.serve(job(stream), &mut writer));
                    tokio::select! {
                        biased;
                        () = world.hooks.reached() => reached += 1,
                        served = &mut work => panic!("{point:?} was never reached: {served:?}"),
                    }
                    what(&world, point, stream);
                    if drop_future {
                        drop(work);
                        world.hooks.resume();
                    } else {
                        world.hooks.resume();
                        work.await;
                    }
                }
                check(&world, &format!("{point:?}, stream {stream}")).await;
            });
        }
    }
    println!("{reached} points");
}

#[test]
fn a_dropped_future_at_each_named_point() {
    at_each_point(|_, _, _| {}, true);
}

#[test]
fn a_client_that_leaves_at_each_named_point() {
    at_each_point(|world, _, _| world.hooks.leave(), false);
}

#[test]
fn a_shutdown_at_each_named_point() {
    for stream in [false, true] {
        for point in POINTS {
            if !stream && point == Point::Chunk {
                continue;
            }
            paused(async {
                let world = world(stream, Last::Clean, Unsettled::Withhold);
                world.hooks.pause_at(point);
                let attempts = world.attempts.clone();
                let mut writer = Writer::new(world.hooks.clone());
                let served = tokio::spawn(async move {
                    attempts.serve(job(stream), &mut writer).await;
                });
                world.hooks.reached().await;
                // No grace: whoever waits for the provider gives up now.
                let stop = world.attempts.shutdown(Duration::ZERO, Duration::from_secs(5));
                let (_, ()) = tokio::join!(stop, async {
                    tokio::task::yield_now().await;
                    world.hooks.resume();
                });
                let _ = served.await;
                check(&world, &format!("stopped at {point:?}, stream {stream}")).await;
            });
        }
    }
}

#[test]
fn a_silent_provider_does_not_block_a_shutdown() {
    for stream in [false, true] {
        paused(async {
            let world = world(stream, Last::Hang, Unsettled::Withhold);
            // `Hang` also reports that the client left. Nobody asks for a buffered call.
            let attempts = world.attempts.clone();
            let mut writer = Writer::new(Hooks::default());
            let served = tokio::spawn(async move {
                attempts.serve(job(stream), &mut writer).await;
            });
            tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!served.is_finished());
            assert!(world.attempts.shutdown(Duration::from_secs(2), Duration::from_secs(1)).await);
            served.await.unwrap();
            let row = check(&world, "stopped").await.unwrap();
            // The stream had already reported its verified usage.
            assert_eq!(row.1, stream.then_some(138));
        });
    }
}

/// `end` and the buffered reply come after the settlement and after every release.
#[test]
fn the_client_is_answered_after_the_settlement() {
    for stream in [false, true] {
        paused(async {
            let world = world(stream, Last::Clean, Unsettled::Withhold);
            let mut writer = Writer::new(world.hooks.clone());
            let (ledger, stores) = (world.ledger.clone(), world.stores.clone());
            writer.at_end = Some(Box::new(move || {
                assert_eq!(ledger.rows()[0].1, Some(138), "answered before the settlement");
                assert_eq!(stores.slots.load(SeqCst), 0);
                assert_eq!(stores.claims.load(SeqCst), 0);
            }));
            let served = world.attempts.serve(job(stream), &mut writer).await;
            assert!(served.delivered);
            check(&world, "answered").await;
        });
    }
}

#[test]
fn a_failed_settlement_follows_the_one_policy() {
    for stream in [false, true] {
        for policy in [Unsettled::Withhold, Unsettled::DeliverAndRetry] {
            paused(async {
                let world = world(stream, Last::Clean, policy);
                world.ledger.settle_fails.store(true, SeqCst);
                let mut writer = Writer::new(world.hooks.clone());
                let got = writer.got.clone();
                world.attempts.serve(job(stream), &mut writer).await;
                let got = got.lock().unwrap().clone();
                assert_eq!(world.ledger.rows()[0].1, None);
                match policy {
                    Unsettled::Withhold => {
                        assert_eq!(got.status, Some(if stream { 200 } else { 503 }));
                        assert_eq!(got.whole, !stream, "a stream has to be cut");
                    }
                    Unsettled::DeliverAndRetry => {
                        assert!(got.whole && got.status == Some(200));
                        world.ledger.settle_fails.store(false, SeqCst);
                    }
                }
                tokio::time::sleep(Duration::from_secs(90)).await;
                let settled = (policy == Unsettled::DeliverAndRetry).then_some(138);
                assert_eq!(world.ledger.rows()[0].1, settled);
                support::settled(&world.attempts, &world.provider, Some(&world.stores)).await;
            });
        }
    }
}

/// A translator that panics must not take a hold with it.
#[test]
fn a_panic_still_settles() {
    struct Bomb;
    impl Shape for Bomb {
        fn buffered(&self, _: bytes::Bytes) -> Result<bytes::Bytes, GatewayError> {
            panic!("test")
        }
        fn stream(&self, _: Box<dyn StreamStage>) -> Box<dyn StreamStage> {
            panic!("test")
        }
    }
    for stream in [false, true] {
        paused(async {
            let world = world(stream, Last::Clean, Unsettled::Withhold);
            let mut writer = Writer::new(world.hooks.clone());
            let got = writer.got.clone();
            let job = Job { shape: Arc::new(Bomb), ..job(stream) };
            world.attempts.serve(job, &mut writer).await;
            assert_eq!(got.lock().unwrap().status, Some(500));
            let row = check(&world, "panicked").await.unwrap();
            assert_eq!(row.1, (!stream).then_some(138));
        });
    }
}

#[test]
fn a_hold_that_nobody_receives_goes_back() {
    paused(async {
        let world = world(false, Last::Clean, Unsettled::Withhold);
        world.hooks.pause_at(Point::Reserve);
        let call = Call {
            op: Operation::Chat,
            alias: "m".into(),
            family: Family("openai"),
            upstream_model: "gpt-4o-mini".into(),
            stream: false,
            prompt_tokens: 5,
            completion_tokens: 5,
            bound: PromptBound::default(),
            requested_output: None,
            full_input: None,
            units: None,
        };
        let caller = support::caller("a");
        let mut rates = gw_store_local::RateHeaders::default();
        {
            let admitter = world.attempts.admitter();
            let mut admit = Box::pin(admitter.admit(&caller, &call, &mut rates));
            tokio::select! {
                biased;
                () = world.hooks.reached() => {}
                _ = &mut admit => panic!("not paused"),
            }
        }
        world.hooks.resume();
        assert_eq!(check(&world, "never received").await, Some((90, Some(0))));

        // The shared trait can't see the send, so a lost reservation has to stay pending.
        let cx = AttemptCx::new(tokio::time::Instant::now());
        let held = Admission::admit(world.attempts.admitter(), &caller, &call, &cx).await.unwrap();
        drop(held);
        support::settled(&world.attempts, &world.provider, None).await;
        assert_eq!(world.ledger.rows()[1].1, None);
        assert_eq!(world.attempts.counts().abandoned, 2);
    });
}

/// Even a caller that wrongly claims "unsent" can't release a hold that may have been billed.
#[test]
fn the_client_has_the_last_word_on_unsent() {
    for sent in [false, true] {
        paused(async {
            let world = world(false, Last::Clean, Unsettled::Withhold);
            let call = Call {
                op: Operation::Chat,
                alias: "m".into(),
                family: Family("openai"),
                upstream_model: "gpt-4o-mini".into(),
                stream: false,
                prompt_tokens: 5,
                completion_tokens: 5,
                bound: PromptBound::default(),
                requested_output: None,
                full_input: None,
                units: None,
            };
            let mut rates = gw_store_local::RateHeaders::default();
            let admitter = world.attempts.admitter();
            let mut held = admitter.admit(&support::caller("a"), &call, &mut rates).await.unwrap();
            let cx = Arc::new(AttemptCx::new(tokio::time::Instant::now()));
            held.attach(cx.clone());
            if sent {
                cx.mark_sent();
            }
            let outcome = Outcome { state: State::Failed, status: None, proof: Proof::Unsent };
            held.finish(outcome).await.unwrap();
            assert_eq!(world.ledger.rows()[0].1, (!sent).then_some(0));
        });
    }
}
