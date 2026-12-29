//! 200 clients in 20 teams with random calls, a store that goes away for 1, 5 and 30 seconds or
//! loses its replies, and a clock that crosses midnight and the end of a month. Every row is
//! checked against what the provider really did, and the whole command trace is replayed in
//! Python's `tests/budget_model.py`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_types::*;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, Sum, Trouble, date};
use support::{Act, Hooks, Last, Provider, Request, Writer};

const CLIENTS: usize = 200;
const CALLS: usize = 12;
/// 31 December 2026, 23:58:00 UTC: a day, a month and a year end two minutes later.
const NEW_YEAR: i64 = 1_798_761_480;
/// 15 December, 23:58:00: only the day ends.
const MIDNIGHT: i64 = 1_797_379_080;

struct Random(u64);
impl Random {
    fn next(&mut self, below: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % below
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Fine,
    Cut,
    Refused,
    Connect,
    Read,
    /// The client leaves right after the head.
    Leaves,
}

#[derive(Clone, Copy, Debug)]
struct Plan {
    kind: Kind,
    stream: bool,
    prompt: u64,
    completion: u64,
    delay: Duration,
}

impl Plan {
    fn random(random: &mut Random) -> Self {
        let kind = match random.next(12) {
            0 => Kind::Cut,
            1 => Kind::Refused,
            2 => Kind::Connect,
            3 => Kind::Read,
            4 => Kind::Leaves,
            _ => Kind::Fine,
        };
        Self {
            kind,
            stream: kind == Kind::Leaves || random.next(2) == 0,
            // Sometimes more than was held.
            prompt: random.next(40),
            completion: 1 + random.next(60),
            delay: Duration::from_millis(random.next(4000)),
        }
    }
    fn act(&self) -> Act {
        let Self { prompt, completion, .. } = self;
        let usage = format!(
            r#""usage":{{"prompt_tokens":{prompt},"completion_tokens":{completion},"total_tokens":{}}}"#,
            prompt + completion
        );
        let last = if self.kind == Kind::Cut { Last::Cut } else { Last::Clean };
        match (self.kind, self.stream) {
            (Kind::Refused, _) => Act::json(400, r#"{"error":{"message":"no"}}"#),
            (Kind::Connect, _) => Act::Fail("connect".into()),
            (Kind::Read, _) => Act::Fail("read".into()),
            (_, true) => {
                let first = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"}}]}\n\n";
                let report = format!("data: {{\"choices\":[],{usage}}}\n\n");
                Act::events(&[first, &report, "data: [DONE]\n\n"], last)
            }
            (_, false) => {
                let message =
                    r#""choices":[{"index":0,"message":{"role":"assistant","content":"a"}}]"#;
                let mut act = Act::json(200, &format!("{{{message},{usage}}}"));
                if let Act::Answer { last: end, .. } = &mut act {
                    *end = last;
                }
                act
            }
        }
    }
    /// What a working store has to record. `None` is a pending hold.
    fn truth(&self) -> Option<u128> {
        match self.kind {
            // What the provider had sent by then is read, and here that is everything.
            Kind::Fine | Kind::Leaves => Some(u128::from(3 * self.prompt + 15 * self.completion)),
            Kind::Connect => Some(0),
            _ => None,
        }
    }
}

async fn run(seed: u64, start: i64, reply_lost: bool) -> Vec<serde_json::Value> {
    let ledger = Model::new(start, Hooks::default());
    let plans: Arc<Mutex<Vec<Plan>>> = Arc::default();
    let table = plans.clone();
    let provider = Provider::choosing(Box::new(move |request: &Request| {
        let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
        let text = body["messages"][0]["content"].as_str().unwrap();
        let plan = table.lock().unwrap()[text[4..].parse::<usize>().unwrap()];
        (plan.act(), plan.delay)
    }));
    let mut caps = std::collections::HashMap::new();
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    for client in 0..CLIENTS {
        let name = format!("c{client}");
        let own = Cap {
            scope: format!("client:{name}"),
            daily: Some(Units(1_000 + u128::from(random.next(6_000)))),
            monthly: (client % 3 == 0).then_some(Units(9_000)),
        };
        let team = Cap {
            scope: format!("team:t{}", client % 20),
            daily: Some(Units(30_000)),
            monthly: Some(Units(60_000)),
        };
        caps.insert(name, Arc::from([own, team]));
    }
    let mut parts = support::parts(&provider);
    parts.budget = Some(Budget {
        store: Arc::new(ledger.clone()),
        buffered: None,
        caps,
        price: support::prices(&[("openai", "gpt-4o-mini")]),
        unsettled: Unsettled::default(),
        early_notes: false,
    });
    let attempts = Attempts::new(support::settings(), parts);
    let target = Arc::new(support::target("openai", "gpt-4o-mini"));

    let truths: Arc<Mutex<BTreeMap<String, Option<u128>>>> = Arc::default();

    // The store fails three times. `epoch` moves at every change.
    let epoch = Arc::new(AtomicU64::new(0));
    let trouble = tokio::spawn({
        let (ledger, epoch) = (ledger.clone(), epoch.clone());
        let kind = if reply_lost { Trouble::ReplyLost } else { Trouble::Down };
        async move {
            for seconds in [1, 5, 30] {
                tokio::time::sleep(Duration::from_secs(25)).await;
                epoch.fetch_add(1, SeqCst);
                *ledger.trouble.lock().unwrap() = kind;
                tokio::time::sleep(Duration::from_secs(seconds)).await;
                *ledger.trouble.lock().unwrap() = Trouble::None;
                epoch.fetch_add(1, SeqCst);
            }
        }
    });
    let mut clients = Vec::new();
    for client in 0..CLIENTS {
        let (attempts, ledger, target) = (attempts.clone(), ledger.clone(), target.clone());
        let (plans, epoch, truths) = (plans.clone(), epoch.clone(), truths.clone());
        let mut random =
            Random(seed.wrapping_add(client as u64 * 7919).wrapping_mul(0x2545_F491_4F6C_DD1D) | 1);
        clients.push(tokio::spawn(async move {
            let scope = format!(":client:c{client}");
            let mine = |ledger: &Model| -> Vec<(String, Option<u128>)> {
                let tables = ledger.tables.lock().unwrap();
                let lost = ledger.lost.lock().unwrap();
                let own = tables.attempts.iter().filter(|(_, e)| e.scopes[0].0.ends_with(&scope));
                // Of a lost reservation nobody can say when it gets its row.
                let own = own.filter(|(id, _)| !lost.contains(*id));
                own.map(|(id, e)| (id.clone(), e.actual)).collect()
            };
            let mut rows = 0;
            for _ in 0..CALLS {
                tokio::time::sleep(Duration::from_millis(random.next(25_000))).await;
                let plan = Plan::random(&mut random);
                let number = {
                    let mut plans = plans.lock().unwrap();
                    plans.push(plan);
                    plans.len() - 1
                };
                let text = format!(
                    r#"{{"model":"m","stream":{},"messages":[{{"role":"user","content":"Say {number}"}}]}}"#,
                    plan.stream
                );
                let job = Job {
                    caller: support::caller(&format!("c{client}")),
                    request: ApiRequest {
                        op: Operation::Chat,
                        alias: "m".into(),
                        stream: plan.stream,
                        text: JsonText::client(text.into()).unwrap(),
                        upload: None,
                        headers: Vec::new(),
                    },
                    route: Route::Direct(target.clone()),
                    dialect: Dialect::OpenAi,
                    hints: ClientHints::default(),
                    shape: Arc::new(Plain),
                    idempotency: None,
                    cache: None,
                    full_input: None,
                    headers: Vec::new(),
                };
                let mut writer = Writer::new(Hooks::default());
                if plan.kind == Kind::Leaves {
                    writer.patience = 1;
                }
                let got = writer.got.clone();
                let before = epoch.load(SeqCst);
                attempts.serve(job, &mut writer).await;
                let calm = before == epoch.load(SeqCst) && before.is_multiple_of(2);
                let status = got.lock().unwrap().status;
                let now = mine(&ledger);
                assert!(now.len() <= rows + 1, "two holds for one call");
                if now.len() > rows {
                    // Calls of one client follow each other, so the new row belongs to this one.
                    let (id, actual) = now.last().unwrap().clone();
                    truths.lock().unwrap().insert(id, plan.truth());
                    if calm {
                        assert_eq!(actual, plan.truth(), "{plan:?}");
                    } else {
                        assert!(actual.is_none() || actual == plan.truth(), "{plan:?} {actual:?}");
                    }
                } else {
                    assert!(matches!(status, Some(429 | 503)), "{plan:?} was served for nothing");
                    assert!(!calm || status == Some(429), "{plan:?} {status:?}");
                }
                rows = now.len();
            }
        }));
    }
    for client in clients {
        client.await.unwrap();
    }
    trouble.await.unwrap();
    // A lost reservation that finds no room any more, or whose month is over, is given up in the end.
    tokio::time::sleep(Duration::from_secs(660)).await;
    support::settled(&attempts, &provider, None).await;

    // However long the store was away, every known spend has reached the ledger, and a lost
    // reservation holds nothing.
    let truths = truths.lock().unwrap();
    for (id, entry) in &ledger.tables.lock().unwrap().attempts {
        let lost = ledger.lost.lock().unwrap().contains(id);
        assert_eq!(entry.actual, if lost { Some(0) } else { truths[id] }, "{id}");
    }

    // Nothing was sent without a hold that the store had confirmed.
    assert_eq!(provider.seen().len() as u64, ledger.confirmed.load(SeqCst));
    let counts = attempts.counts();
    assert_eq!(counts.held, ledger.confirmed.load(SeqCst));
    let tables = ledger.tables.lock().unwrap();
    let (mut sums, mut over) = (BTreeMap::<String, Sum>::new(), BTreeMap::<String, u128>::new());
    for entry in tables.attempts.values() {
        for (scope, cap) in &entry.scopes {
            let sum = sums.entry(scope.clone()).or_insert(Sum { cap: *cap, ..Sum::default() });
            match entry.actual {
                None => sum.held += entry.estimate,
                Some(actual) => {
                    sum.used += actual;
                    *over.entry(scope.clone()).or_default() +=
                        actual.saturating_sub(entry.estimate);
                }
            }
        }
    }
    let touched: BTreeMap<_, _> = tables.scopes.clone().into_iter().collect();
    assert_eq!(sums, touched);
    for (scope, sum) in &sums {
        let slack = over.get(scope).copied().unwrap_or(0);
        assert!(sum.used + sum.held <= sum.cap + slack, "{scope} passed its cap: {sum:?}");
    }
    let days: std::collections::BTreeSet<_> = tables.attempts.keys().map(|id| &id[..10]).collect();
    assert_eq!(days.len(), 2, "the run didn't cross midnight: {days:?} {}", date(start));
    tables.trace.clone()
}

#[test]
#[ignore = "needs the Python gateway"]
fn random_schedules_match_the_model() {
    let mut traces = Vec::new();
    let seeds: u64 = std::env::var("SEEDS").map_or(6, |n| n.parse().unwrap());
    let mut calls = 0;
    for seed in 1..=seeds {
        for start in [MIDNIGHT, NEW_YEAR] {
            for reply_lost in [false, true] {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(true)
                    .build()
                    .unwrap();
                traces.push(runtime.block_on(run(seed, start, reply_lost)));
                calls += CLIENTS * CALLS;
            }
        }
    }
    let commands: usize = traces.iter().map(Vec::len).sum();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/model.py");
    let mut child = Command::new("python3").arg(script).stdin(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(&serde_json::to_vec(&traces).unwrap()).unwrap();
    assert!(child.wait().unwrap().success(), "Python's model disagrees");
    println!("{} schedules, {calls} calls, {commands} ledger commands", traces.len());
}
