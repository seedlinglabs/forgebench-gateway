//! SQLite replay against Python: apart, on one file, and all at once.
#![cfg(not(gw_loom))]

mod common;
use bytes::Bytes;
use common::*;
use gw_store_local::{ReplayCapacity, SqliteReplay};
use gw_types::{Claim, ClaimAnswer, ClaimEnd, ReplayStore, StoreError, StoredReply, SystemClock};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;

fn quiet() -> gw_store_local::Report {
    Arc::new(|text| panic!("{text}"))
}

fn claim_json(answer: &Result<ClaimAnswer, StoreError>) -> Value {
    match answer {
        Ok(ClaimAnswer::Claimed(_)) => json!({"claimed": true}),
        Ok(ClaimAnswer::Replay(reply)) => {
            let body: String = reply.body.iter().map(|b| format!("{b:02x}")).collect();
            json!({"replay": [reply.status, body, reply.mime]})
        }
        Ok(ClaimAnswer::Refused { status, code, message }) => {
            json!({"refused": [status, code, message]})
        }
        Err(_) => json!({"error": "unavailable"}),
    }
}

fn copy(claim: &Claim) -> Claim {
    Claim { key: claim.key, owner: claim.owner, fingerprint: claim.fingerprint }
}

/// As in the minutes test: one file from Python, one from native, one from both.
async fn differential(seed: u64, total: u64) {
    let directory = Directory::new(&format!("replay-{seed}"));
    let mut oracle = Oracle::start();
    let mut random = Random(seed);
    let (mut done, mut episode, mut replays, mut full) = (0, 0, 0, 0);
    while done < total {
        episode += 1;
        let clock = FakeClock::new();
        oracle.time(&clock);
        let capacity =
            ReplayCapacity { entries: 3 + random.below(12), bytes: random.below(12_000) };
        let paths = ["python", "native", "mixed"]
            .map(|name| directory.file(&format!("{name}{episode}.db")));
        for (store, path) in [("python", &paths[0]), ("mixed", &paths[2])] {
            oracle.ask(json!({
                "op": "replay", "store": store, "path": path,
                "entries": capacity.entries, "bytes": capacity.bytes,
            }));
        }
        let open = |path: &Path| SqliteReplay::new(path, capacity, clock.clone(), quiet()).unwrap();
        let (native, mixed) = (open(&paths[1]), open(&paths[2]));
        // (Python's id, native's claim, the mixed file's claim if native holds it)
        let mut held: Vec<(u64, Claim, Option<Claim>)> = Vec::new();
        for _ in 0..400 {
            done += 1;
            if random.chance(9) {
                clock.pass(match random.below(6) {
                    0 => 86_400_000_000_000,
                    1 => 3_600_000_000_000,
                    2 => random.below(90_000) * 1_000_000_000,
                    3 => random.below(4_000) * 1_000_000_000,
                    _ => random.wait(),
                });
                oracle.time(&clock);
            } else if !held.is_empty() && random.chance(60) {
                let index = random.below(held.len() as u64) as usize;
                // Sometimes end a claim twice. The second end must change nothing.
                let again = random.chance(10);
                let (id, own, shared) = if again {
                    let (id, own, shared) = &held[index];
                    (*id, copy(own), shared.as_ref().map(copy))
                } else {
                    held.swap_remove(index)
                };
                let how = *random.pick(&[
                    "release",
                    "uncertain",
                    "complete_stream",
                    "complete",
                    "complete",
                    "complete",
                ]);
                let size = match random.below(40) {
                    0 => 256 * 1024,
                    1 => 256 * 1024 + 1,
                    2 => 0,
                    _ => random.below(1_200),
                };
                let status = 200 + random.below(3) as u16;
                let mime = match random.below(20) {
                    0 => "\u{e9}".repeat(1_024),
                    1 => "a".repeat(1_025),
                    _ => "application/json".to_owned(),
                };
                let end = || match how {
                    "release" => ClaimEnd::Release,
                    "uncertain" => ClaimEnd::Uncertain,
                    "complete_stream" => ClaimEnd::CompleteWithoutReply,
                    _ => ClaimEnd::Complete(StoredReply {
                        status,
                        mime: mime.clone(),
                        body: Bytes::from(vec![7; size as usize]),
                    }),
                };
                let ask = |id: u64| {
                    json!({
                        "op": "end", "id": id, "again": again, "how": how, "status": status,
                        "size": size, "byte": 7, "mime": mime,
                    })
                };
                assert_eq!(oracle.ask(ask(id * 2)), json!({}));
                native.end(own, end()).await.unwrap();
                match shared {
                    Some(claim) => mixed.end(claim, end()).await.unwrap(),
                    None => assert_eq!(oracle.ask(ask(id * 2 + 1)), json!({})),
                }
            } else {
                let scope = *random.pick(&["single", "client:a", "client:\u{e9}\u{1f600}"]);
                let key = match random.below(30) {
                    0 => String::new(),
                    1 => " \t ".into(),
                    2 => "k".repeat(129),
                    3 => "k".repeat(128),
                    4 => "caf\u{e9}".into(),
                    5 => "a\u{7f}".into(),
                    6 => "a\tb".into(),
                    7 => "\u{a0}k".into(),
                    n => format!("{}k {}\t", " ".repeat(n as usize % 3), n % 6),
                };
                let fingerprint = *random.pick(&["one", "one", "one", "two \u{e9}"]);
                let ask = |store: &str, id: u64| {
                    json!({
                        "op": "claim", "store": store, "id": id, "scope": scope, "key": key,
                        "fingerprint": fingerprint,
                    })
                };
                let expected = oracle.ask(ask("python", done * 2));
                let own = native.claim(scope, &key, fingerprint).await;
                assert_eq!(claim_json(&own), expected, "step {done} {key:?}");
                let mut shared = None;
                if random.chance(50) {
                    let answer = mixed.claim(scope, &key, fingerprint).await;
                    assert_eq!(claim_json(&answer), expected, "step {done}, mixed");
                    if let Ok(ClaimAnswer::Claimed(claim)) = answer {
                        shared = Some(claim);
                    }
                } else {
                    assert_eq!(oracle.ask(ask("mixed", done * 2 + 1)), expected, "step {done}");
                }
                replays += u64::from(expected.get("replay").is_some());
                full += u64::from(expected["refused"][0] == 503);
                if let Ok(ClaimAnswer::Claimed(claim)) = own {
                    held.push((done, claim, shared));
                }
            }
        }
        let [expected, native_rows, mixed_rows] =
            paths.each_ref().map(|path| oracle.ask(json!({"op": "dump", "path": path})));
        assert_eq!(native_rows, expected);
        assert_eq!(mixed_rows, expected);
        drop((native, mixed));
        for path in &paths {
            std::fs::remove_file(path).unwrap();
        }
    }
    println!("replay: {done} steps, {episode} files, {replays} replays, {full} times full");
    assert!(replays > done / 100 && full > 0);
}

#[tokio::test]
#[ignore = "needs the Python gateway"]
async fn same_as_python_1() {
    differential(21, steps(30_000)).await;
}
#[tokio::test]
#[ignore = "needs the Python gateway"]
async fn same_as_python_2() {
    differential(22, steps(30_000)).await;
}
#[tokio::test]
#[ignore = "needs the Python gateway"]
async fn same_as_python_3() {
    differential(23, steps(30_000)).await;
}
#[tokio::test]
#[ignore = "needs the Python gateway"]
async fn same_as_python_4() {
    differential(24, steps(30_000)).await;
}

/// Three Python processes and 16 native tasks race for the same 300 keys. Each key is
/// won once, and everyone else gets the winner's reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs the Python gateway"]
async fn each_key_is_won_once_across_languages() {
    const KEYS: usize = 300;
    let directory = Directory::new("replay-race");
    let path = directory.file("replay.db");
    let mut processes: Vec<_> = (0..3).map(|_| Oracle::start()).collect();
    for process in &mut processes {
        process.time(&FakeClock::new()); // Wait until Python has started.
    }
    for process in &mut processes {
        process.send(&json!({"op": "race", "what": "replay", "path": path, "count": KEYS}));
    }
    let mut tasks = Vec::new();
    for _ in 0..2 {
        let clock = Arc::new(SystemClock::new());
        let store = Arc::new(SqliteReplay::new(&path, Default::default(), clock, quiet()).unwrap());
        for _ in 0..8 {
            let store = store.clone();
            tasks.push(tokio::spawn(async move {
                let mut won = 0;
                for index in 0..KEYS {
                    let (key, body) = (format!("key-{index}"), format!("answer-{index}"));
                    loop {
                        match store.claim("client:c", &key, "same").await.unwrap() {
                            ClaimAnswer::Claimed(claim) => {
                                let reply = StoredReply {
                                    status: 200,
                                    mime: "application/json".into(),
                                    body: body.into(),
                                };
                                store.end(claim, ClaimEnd::Complete(reply)).await.unwrap();
                                won += 1;
                                break;
                            }
                            ClaimAnswer::Replay(reply) => {
                                assert_eq!(reply.body, body);
                                break;
                            }
                            ClaimAnswer::Refused { code, .. } => {
                                assert_eq!(code, "idempotency_key_in_flight");
                                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                            }
                        }
                    }
                }
                won
            }));
        }
    }
    let mut native = 0;
    for task in tasks {
        native += task.await.unwrap();
    }
    let python: u64 = processes.iter_mut().map(|p| p.receive()["accepted"].as_u64().unwrap()).sum();
    println!("replay race: native {native}, python {python}, keys {KEYS}");
    assert_eq!(native + python, KEYS as u64);
}

/// A claim whose caller left must not block the key, and its late release must not free the
/// key for a third call while the retry owns it: that would send, and bill, twice.
#[tokio::test]
async fn abandoned_claims_are_released() {
    let directory = Directory::new("replay-abandon");
    let gate = GateClock::new();
    let path = directory.file("replay.db");
    let store = SqliteReplay::new(&path, Default::default(), gate.clone(), quiet()).unwrap();
    for leave in [Leave::Queued, Leave::Working, Leave::Answered] {
        let key = format!("{leave:?}");
        let other = format!("{leave:?} other");
        abandon(&gate, leave, store.claim("single", &other, "f"), store.claim("single", &key, "f"));
        // The retry is in the queue before the worker can go on.
        let mut retry = Box::pin(store.claim("single", &key, "f"));
        if leave != Leave::Answered {
            start(&mut retry);
        }
        gate.open();
        let retry = retry.await;
        let Ok(ClaimAnswer::Claimed(claim)) = retry else { panic!("{leave:?}: {retry:?}") };
        store.drain().await;
        let third = store.claim("single", &key, "f").await;
        let Ok(ClaimAnswer::Refused { code, .. }) = third else { panic!("{leave:?}: {third:?}") };
        assert_eq!(code, "idempotency_key_in_flight", "{leave:?}");
        store.end(claim, ClaimEnd::Release).await.unwrap();
    }
}

#[tokio::test]
async fn fails_closed() {
    let directory = Directory::new("replay-closed");
    let path = directory.file("replay.db");
    let open = |path: &Path, entries, bytes| {
        let capacity = ReplayCapacity { entries, bytes };
        SqliteReplay::new(path, capacity, FakeClock::new(), quiet())
    };
    assert!(open(Path::new("replay.db"), 5, 5).is_err());
    assert!(open(&path, 0, 5).is_err());
    assert!(open(&path, 1 << 63, 5).is_err());
    let store = open(&path, 5, 100).unwrap();
    let claim = async |store: &SqliteReplay, key: &str| store.claim("single", key, "f").await;
    let Ok(ClaimAnswer::Claimed(first)) = claim(&store, "a").await else { panic!() };
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 1, "temporary file left");
    assert_eq!(claim(&open(&path, 6, 100).unwrap(), "b").await, Err(StoreError::Unavailable));

    let mode = |path: &Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    mode(&path, 0o640);
    assert_eq!(claim(&store, "b").await, Err(StoreError::Unavailable));
    mode(&path, 0o600);
    mode(&directory.0, 0o750);
    assert_eq!(claim(&store, "b").await, Err(StoreError::Unavailable));
    mode(&directory.0, 0o700);

    // Only a claim may create the file, so an end after a loss is an error.
    let aside = directory.file("aside.db");
    std::fs::rename(&path, &aside).unwrap();
    let lost = store.end(copy(&first), ClaimEnd::Release).await;
    assert_eq!(lost, Err(StoreError::Unavailable));
    assert!(!path.exists());
    std::os::unix::fs::symlink(&aside, &path).unwrap();
    assert_eq!(claim(&store, "b").await, Err(StoreError::Unavailable), "symbolic link");
    std::fs::remove_file(&path).unwrap();
    std::fs::rename(&aside, &path).unwrap();
    store.end(first, ClaimEnd::Release).await.unwrap();
    assert!(matches!(claim(&store, "a").await, Ok(ClaimAnswer::Claimed(_))));
}

/// Rust prints 2**-25 as 0.000000029802322387695313 and Python as 2.9802322387695312e-08.
/// The other language must still see the same request, or a retry would be billed twice.
#[tokio::test]
#[ignore = "needs the Python gateway"]
async fn float_fingerprints_match_across_languages() {
    use gw_types::{Number, PyStyle, Value as Json, py_dumps};
    let directory = Directory::new("replay-floats");
    let path = directory.file("replay.db");
    let clock = FakeClock::new();
    let mut oracle = Oracle::start();
    oracle.time(&clock);
    let mut random = Random(77);
    let mut values = vec![2f64.powi(-25), 1e16, 1e-5, 1e-4, 1.0, -0.0, 5e-324, f64::MAX, 0.1];
    while values.len() < 5_000 {
        values.push(f64::from_bits(random.next()));
        values.push(2f64.powi(random.below(200) as i32 - 100));
        values.retain(|value| value.is_finite());
    }
    let bits: Vec<_> = values.iter().map(|value| value.to_bits()).collect();
    oracle.ask(json!({
        "op": "replay", "store": "s", "path": path, "entries": 10_000, "bytes": 1_000,
    }));
    assert_eq!(oracle.ask(json!({"op": "claim_floats", "store": "s", "bits": bits})), json!({}));
    let capacity = ReplayCapacity { entries: 10_000, bytes: 1_000 };
    let store = SqliteReplay::new(&path, capacity, clock, quiet()).unwrap();
    for (index, value) in values.iter().enumerate() {
        let number = Json::Number(Number::from_f64(*value).unwrap());
        let body = Json::Object(vec![("x".to_owned(), number)]);
        let text = py_dumps(&vec!["/v1".into(), body].into(), PyStyle::CanonicalSorted).unwrap();
        let answer = store.claim("single", &format!("key-{index}"), &text).await;
        // "In flight" means the same request. Another text would be "reused".
        let Ok(ClaimAnswer::Refused { code, .. }) = answer else { panic!("{answer:?}") };
        assert_eq!(code, "idempotency_key_in_flight", "{text}");
    }
}
