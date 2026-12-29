//! The Rust side of tests/differential.py. Reads one JSON command a line, answers in order.
//! `load` and `crash` run a whole workload instead.
#[path = "../tests/support/mod.rs"]
mod support;

use bytes::Bytes;
use gw_store_valkey_limits::{pyjson, *};
use serde_json::{Value as Json, json};
use std::{
    collections::{BTreeMap, HashMap},
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use support::TestClient;
use tokio::io::{AsyncBufReadExt, BufReader};

fn text(v: &Json) -> &str {
    v.as_str().expect("text")
}

/// {"n": source} | {"o": [[k, v]]} | [..] | string | bool | null
fn value(v: &Json) -> pyjson::Value {
    match v {
        Json::Null => pyjson::Value::Null,
        Json::Bool(b) => pyjson::Value::Bool(*b),
        Json::String(s) => pyjson::Value::text(s),
        Json::Array(items) => pyjson::Value::Array(items.iter().map(value).collect()),
        Json::Object(tag) => match tag.get("n") {
            Some(n) => pyjson::Value::Number(text(n).to_owned()),
            None => pyjson::Value::Object(
                tag["o"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|p| (text(&p[0]).to_owned(), value(&p[1])))
                    .collect(),
            ),
        },
        Json::Number(_) => panic!("untagged number"),
    }
}

fn bounds(v: &Json) -> Bounds {
    Bounds { rpm: v[0].as_u64(), tpm: v[1].as_u64() }
}

/// [[key, value], ...]
fn map<K: Ord, V>(v: &Json, key: impl Fn(&Json) -> K, item: impl Fn(&Json) -> V) -> BTreeMap<K, V> {
    v.as_array().into_iter().flatten().map(|p| (key(&p[0]), item(&p[1]))).collect()
}

fn owned(v: &Json) -> String {
    text(v).to_owned()
}

fn minutes(client: Arc<TestClient>, c: &Json) -> Result<ValkeyMinutes, ConfigError> {
    let pair = |v: &Json| (owned(&v[0]), owned(&v[1]));
    ValkeyMinutes::new(
        client,
        text(&c["ns"]),
        MinuteConfig {
            clients: c["clients"].is_array().then(|| map(&c["clients"], owned, bounds)),
            client_models: map(&c["client_models"], pair, bounds),
            teams: map(&c["teams"], owned, bounds),
            team_models: map(&c["team_models"], pair, bounds),
            membership: map(&c["membership"], owned, owned),
        },
    )
}

fn slot_config(c: &Json) -> SlotConfig {
    let caps = |v: &Json| v.is_array().then(|| map(v, owned, |n| n.as_u64().unwrap()));
    SlotConfig {
        clients: caps(&c["clients"]),
        teams: caps(&c["teams"]),
        membership: map(&c["membership"], owned, owned),
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
fn unhex<const N: usize>(v: &Json) -> [u8; N] {
    let s = text(v);
    std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
}

fn error(e: StoreError) -> Json {
    json!({ "error": format!("{e:?}") })
}
fn unit(r: Result<(), StoreError>) -> Json {
    r.map_or_else(error, |()| json!("ok"))
}

fn minute_answer(r: Result<MinuteAnswer, StoreError>) -> Json {
    let show = |w: Vec<Window>| -> Vec<Json> {
        w.into_iter().map(|w| json!([w.bounds.rpm, w.bounds.tpm, w.requests, w.tokens])).collect()
    };
    match r {
        Err(e) => error(e),
        Ok(MinuteAnswer::Held { receipt, windows }) => {
            json!({ "held": true, "receipt": receipt.map(|r| r.0), "windows": show(windows) })
        }
        Ok(MinuteAnswer::Refused { retry_after, windows }) => {
            json!({ "held": false, "retry": retry_after, "windows": show(windows) })
        }
    }
}

fn claim_answer(r: Result<ClaimAnswer, StoreError>) -> Json {
    match r {
        Err(e) => error(e),
        Ok(ClaimAnswer::Claimed(c)) => {
            json!({ "claim": [hex(&c.key), hex(&c.fingerprint), hex(&c.owner)] })
        }
        Ok(ClaimAnswer::Replay(r)) => json!({ "replay": [r.status, hex(&r.body), r.mime] }),
        Ok(ClaimAnswer::Refused { status, code, message }) => {
            json!({ "refused": [status, code, message] })
        }
    }
}

fn claim_of(v: &Json) -> Claim {
    Claim { key: unhex(&v[0]), fingerprint: unhex(&v[1]), owner: unhex(&v[2]) }
}

fn end_of(v: &Json) -> ClaimEnd {
    match text(&v[0]) {
        "release" => ClaimEnd::Release,
        "uncertain" => ClaimEnd::Uncertain,
        "stream" => ClaimEnd::CompleteWithoutReply,
        _ => {
            let body = text(&v[2]);
            let body: Vec<u8> = (0..body.len() / 2)
                .map(|i| u8::from_str_radix(&body[2 * i..2 * i + 2], 16).unwrap())
                .collect();
            ClaimEnd::Complete(StoredReply {
                status: v[1].as_u64().unwrap() as u16,
                body: Bytes::from(body),
                mime: owned(&v[3]),
            })
        }
    }
}

#[derive(Default)]
struct TestClock(AtomicU64);
impl Clock for TestClock {
    fn mono(&self) -> Duration {
        Duration::from_secs(self.0.load(Ordering::SeqCst))
    }
    fn wall(&self) -> f64 {
        0.0
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let client = Arc::new(TestClient::new(args[1].clone()));
    match args.get(2).map(String::as_str) {
        Some("load") => return load(client, serde_json::from_str(&args[3]).unwrap()).await,
        Some("crash") => return crash(client, serde_json::from_str(&args[3]).unwrap()).await,
        _ => {}
    }
    let clock = Arc::new(TestClock::default());
    let mut minute: HashMap<String, ValkeyMinutes> = HashMap::new();
    let mut slot: HashMap<String, ValkeySlots> = HashMap::new();
    let mut replay: HashMap<String, Box<dyn ReplayStore>> = HashMap::new();
    let mut shared: HashMap<String, ValkeyReplay> = HashMap::new();
    let mut memory_slot: HashMap<String, MemorySlots> = HashMap::new();
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await.unwrap() {
        let c: Json = serde_json::from_str(&line).unwrap();
        let ns = c["ns"].as_str().unwrap_or("").to_owned();
        let refused = json!({ "error": "Config" });
        let receipt = || MinuteReceipt(owned(&c["receipt"]));
        let answer = match text(&c["op"]) {
            "dumps" => c["values"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| pyjson::canonical(&value(v)).map_or(Json::Null, Json::String))
                .collect(),
            "minutes" => match minutes(client.clone(), &c) {
                Err(_) => refused,
                Ok(store) => {
                    let policy = json!(store.policy());
                    minute.insert(ns, store);
                    policy
                }
            },
            "admit" => minute_answer(
                minute[&ns]
                    .admit(text(&c["client"]), text(&c["alias"]), c["tokens"].as_u64().unwrap())
                    .await,
            ),
            "hold" => minute_answer(
                minute[&ns]
                    .hold(text(&c["client"]), text(&c["alias"]), c["tokens"].as_u64().unwrap())
                    .await,
            ),
            "commit" => unit(minute[&ns].commit(&receipt()).await),
            "release" => unit(minute[&ns].release(&receipt()).await),
            "rollback" => unit(minute[&ns].rollback(&receipt()).await),
            "settle" => unit(minute[&ns].settle(&receipt(), c["tokens"].as_u64().unwrap()).await),
            "slots" => match ValkeySlots::new(client.clone(), &ns, slot_config(&c)) {
                Err(_) => refused,
                Ok(store) => {
                    let policy = json!(store.policy());
                    slot.insert(ns, store);
                    policy
                }
            },
            "acquire" => match slot[&ns].acquire(text(&c["client"])).await {
                Err(e) => error(e),
                Ok(t) => json!({ "ticket": t.map(|t| t.0) }),
            },
            "give" => match slot[&ns].try_release(&SlotTicket(owned(&c["ticket"]))).await {
                Err(e) => error(e),
                Ok(found) => json!(found),
            },
            "pending" => match slot[&ns].pending(c["limit"].as_u64().unwrap() as u16).await {
                Err(e) => error(e),
                Ok(t) => t.into_iter().map(|t| t.0).collect(),
            },
            "memory_slots" => match MemorySlots::new(slot_config(&c)) {
                Err(_) => refused,
                Ok(store) => {
                    memory_slot.insert(ns, store);
                    json!("ok")
                }
            },
            "memory_acquire" => match memory_slot[&ns].acquire(text(&c["client"])).await {
                Err(e) => error(e),
                Ok(t) => json!({ "ticket": t.map(|t| t.0) }),
            },
            "memory_give" => {
                memory_slot[&ns].release(SlotTicket(owned(&c["ticket"]))).await;
                json!("ok")
            }
            "replay" => {
                let new = || {
                    let entries = c["entries"].as_u64().unwrap() as u32;
                    ValkeyReplay::new(client.clone(), &ns, entries, c["bytes"].as_u64().unwrap())
                };
                match new() {
                    Err(_) => refused,
                    Ok(store) => {
                        shared.insert(ns.clone(), new().unwrap());
                        replay.insert(ns, Box::new(store));
                        json!("ok")
                    }
                }
            }
            "memory_replay" => {
                let entries = c["entries"].as_u64().unwrap() as usize;
                let bytes = c["bytes"].as_u64().unwrap() as usize;
                let store = MemoryReplay::new(clock.clone(), entries, bytes).unwrap();
                replay.insert(ns, Box::new(store));
                json!("ok")
            }
            "clock" => {
                clock.0.store(c["now"].as_u64().unwrap(), Ordering::SeqCst);
                json!("ok")
            }
            "claim" => claim_answer(
                replay[&ns]
                    .claim(text(&c["scope"]), text(&c["key"]), text(&c["fingerprint"]))
                    .await,
            ),
            "end" => unit(replay[&ns].end(claim_of(&c["claim"]), end_of(&c["end"])).await),
            "inspect" => match shared[&ns].inspect_offline().await {
                Err(e) => error(e),
                Ok(n) => json!({ "active": n.active, "uncertain": n.uncertain }),
            },
            other => panic!("unknown operation {other}"),
        };
        println!("{answer}");
    }
}

/// xorshift, seeded from the command line.
#[derive(Clone)]
struct Dice(u64);
impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

async fn number(client: &TestClient, parts: &[&str]) -> i64 {
    let parts: Vec<_> = parts.iter().map(|p| p.as_bytes()).collect();
    match client.command(&parts).await {
        Ok(Reply::Int(n)) => n,
        other => panic!("{other:?}"),
    }
}

/// Mirror of `load` in differential.py. Reports what it charged, and every surprise.
async fn load(client: Arc<TestClient>, c: Json) {
    let minute = Arc::new(minutes(client.clone(), &c["minutes"]).unwrap());
    let slot = Arc::new(
        ValkeySlots::new(client.clone(), text(&c["slots"]["ns"]), slot_config(&c["slots"]))
            .unwrap(),
    );
    let replay =
        Arc::new(ValkeyReplay::new(client.clone(), text(&c["replay"]), 100_000, 1 << 20).unwrap());
    let totals: Arc<Mutex<BTreeMap<String, [u64; 2]>>> = Arc::default();
    let faults: Arc<Mutex<Vec<String>>> = Arc::default();
    let counts: Arc<[AtomicU64; 4]> = Arc::default();
    let until =
        tokio::time::Instant::now() + Duration::from_secs_f64(c["seconds"].as_f64().unwrap());
    let caps = map(&c["slots"]["clients"], owned, |n| n.as_i64().unwrap());
    let names: Vec<String> = caps.keys().cloned().collect();
    let mut tasks = Vec::new();
    for task in 0..c["tasks"].as_u64().unwrap() {
        let mut dice = Dice(c["seed"].as_u64().unwrap() * 1000 + task + 1);
        let (minute, slot, replay, client) =
            (minute.clone(), slot.clone(), replay.clone(), client.clone());
        let (totals, faults, counts, caps, names) =
            (totals.clone(), faults.clone(), counts.clone(), caps.clone(), names.clone());
        tasks.push(tokio::spawn(async move {
            let fault = |what: String| faults.lock().unwrap().push(what);
            while tokio::time::Instant::now() < until {
                let name = &names[dice.below(names.len() as u64) as usize];
                let key = format!("key-{}", dice.below(3000));
                let claim = match replay.claim("single", &key, &format!("[{key}]")).await {
                    Ok(ClaimAnswer::Claimed(claim)) => claim,
                    Ok(ClaimAnswer::Refused { status: 409, .. } | ClaimAnswer::Replay(_)) => {
                        counts[0].fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    other => {
                        fault(format!("claim {other:?}"));
                        continue;
                    }
                };
                let ticket = match slot.acquire(name).await {
                    Ok(Some(ticket)) => ticket,
                    Ok(None) => {
                        counts[1].fetch_add(1, Ordering::Relaxed);
                        if let Err(e) = replay.end(claim, ClaimEnd::Release).await {
                            fault(format!("end {e:?}"));
                        }
                        continue;
                    }
                    Err(e) => {
                        fault(format!("acquire {e:?}"));
                        continue;
                    }
                };
                let live = format!("live:{name}");
                if number(&client, &["INCR", &live]).await > caps[name] {
                    fault(format!("over the cap of {name}"));
                }
                let tokens = dice.below(50);
                let mut end = ClaimEnd::Release;
                match minute.hold(name, "m", tokens).await {
                    Ok(MinuteAnswer::Held { receipt: Some(receipt), .. }) => {
                        if dice.below(4) == 0 {
                            if let Err(e) = minute.release(&receipt).await {
                                fault(format!("release {e:?}"));
                            }
                        } else {
                            let actual = dice.below(80);
                            if let Err(e) = minute.commit(&receipt).await {
                                fault(format!("commit {e:?}"));
                            }
                            if number(&client, &["INCR", &format!("sent:{key}")]).await != 1 {
                                fault(format!("{key} sent twice"));
                            }
                            if let Err(e) = minute.settle(&receipt, actual).await {
                                fault(format!("settle {e:?}"));
                            }
                            let mut totals = totals.lock().unwrap();
                            let total = totals.entry(name.clone()).or_default();
                            total[0] += 1;
                            total[1] += actual;
                            counts[3].fetch_add(1, Ordering::Relaxed);
                            end = ClaimEnd::Complete(StoredReply {
                                status: 200,
                                mime: "application/json".into(),
                                body: Bytes::from(key.clone()),
                            });
                        }
                    }
                    Ok(MinuteAnswer::Refused { .. }) => {
                        counts[2].fetch_add(1, Ordering::Relaxed);
                    }
                    other => fault(format!("hold {other:?}")),
                }
                number(&client, &["DECR", &live]).await;
                slot.release(ticket).await;
                if let Err(e) = replay.end(claim, end).await {
                    fault(format!("end {e:?}"));
                }
            }
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let mut faults = faults.lock().unwrap().clone();
    faults.extend(client.refusals.lock().unwrap().iter().cloned());
    let counts: Vec<u64> = counts.iter().map(|n| n.load(Ordering::Relaxed)).collect();
    println!(
        "{}",
        json!({ "totals": *totals.lock().unwrap(), "faults": faults, "counts": counts })
    );
}

/// Claims keys until it kills itself at a random point. A line in the log is a send.
async fn crash(client: Arc<TestClient>, c: Json) {
    let replay = Arc::new(ValkeyReplay::new(client, text(&c["ns"]), 1_000_000, 1 << 20).unwrap());
    let mut dice = Dice(c["seed"].as_u64().unwrap() + 1);
    let log = std::fs::OpenOptions::new().append(true).open(text(&c["log"])).unwrap();
    let send = |key: &str| (&log).write_all(format!("rust {key}\n").as_bytes()).unwrap();
    // Any point, including in the middle of a command.
    let life = Duration::from_micros(2_000 + dice.below(c["life_us"].as_u64().unwrap()));
    std::thread::spawn(move || {
        std::thread::sleep(life);
        std::process::abort();
    });
    let from = c["from"].as_u64().unwrap();
    loop {
        let key = format!("k{}", from + dice.below(c["keys"].as_u64().unwrap()));
        let claim = replay.claim("single", &key, &key);
        let answer = if dice.below(4) == 0 {
            // A caller that leaves. The store must not lose or double anything.
            let patience = Duration::from_micros(dice.below(400));
            match tokio::time::timeout(patience, claim).await {
                Ok(answer) => answer,
                Err(_) => continue,
            }
        } else {
            claim.await
        };
        let claim = match answer {
            Ok(ClaimAnswer::Claimed(claim)) => claim,
            Ok(_) => continue,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(2)).await;
                continue;
            }
        };
        let end = match dice.below(6) {
            0 => ClaimEnd::Release,
            1 => ClaimEnd::Uncertain,
            2 => ClaimEnd::CompleteWithoutReply,
            _ => ClaimEnd::Complete(StoredReply {
                status: 200,
                mime: "application/json".into(),
                body: Bytes::from(key.clone()),
            }),
        };
        if end != ClaimEnd::Release {
            send(&key);
        }
        let _ = replay.end(claim, end).await;
    }
}
