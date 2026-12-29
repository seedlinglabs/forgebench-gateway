//! In-memory windows against Python, and under threads.
#![cfg(not(gw_loom))]

mod common;
use common::*;
use gw_store_local::{MemoryMinutes, RateHeaders, Verdict};
use gw_types::{Bounds, Clock, MinuteAnswer, MinuteReceipt, MinuteStore, SystemClock, Window};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

#[tokio::test]
#[ignore = "needs the Python gateway"]
async fn same_decisions_as_python() {
    let total = steps(200_000);
    let mut oracle = Oracle::start();
    let mut random = Random(11);
    let (mut done, mut refused, mut waits) = (0, 0, 0);
    while done < total {
        let clock = FakeClock::new();
        oracle.time(&clock);
        let app = random.chance(15);
        let store = if app {
            let bounds = random_bounds(&mut random);
            oracle.ask(json!({"op": "app", "store": "s", "bounds": [bounds.rpm, bounds.tpm]}));
            MemoryMinutes::app(bounds, clock.clone()).unwrap()
        } else {
            let limits = random_limits(&mut random);
            assert_eq!(oracle.ask(limits_json(&limits, "s", json!(null))), json!({}));
            MemoryMinutes::clients(&limits, clock.clone()).unwrap()
        };
        let mut open: Vec<(u64, MinuteReceipt)> = Vec::new();
        for _ in 0..1_000 {
            done += 1;
            if random.chance(20) {
                clock.pass(random.wait());
                oracle.time(&clock);
            } else if !open.is_empty() && random.chance(45) {
                let (id, receipt) = open.swap_remove(random.below(open.len() as u64) as usize);
                if random.chance(70) {
                    assert_eq!(oracle.ask(json!({"op": "commit", "id": id}))["status"], 200);
                    store.commit(&receipt).await.unwrap();
                } else {
                    let cancel = random.chance(50);
                    oracle.ask(json!({"op": "release", "id": id, "cancel": cancel}));
                    store.release(&receipt).await.unwrap();
                }
            } else {
                let hold = !app && random.chance(50);
                let (client, alias) = (*random.pick(&CLIENTS), *random.pick(&ALIASES));
                let tokens = random_tokens(&mut random);
                let mut expected = oracle.ask(json!({
                    "op": "reserve", "store": "s", "id": done, "client": client, "alias": alias,
                    "tokens": tokens, "hold": hold,
                }));
                let answer = if hold {
                    store.hold(client, alias, tokens).await
                } else {
                    store.charge(client, alias, tokens)
                };
                let mut actual = answer_json(&answer, tokens);
                sort_windows(&mut expected);
                sort_windows(&mut actual);
                assert_eq!(actual, expected, "step {done}");
                refused += u64::from(actual["status"] == 429);
                waits += u64::from(!actual["retry"].is_null());
                if let (true, Ok(MinuteAnswer::Held { receipt, .. })) = (hold, answer) {
                    open.push((done, receipt.unwrap()));
                }
            }
        }
        for (id, _) in open {
            oracle.ask(json!({"op": "release", "id": id, "cancel": false}));
        }
    }
    println!("memory: {done} steps, {refused} refusals, {waits} with a wait");
    assert!(refused > done / 20 && waits > done / 50);
}

#[test]
#[ignore = "needs the Python gateway"]
fn same_headers_as_python() {
    let mut oracle = Oracle::start();
    let mut random = Random(5);
    for _ in 0..20_000 {
        let mut headers = RateHeaders::default();
        let mut attempts = Vec::new();
        for _ in 0..=random.below(3) {
            let window = |random: &mut Random| Window {
                bounds: random_bounds(random),
                requests: random.below(15),
                tokens: random_tokens(random),
            };
            let windows: Vec<_> = (0..random.below(5)).map(|_| window(&mut random)).collect();
            let tokens = random_tokens(&mut random);
            let accepted = random.chance(75);
            let list: Vec<_> = windows
                .iter()
                .map(|w| json!([w.bounds.rpm, w.bounds.tpm, w.requests, w.tokens]))
                .collect();
            attempts.push(json!([accepted, tokens, list]));
            let answer = match accepted {
                true => MinuteAnswer::Held { receipt: None, windows },
                false => MinuteAnswer::Refused { retry_after: None, windows },
            };
            headers.record(&answer, tokens);
        }
        let status = *random.pick(&[200, 200, 201, 299, 300, 400, 429, 429, 503]);
        let expected = oracle.ask(json!({"op": "headers", "attempts": attempts, "status": status}));
        let actual: std::collections::BTreeMap<_, _> = headers.render(status).into_iter().collect();
        assert_eq!(json!(actual), expected, "{attempts:?} {status}");
    }
}

/// Many threads, small limits, a clock that moves while they run. Each window's log of
/// accepted calls must obey the limit, and at the end nothing may be left behind.
#[test]
fn never_over_admits_under_threads() {
    const RPM: u64 = 50;
    const TPM: u64 = 900;
    let team = Bounds { rpm: Some(RPM), tpm: Some(TPM) };
    let mut limits = gw_store_local::MinuteLimits::default();
    let mut clients = std::collections::BTreeMap::new();
    for id in ["a", "b", "c"] {
        clients.insert(id.to_owned(), Bounds { rpm: Some(30), tpm: Some(500) });
        limits.membership.insert(id.into(), "t".into());
        limits.client_models.insert((id.into(), "m".into()), Bounds { rpm: Some(20), tpm: None });
    }
    limits.clients = Some(clients);
    limits.teams = Some([("t".to_owned(), team)].into());
    limits.team_models.insert(("t".into(), "m".into()), Bounds { rpm: None, tpm: Some(600) });

    let (mut accepted, mut asked) = (0, 0);
    for round in 0..40 {
        let clock = FakeClock::new();
        let store = Arc::new(MemoryMinutes::clients(&limits, clock.clone()).unwrap());
        let (committed, tokens) = (AtomicU64::new(0), AtomicU64::new(0));
        let live = AtomicU64::new(0);
        std::thread::scope(|scope| {
            for thread in 0..8 {
                let (store, clock) = (&store, &clock);
                let (committed, tokens, live) = (&committed, &tokens, &live);
                scope.spawn(move || {
                    let mut random = Random(round * 100 + thread);
                    for _ in 0..3_000 {
                        // Less than a minute in total, so no charge expires in this round.
                        clock.pass(random.below(2_000_000));
                        let client = *random.pick(&["a", "b", "c"]);
                        let alias = *random.pick(&["m", "other"]);
                        let cost = random.below(40);
                        let (verdict, windows, hold) = store.try_hold(client, alias, cost).unwrap();
                        for window in windows {
                            assert!(window.bounds.rpm.is_none_or(|rpm| window.requests <= rpm));
                            assert!(window.bounds.tpm.is_none_or(|tpm| window.tokens <= tpm));
                        }
                        assert_eq!(hold.is_some(), verdict == Verdict::Accepted);
                        let Some(hold) = hold else { continue };
                        // Holds and charges of this team at this moment.
                        assert!(live.fetch_add(1, Ordering::SeqCst) < RPM);
                        if random.chance(50) {
                            std::thread::yield_now();
                        }
                        if random.chance(2) {
                            committed.fetch_add(1, Ordering::SeqCst);
                            tokens.fetch_add(cost, Ordering::SeqCst);
                            hold.commit();
                        } else {
                            live.fetch_sub(1, Ordering::SeqCst);
                            drop(hold);
                        }
                    }
                });
            }
        });
        // The team window holds exactly what was committed, nothing more.
        let (_, windows, hold) = store.try_hold("a", "m", 0).unwrap();
        drop(hold);
        let seen = windows.iter().find(|window| window.bounds == team).unwrap();
        assert_eq!(seen.requests, committed.load(Ordering::SeqCst));
        assert_eq!(seen.tokens, tokens.load(Ordering::SeqCst));
        assert!(seen.requests <= RPM && seen.tokens <= TPM);
        clock.pass(60_000_000_000);
        let (_, windows, _) = store.try_hold("a", "m", 0).unwrap();
        assert!(windows.iter().all(|window| window.requests == 0 && window.tokens == 0));
        accepted += seen.requests;
        asked += 24_000;
    }
    println!("threads: {asked} calls, {accepted} charged");
    assert!(accepted > 500);
}

/// With a clock that crosses many minutes, every sliding minute stays within the cap.
#[test]
fn every_sliding_minute_is_within_the_cap() {
    let clock = FakeClock::new();
    let bounds = Bounds { rpm: Some(100), tpm: Some(5_000) };
    let store = MemoryMinutes::app(bounds, clock.clone()).unwrap();
    let log = std::sync::Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for thread in 0..8 {
            let (store, clock, log) = (&store, &clock, &log);
            scope.spawn(move || {
                let mut random = Random(thread);
                for _ in 0..20_000 {
                    clock.pass(random.below(5_000_000));
                    let cost = random.below(100);
                    let before = clock.mono();
                    if matches!(store.charge("", "", cost), Ok(MinuteAnswer::Held { .. })) {
                        log.lock().unwrap().push((before, clock.mono(), cost));
                    }
                }
            });
        }
    });
    // A charge happened between its two readings. Counting only pairs that surely share a
    // minute never blames the store for the uncertainty.
    let log = log.into_inner().unwrap();
    for &(_, end, _) in &log {
        let minute = Duration::from_secs(60);
        let surely = log.iter().filter(|(from, to, _)| *from + minute > end && *to <= end);
        let (count, tokens) = surely.fold((0, 0), |(n, t), (_, _, cost)| (n + 1, t + cost));
        assert!(count <= 100 && tokens <= 5_000, "{count} {tokens}");
    }
    println!("sliding: {} charges", log.len());
    assert!(log.len() > 500);
}

#[tokio::test]
async fn receipts_work_once() {
    let bounds = Bounds { rpm: Some(1), tpm: None };
    let store = MemoryMinutes::app(bounds, Arc::new(SystemClock::new())).unwrap();
    let Ok(MinuteAnswer::Held { receipt: Some(receipt), .. }) = store.hold("", "", 1).await else {
        panic!("refused")
    };
    assert!(matches!(
        store.hold("", "", 1).await,
        Ok(MinuteAnswer::Refused { retry_after: None, .. })
    ));
    store.release(&receipt).await.unwrap();
    assert!(store.release(&receipt).await.is_err());
    assert!(store.commit(&receipt).await.is_err());
    assert!(matches!(store.charge("", "", 1), Ok(MinuteAnswer::Held { .. })));
}
