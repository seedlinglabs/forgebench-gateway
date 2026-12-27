//! SQLite minutes against Python: apart, on one file, and all at once.
#![cfg(not(gw_loom))]

mod common;
use common::*;
use gw_store_local::{MinuteLimits, SqliteMinutes};
use gw_types::{Bounds, Clock, MinuteAnswer, MinuteReceipt, MinuteStore, StoreError, SystemClock};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

fn quiet() -> gw_store_local::Report {
    Arc::new(|text| panic!("{text}"))
}

/// Three files get the same schedule: one from Python, one from native, and one from both
/// in turn. All answers and, at the end of each episode, all rows must be equal.
async fn differential(seed: u64, total: u64) {
    let directory = Directory::new(&format!("minutes-{seed}"));
    let mut oracle = Oracle::start();
    let mut random = Random(seed);
    let (mut done, mut refused, mut episode, mut native_turns) = (0, 0, 0, 0);
    while done < total {
        episode += 1;
        let clock = FakeClock::new();
        oracle.time(&clock);
        let limits = random_limits(&mut random);
        let paths = ["python", "native", "mixed"]
            .map(|name| directory.file(&format!("{name} #%?{episode}.db")));
        let open = |path: &Path| SqliteMinutes::open(path, &limits, clock.clone(), quiet());
        let python = |oracle: &mut Oracle, store: &str, path: &Path| {
            oracle.ask(limits_json(&limits, store, json!(path)))
        };
        // Either side may create the mixed file.
        let native_first = random.chance(50);
        let early = native_first.then(|| open(&paths[2]));
        let answer = python(&mut oracle, "mixed", &paths[2]);
        assert_eq!(answer, python(&mut oracle, "python", &paths[0]));
        let mixed = early.unwrap_or_else(|| open(&paths[2]));
        let native = open(&paths[1]);
        assert_eq!(native.is_err(), answer != json!({}), "{limits:?}");
        assert_eq!(native.is_err(), mixed.is_err());
        let (Ok(native), Ok(mixed)) = (native, mixed) else {
            done += 1;
            continue;
        };
        // (Python's id, native's receipt, the mixed file's receipt if native holds it)
        type Held = (u64, MinuteReceipt, Option<MinuteReceipt>);
        let mut held: Vec<Held> = Vec::new();
        let mut charged: Vec<Held> = Vec::new();
        for _ in 0..400 {
            done += 1;
            let native_turn = random.chance(50);
            if random.chance(20) {
                clock.pass(random.wait());
                if random.chance(10) {
                    clock.step_wall(random.below(40) as f64 / 3.0 - 6.0);
                }
                oracle.time(&clock);
            } else if !held.is_empty() && random.chance(40) {
                let item = held.swap_remove(random.below(held.len() as u64) as usize);
                let (id, own, shared) = &item;
                let commit = random.chance(70);
                let cancel = random.chance(50);
                let end = |id: u64, shared: bool| {
                    let id = id * 2 + u64::from(shared);
                    match commit {
                        true => json!({"op": "commit", "id": id}),
                        false => json!({"op": "release", "id": id, "cancel": cancel}),
                    }
                };
                assert_eq!(oracle.ask(end(*id, false))["status"], 200);
                for (store, receipt) in [(&native, Some(own)), (&mixed, shared.as_ref())] {
                    match (receipt, commit) {
                        (Some(receipt), true) => store.commit(receipt).await.unwrap(),
                        (Some(receipt), false) => store.release(receipt).await.unwrap(),
                        (None, _) => assert_eq!(oracle.ask(end(*id, true))["status"], 200),
                    }
                }
                if commit {
                    charged.push(item);
                }
            } else if !charged.is_empty() && random.chance(20) {
                // Often long after the row has expired.
                let (id, own, shared) =
                    charged.swap_remove(random.below(charged.len() as u64) as usize);
                let actual = random_tokens(&mut random);
                let settle = |id: u64| json!({"op": "settle", "id": id, "actual": actual});
                assert_eq!(oracle.ask(settle(id * 2))["status"], 200);
                native.settle(&own, actual).await.unwrap();
                match shared {
                    Some(receipt) => mixed.settle(&receipt, actual).await.unwrap(),
                    None => assert_eq!(oracle.ask(settle(id * 2 + 1))["status"], 200),
                }
            } else {
                let hold = random.chance(50);
                let (client, alias) = (*random.pick(&CLIENTS), *random.pick(&ALIASES));
                let tokens = random_tokens(&mut random);
                let ask = |store: &str, id: u64| {
                    json!({
                        "op": "reserve", "store": store, "id": id, "client": client,
                        "alias": alias, "tokens": tokens, "hold": hold,
                    })
                };
                let reserve = async |store: &SqliteMinutes| match hold {
                    true => store.hold(client, alias, tokens).await,
                    false => store.charge(client, alias, tokens).await,
                };
                let expected = oracle.ask(ask("python", done * 2));
                let own = reserve(&native).await;
                assert_eq!(answer_json(&own, tokens), expected, "step {done}");
                let mut shared = None;
                if native_turn {
                    native_turns += 1;
                    let answer = reserve(&mixed).await;
                    assert_eq!(answer_json(&answer, tokens), expected, "step {done}, mixed");
                    if let Ok(MinuteAnswer::Held { receipt, .. }) = answer {
                        shared = receipt;
                    }
                } else {
                    assert_eq!(oracle.ask(ask("mixed", done * 2 + 1)), expected, "step {done}");
                }
                refused += u64::from(expected["status"] == 429);
                if let Ok(MinuteAnswer::Held { receipt, .. }) = own {
                    let list = if hold { &mut held } else { &mut charged };
                    list.push((done, receipt.unwrap(), shared));
                }
            }
        }
        let [expected, native_rows, mixed_rows] =
            paths.each_ref().map(|path| oracle.ask(json!({"op": "dump", "path": path})));
        assert_eq!(native_rows, expected);
        assert_eq!(mixed_rows, expected);
        for (id, _, shared) in held {
            oracle.ask(json!({"op": "release", "id": id * 2, "cancel": false}));
            if shared.is_none() {
                oracle.ask(json!({"op": "release", "id": id * 2 + 1, "cancel": false}));
            }
        }
        drop((native, mixed));
        for path in &paths {
            std::fs::remove_file(path).unwrap();
        }
    }
    println!(
        "sqlite minutes: {done} steps, {episode} policies, {refused} refusals, \
         {native_turns} native turns in the mixed file"
    );
    assert!(refused > done / 20);
}

#[tokio::test]
async fn same_as_python_1() {
    differential(1, steps(30_000)).await;
}
#[tokio::test]
async fn same_as_python_2() {
    differential(2, steps(30_000)).await;
}
#[tokio::test]
async fn same_as_python_3() {
    differential(3, steps(30_000)).await;
}
#[tokio::test]
async fn same_as_python_4() {
    differential(4, steps(30_000)).await;
}

fn one_client(rpm: u64, tpm: u64) -> MinuteLimits {
    let bounds = Bounds { rpm: Some(rpm), tpm: Some(tpm) };
    MinuteLimits { clients: Some([("c".to_owned(), bounds)].into()), ..Default::default() }
}

/// Three Python processes and 16 native tasks in two stores share one file on real clocks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn both_languages_at_once_reach_the_cap_exactly() {
    for (rpm, tpm, tokens, most) in [(300, 1_000_000, 3, 300), (10_000, 1_000, 3, 333)] {
        let directory = Directory::new(&format!("race-{rpm}"));
        let path = directory.file("minutes.db");
        let limits = one_client(rpm, tpm);
        let clock = Arc::new(SystemClock::new());
        let mut processes: Vec<_> = (0..3).map(|_| Oracle::start()).collect();
        for process in &mut processes {
            process.time(&FakeClock::new()); // Wait until Python has started.
        }
        for process in &mut processes {
            process.send(&json!({
                "op": "race", "what": "minutes", "path": path, "rpm": rpm, "tpm": tpm,
                "tokens": tokens, "count": 200,
            }));
        }
        let start = std::time::Instant::now();
        let accepted = Arc::new(AtomicU64::new(0));
        let mut tasks = Vec::new();
        for _ in 0..2 {
            let store =
                Arc::new(SqliteMinutes::open(&path, &limits, clock.clone(), quiet()).unwrap());
            for task in 0..8 {
                let (store, accepted) = (store.clone(), accepted.clone());
                tasks.push(tokio::spawn(async move {
                    for index in 0..60 {
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                        let answer = if (index + task) % 2 == 0 {
                            store.charge("c", "m", tokens).await
                        } else {
                            store.hold("c", "m", tokens).await
                        };
                        if let MinuteAnswer::Held { receipt, .. } = answer.unwrap() {
                            if (index + task) % 2 != 0 {
                                store.commit(&receipt.unwrap()).await.unwrap();
                            }
                            accepted.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }));
            }
        }
        for task in tasks {
            task.await.unwrap();
        }
        let native = accepted.load(Ordering::SeqCst);
        let python: u64 =
            processes.iter_mut().map(|p| p.receive()["accepted"].as_u64().unwrap()).sum();
        assert!(start.elapsed().as_secs() < 55, "too slow to stay within one minute");
        println!("race: native {native}, python {python}, cap {most}");
        assert_eq!(native + python, most);
        assert!(native > 0 && python > 0);
    }
}

/// Abandon calls at random moments. No hold may stay behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoned_calls_leave_nothing() {
    let directory = Directory::new("abandon");
    let path = directory.file("minutes.db");
    let clock = FakeClock::new();
    let store = Arc::new(
        SqliteMinutes::open(&path, &one_client(1_000_000, u64::MAX), clock, quiet()).unwrap(),
    );
    let kept = Arc::new(AtomicU64::new(0));
    let mut tasks = Vec::new();
    for task in 0..8 {
        let (store, kept) = (store.clone(), kept.clone());
        tasks.push(tokio::spawn(async move {
            let mut random = Random(task);
            for _ in 0..1_000 {
                let limit = std::time::Duration::from_micros(random.below(600));
                let held = tokio::time::timeout(limit, store.hold("c", "m", 1)).await;
                let Ok(Ok(MinuteAnswer::Held { receipt: Some(receipt), .. })) = held else {
                    continue;
                };
                let limit = std::time::Duration::from_micros(random.below(600));
                if let Ok(done) = tokio::time::timeout(limit, store.commit(&receipt)).await {
                    done.unwrap();
                    kept.fetch_add(1, Ordering::SeqCst);
                } else {
                    // The caller still owns the hold if the commit never started.
                    store.release(&receipt).await.unwrap();
                }
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    store.drain().await;
    let Ok(MinuteAnswer::Held { windows, .. }) = store.charge("c", "m", 1).await else { panic!() };
    let kept = kept.load(Ordering::SeqCst);
    println!("abandoned: {kept} of 8000 kept");
    assert_eq!(windows[0].requests, kept);
    assert!(kept > 100 && kept < 7_900);
}

#[tokio::test]
async fn fails_closed() {
    let directory = Directory::new("closed");
    let path = directory.file("minutes.db");
    let clock: Arc<dyn Clock> = FakeClock::new();
    let open = |path: &Path, limits: &MinuteLimits| {
        SqliteMinutes::open(path, limits, clock.clone(), quiet())
    };
    let store = open(&path, &one_client(5, 100)).unwrap();
    assert!(open(&path, &one_client(6, 100)).is_err(), "changed limits");
    assert!(open(Path::new("minutes.db"), &one_client(5, 100)).is_err(), "relative path");
    assert!(open(&directory.file("none/minutes.db"), &one_client(5, 100)).is_err());
    assert!(matches!(store.hold("nobody", "m", 1).await, Err(StoreError::Missing)));

    let Ok(MinuteAnswer::Held { receipt: Some(receipt), .. }) = store.charge("c", "m", 1).await
    else {
        panic!()
    };
    // Only a hold can be committed, and a failed commit gives its row back.
    assert_eq!(store.commit(&receipt).await, Err(StoreError::Missing));
    let Ok(MinuteAnswer::Held { windows, .. }) = store.charge("c", "m", 1).await else { panic!() };
    assert_eq!(windows[0].requests, 0);

    // A deleted file must not go on counting in private, and a restored one works again.
    let aside = directory.file("aside.db");
    std::fs::rename(&path, &aside).unwrap();
    assert!(matches!(store.charge("c", "m", 1).await, Err(StoreError::Unavailable)));
    assert!(!path.exists());
    std::fs::rename(&aside, &path).unwrap();
    let Ok(MinuteAnswer::Held { windows, .. }) = store.charge("c", "m", 1).await else { panic!() };
    assert_eq!(windows[0].requests, 1);

    // Another process holds the write lock for longer than two seconds.
    let blocker = rusqlite::Connection::open(&path).unwrap();
    blocker.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(matches!(store.charge("c", "m", 1).await, Err(StoreError::Unavailable)));
    blocker.execute_batch("UPDATE minute_calls SET tokens='-1'; COMMIT").unwrap();
    assert!(matches!(store.charge("c", "m", 1).await, Err(StoreError::Unavailable)), "bad row");
    blocker.execute_batch("DELETE FROM minute_calls").unwrap();
    assert!(store.charge("c", "m", 1).await.is_ok());
}

/// A policy that Python refuses is refused here, and the other way round.
#[tokio::test]
async fn refuses_the_same_policies() {
    let mut oracle = Oracle::start();
    let b = || Bounds { rpm: Some(1), tpm: None };
    let map = |names: &[&str]| Some(names.iter().map(|n| (n.to_string(), b())).collect());
    let key = |a: &str, m: &str| [((a.to_owned(), m.to_owned()), b())].into();
    let member = |c: &str, t: &str| [(c.to_owned(), t.to_owned())].into();
    let base = MinuteLimits::default;
    let cases = [
        (true, MinuteLimits { clients: map(&["a"]), ..base() }),
        (true, MinuteLimits { clients: map(&[]), ..base() }),
        (true, MinuteLimits { clients: map(&["a"]), client_models: key("a", "m"), ..base() }),
        (false, MinuteLimits { clients: map(&["a"]), client_models: key("b", "m"), ..base() }),
        (
            false,
            MinuteLimits { clients: map(&["a"]), client_models: key("a", " \u{1c}"), ..base() },
        ),
        (true, MinuteLimits { teams: map(&["t"]), membership: member("a", "t"), ..base() }),
        (false, MinuteLimits { teams: map(&["t"]), membership: member("a", "u"), ..base() }),
        (false, MinuteLimits { teams: map(&["t"]), ..base() }),
        (false, MinuteLimits { teams: map(&[]), membership: member("a", "t"), ..base() }),
        (
            false,
            MinuteLimits {
                teams: map(&["\u{2003}"]),
                membership: member("a", "\u{2003}"),
                ..base()
            },
        ),
    ];
    for (valid, limits) in cases {
        let python = oracle.ask(limits_json(&limits, "s", Value::Null));
        assert_eq!(python == json!({}), valid, "{limits:?}");
        assert_eq!(limits.validate().is_ok(), valid, "{limits:?}");
    }
}
