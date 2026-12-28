//! A reservation whose reply was lost, for a request that was never sent, gives its money back,
//! whenever and however often its commands arrive.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_store_local::RateHeaders;
use gw_types::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, caps};
use support::{Hooks, Provider};
use tokio::time::sleep;

/// SplitMix64, so that a seed always means the same run.
struct Random(u64);
impl Random {
    fn next(&mut self, below: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (z ^ (z >> 31)) % below
    }
}

const NOW: i64 = 1_797_336_000;

/// What becomes of one command.
#[derive(Clone, Copy, Debug)]
enum Fate {
    Fine,
    /// It never arrives.
    Lost,
    /// It runs, and its reply is lost.
    Deaf,
    /// The caller gives up, and it runs after that many milliseconds.
    Late(u64),
}

/// The ledger behind a bad connection.
#[derive(Clone)]
struct Bad {
    ledger: Model,
    /// The fates of the next commands, and of all after them.
    fates: Arc<Mutex<VecDeque<Fate>>>,
    after: Fate,
    calls: Arc<AtomicUsize>,
}

impl Bad {
    async fn run(&self, settle: Option<Units>, hold: &Hold) -> Result<bool, StoreError> {
        self.calls.fetch_add(1, SeqCst);
        let fate = self.fates.lock().unwrap().pop_front().unwrap_or(self.after);
        let (ledger, own) = (self.ledger.clone(), hold.clone());
        let work = async move {
            match settle {
                Some(actual) => ledger.settle(&own, actual).await.map(|()| true),
                None => ledger.reserve(&own).await,
            }
        };
        match fate {
            Fate::Fine => return work.await,
            Fate::Lost => {}
            Fate::Deaf => drop(work.await),
            Fate::Late(after) => {
                tokio::spawn(async move {
                    sleep(Duration::from_millis(after)).await;
                    let _ = work.await;
                });
            }
        }
        Err(StoreError::Unavailable)
    }
}

impl BudgetStore for Bad {
    fn new_attempt(&self) -> AttemptId {
        self.ledger.new_attempt()
    }
    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(self.run(None, hold))
    }
    fn settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move { self.run(Some(actual), hold).await.map(drop) })
    }
    fn note_request<'a>(&'a self, _: &'a Hold, _: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn balances<'a>(
        &'a self,
        caps: &'a [Cap],
    ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>> {
        self.ledger.balances(caps)
    }
    fn close(&self, _: Duration) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

struct World {
    attempts: Attempts,
    store: Bad,
    lines: Arc<Mutex<Vec<String>>>,
}

fn world(cap: u64, fates: &[Fate], after: Fate) -> World {
    let store = Bad {
        ledger: Model::new(NOW, Hooks::default()),
        fates: Arc::new(Mutex::new(fates.iter().copied().collect())),
        after,
        calls: Arc::default(),
    };
    let mut parts = support::parts(&Provider::new(Vec::new(), Hooks::default()));
    parts.budget = Some(Budget {
        store: Arc::new(store.clone()),
        buffered: None,
        caps: [("a".to_owned(), caps("a", cap))].into(),
        price: support::prices(&[("openai", "gpt-4o-mini")]),
        unsettled: Unsettled::default(),
        early_notes: false,
    });
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = lines.clone();
    let log: Log = Arc::new(move |line| log.lock().unwrap().push(line.to_owned()));
    World { attempts: Attempts::new(Settings { log, ..support::settings() }, parts), store, lines }
}

impl World {
    async fn admit(&self) -> Result<Held, GatewayError> {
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
        self.attempts.admitter().admit(&caller, &call, &mut RateHeaders::default()).await
    }

    /// (attempts, holds that are still open, the money that they hold, money spent)
    fn ledger(&self) -> (usize, usize, u128, u128) {
        let tables = self.store.ledger.tables.lock().unwrap();
        let open = tables.attempts.values().filter(|entry| entry.actual.is_none()).count();
        let sums = || tables.scopes.values();
        assert!(sums().all(|sum| sum.held + sum.used <= sum.cap), "a cap was passed");
        let most = |of: fn(&support::ledger::Sum) -> u128| sums().map(of).max().unwrap_or(0);
        (tables.attempts.len(), open, most(|sum| sum.held), most(|sum| sum.used))
    }

    fn told(&self, what: &str) -> usize {
        self.lines.lock().unwrap().iter().filter(|line| line.contains(what)).count()
    }
}

fn paused(test: impl Future<Output = ()>) {
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    runtime.enable_time().start_paused(true).build().unwrap().block_on(test);
}

#[test]
fn every_way_to_lose_a_reservation_gives_it_back() {
    use Fate::{Deaf, Fine, Late, Lost};
    let cases: &[&[Fate]] = &[
        &[Deaf],
        &[Lost],
        // It arrives before, during and long after the release.
        &[Late(1)],
        &[Late(60)],
        &[Late(30_000)],
        // The release is lost too, or arrives late.
        &[Deaf, Lost],
        &[Deaf, Deaf],
        &[Deaf, Late(9_000)],
        // So is the second reservation, or the settlement after it.
        &[Lost, Fine, Lost],
        &[Lost, Fine, Deaf],
        &[Late(20_000), Fine, Late(40_000)],
        &[Late(20_000), Fine, Fine, Deaf],
        &[Lost, Fine, Fine, Lost],
    ];
    for fates in cases {
        paused(async {
            let world = world(1_000_000, fates, Fine);
            assert_eq!(world.admit().await.unwrap_err().http_status(), 503);
            sleep(Duration::from_secs(120)).await;
            assert_eq!(world.ledger(), (1, 0, 0, 0), "{fates:?}");
            assert_eq!((world.told("is uncertain"), world.told("was released")), (1, 1));
            assert_eq!(world.attempts.running(), 0);
        });
    }
}

/// Many requests on a connection that loses anything at any time. Only what was admitted holds money.
#[test]
fn no_order_of_commands_leaves_or_takes_too_much() {
    for seed in 0..300 {
        paused(async {
            let mut random = Random(seed);
            let fates: Vec<Fate> = (0..60)
                .map(|_| match random.next(6) {
                    0 => Fate::Lost,
                    1 => Fate::Deaf,
                    2 | 3 => Fate::Late(random.next(20_000)),
                    _ => Fate::Fine,
                })
                .collect();
            // Each holds 90, so there is room for four at once, so that some are refused.
            let world = world(400, &fates, Fate::Fine);
            let mut held = Vec::new();
            for _ in 0..25 {
                held.extend(world.admit().await.ok());
                world.ledger();
                sleep(Duration::from_millis(random.next(900))).await;
            }
            sleep(Duration::from_secs(700)).await;
            let (_, open, money, spent) = world.ledger();
            assert_eq!((open, spent), (held.len(), 0), "seed {seed}");
            assert_eq!(money > 0, open > 0);
            // One that never arrived and found no room holds nothing, but is never called released.
            assert!(world.told("is uncertain") >= world.told("was released"), "seed {seed}");
            // The admitted ones are still whole, and end as always.
            drop(held);
            sleep(Duration::from_secs(60)).await;
            assert_eq!((world.ledger().1, world.ledger().2), (0, 0), "seed {seed}");
        });
    }
}

/// The store stays away. The work ends, its number is bounded, and the log has every attempt.
#[test]
fn a_store_that_stays_away_costs_little() {
    paused(async {
        let world = world(1_000_000, &[], Fate::Lost);
        for _ in 0..10_050 {
            assert!(world.admit().await.is_err());
        }
        assert_eq!(world.attempts.running(), 10_000);
        assert_eq!(world.told("is uncertain"), 10_050);
        sleep(Duration::from_secs(700)).await;
        assert_eq!((world.attempts.running(), world.told("was released")), (0, 0));
        // In the end one try every thirty seconds for each.
        let calls = world.store.calls.load(SeqCst);
        assert!(calls < 10_000 * 32, "{calls}");
    });
}

#[test]
fn a_shutdown_ends_it() {
    paused(async {
        let world = world(1_000_000, &[], Fate::Lost);
        assert!(world.admit().await.is_err());
        let done = world.attempts.shutdown(Duration::from_secs(1), Attempts::DRAIN).await;
        assert!(!done && world.attempts.running() == 0);
        assert_eq!((world.told("is uncertain"), world.told("was released")), (1, 0));
    });
}
