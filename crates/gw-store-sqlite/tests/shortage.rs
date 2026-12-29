//! Why a reservation was refused: running requests, spent money, or a request larger than all.

use gw_store_sqlite::{OperationWrite, SqliteBudget, prepare_budget_db};
use gw_types::{AttemptId, BudgetStore, Cap, Hold, Shortage, StoreError, Units};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const BUSY: Shortage = Shortage::Busy { own: true };
const OTHERS: Shortage = Shortage::Busy { own: false };

struct Ledger(PathBuf, String);
impl Ledger {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("gw-shortage-{}-{n}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).unwrap();
        let id = prepare_budget_db(&path.join("state.db"), None).unwrap();
        Self(path, id)
    }
    /// What one gateway process has.
    fn open(&self) -> SqliteBudget {
        SqliteBudget::new(&self.0.join("state.db"), &self.1).unwrap()
    }
}
impl Drop for Ledger {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn cap(scope: &str, daily: Option<u128>, monthly: Option<u128>) -> Cap {
    Cap { scope: scope.into(), daily: daily.map(Units), monthly: monthly.map(Units) }
}
fn hold(store: &SqliteBudget, estimate: u128, caps: &[Cap]) -> Hold {
    Hold { attempt: store.new_attempt(), estimate: Units(estimate), caps: caps.into() }
}
async fn why(store: &SqliteBudget, estimate: u128, caps: &[Cap]) -> Shortage {
    match store.reserve(&hold(store, estimate, caps)).await {
        Err(StoreError::Exceeded(why)) => why,
        other => panic!("{other:?}"),
    }
}
async fn held(store: &SqliteBudget, estimate: u128, caps: &[Cap]) -> Hold {
    let hold = hold(store, estimate, caps);
    assert_eq!(store.reserve(&hold).await, Ok(true));
    hold
}
/// Longer than one look at the ledger counts.
async fn look_again() {
    tokio::time::sleep(Duration::from_millis(1_100)).await;
}

#[tokio::test]
async fn every_reason() {
    let ledger = Ledger::new();
    let (store, caps) = (ledger.open(), [cap("client:a", Some(100), Some(150))]);
    let first = held(&store, 60, &caps).await;
    assert_eq!(why(&store, 60, &caps).await, BUSY);
    assert_eq!(why(&store, 101, &caps).await, Shortage::TooLarge { budget: Units(100) });
    assert_eq!(why(&store, 151, &caps).await, Shortage::TooLarge { budget: Units(100) });
    store.settle(&first, Units(50)).await.unwrap();
    assert_eq!(why(&store, 51, &caps).await, Shortage::Spent);
    let second = held(&store, 50, &caps).await;
    assert_eq!(why(&store, 50, &caps).await, BUSY);
    assert_eq!(why(&store, 51, &caps).await, Shortage::Spent);
    // The answer of the last look stands for a second, but money that is back counts at once.
    store.settle(&second, Units(0)).await.unwrap();
    held(&store, 50, &caps).await;
}

#[tokio::test]
async fn an_unknown_cost_counts_as_spent() {
    let ledger = Ledger::new();
    let (store, caps) = (ledger.open(), [cap("client:a", Some(100), None)]);
    let lost = held(&store, 60, &caps).await;
    assert_eq!(why(&store, 60, &caps).await, BUSY);
    let id = format!("req_{}", "a".repeat(32));
    store.note_request(&lost, "openai", &id).await; // A running stream may have one too.
    assert_eq!(why(&store, 60, &caps).await, BUSY);
    store.leave_pending(&lost).await.unwrap();
    assert_eq!(why(&store, 60, &caps).await, Shortage::Spent);
    let running = held(&store, 40, &caps).await;
    assert_eq!(why(&store, 40, &caps).await, BUSY);
    store.settle(&running, Units(0)).await.unwrap();
    // An operator settles it.
    store.settle(&lost, Units(0)).await.unwrap();
    held(&store, 100, &caps).await;
}

#[tokio::test]
async fn the_most_final_budget_decides() {
    let ledger = Ledger::new();
    let store = ledger.open();
    let caps = |client: &str, daily| {
        [cap(client, Some(daily), None), cap("team:t", Some(100), Some(1_000))]
    };
    let other = held(&store, 80, &caps("client:b", 100)).await;
    // The team's money is in use by someone else, and that is all that a client learns.
    assert_eq!(why(&store, 30, &caps("client:a", 100)).await, OTHERS);
    assert_eq!(
        why(&store, 30, &caps("client:a", 20)).await,
        Shortage::TooLarge { budget: Units(20) }
    );
    assert_eq!(why(&store, 30, &caps("client:b", 100)).await, BUSY);
    let own = held(&store, 20, &caps("client:a", 40)).await;
    assert_eq!(why(&store, 40, &caps("client:a", 40)).await, OTHERS);
    assert_eq!(why(&store, 20, &caps("client:a", 40)).await, BUSY);
    store.settle(&own, Units(20)).await.unwrap();
    // The team is busy, but this client has nothing left.
    assert_eq!(why(&store, 30, &caps("client:a", 40)).await, Shortage::Spent);
    store.settle(&other, Units(80)).await.unwrap();
    assert_eq!(why(&store, 10, &caps("client:a", 40)).await, Shortage::Spent);
}

/// Another process on the same file, before and after it was killed.
#[tokio::test]
async fn holds_of_others_are_judged_by_age() {
    let ledger = Ledger::new();
    let (store, caps) = (ledger.open(), [cap("client:a", Some(100), None)]);
    let other = ledger.open();
    held(&other, 60, &caps).await;
    assert_eq!(why(&store, 60, &caps).await, BUSY);
    drop(other);
    let store = ledger.open();
    assert_eq!(why(&store, 60, &caps).await, BUSY);

    let ledger = Ledger::new();
    let store = ledger.open();
    let mut old = hold(&store, 60, &caps);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis();
    for (age, expected) in [(590_000, BUSY), (610_000, Shortage::Spent)] {
        old.attempt = AttemptId(format!("{:012x}{}", now - age, &old.attempt.0[12..]));
        // From another process, since this one would know its own.
        let other = ledger.open();
        assert_eq!(other.reserve(&old).await, Ok(true));
        let next = ledger.open();
        assert_eq!(why(&next, 60, &caps).await, expected);
        next.settle(&old, Units(0)).await.unwrap();
    }
    // As Python names them.
    old.attempt = AttemptId("0123456789ab4def8123456789abcdef".into());
    assert_eq!(ledger.open().reserve(&old).await, Ok(true));
    assert_eq!(why(&store, 60, &caps).await, BUSY);
}

/// A stored response or batch belongs to no running request of this store.
#[tokio::test]
async fn operations_are_judged_by_age() {
    let ledger = Ledger::new();
    let (store, caps) = (ledger.open(), [cap("client:a", Some(100), None)]);
    let nothing = || -> OperationWrite { Box::new(|_| Ok(true)) };
    let mut batch = hold(&store, 60, &caps);
    assert_eq!(store.reserve_operation(&batch, nothing(), nothing()).await, Ok(true));
    assert_eq!(why(&store, 60, &caps).await, BUSY);
    store.settle_operation(&batch, Units(0), nothing()).await.unwrap();
    batch.attempt = AttemptId(format!("{:012x}{}", 1_700_000_000_000u64, &batch.attempt.0[12..]));
    assert_eq!(store.reserve_operation(&batch, nothing(), nothing()).await, Ok(true));
    look_again().await;
    assert_eq!(why(&store, 60, &caps).await, Shortage::Spent);
}

/// Nobody may hear "spent" while the money is only in use, whoever holds it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_race_never_ends_in_spent() {
    let ledger = Ledger::new();
    let stores = [Arc::new(ledger.open()), Arc::new(ledger.open())];
    let caps = [cap("client:a", Some(1_000), None), cap("team:t", Some(1_200), Some(5_000))];
    let tasks: Vec<_> = (0..40usize)
        .map(|n| {
            let (store, caps) = (stores[n % 2].clone(), caps.clone());
            tokio::spawn(async move {
                let mut refused = 0;
                loop {
                    let hold = hold(&store, 400, &caps);
                    match store.reserve(&hold).await {
                        Ok(true) => {
                            tokio::time::sleep(Duration::from_millis(3)).await;
                            store.settle(&hold, Units(5)).await.unwrap();
                            return refused;
                        }
                        Err(StoreError::Exceeded(Shortage::Busy { .. })) => refused += 1,
                        other => panic!("{other:?}"),
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            })
        })
        .collect();
    let mut refused = 0;
    for task in tasks {
        refused += task.await.unwrap();
    }
    assert!(refused > 0);
    let balances = stores[0].balances(&caps).await.unwrap();
    assert_eq!((balances[0].1.committed, balances[0].1.pending), (Units(200), Units(0)));
}
