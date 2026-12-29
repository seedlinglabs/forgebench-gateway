//! What only native callers can see: cancellation, a free runtime, shutdown and leases.

use gw_store_sqlite::{
    ClientAccess, KeyRegistry, LeasedKeys, MemoryKeys, SettleError, SqliteBudget, SqliteKeys,
    digest, prepare_budget_db, reconcile,
};
use gw_types::{BudgetStore, Cap, Hold, KeyStore, Shortage, StoreError, Units};
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("gw-sqlite-{}-{n}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        std::fs::set_permissions(&path, PermissionsExt::from_mode(0o700)).unwrap();
        Self(path)
    }
    fn file(&self) -> PathBuf {
        self.0.join("state.db")
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hold(store: &SqliteBudget, estimate: u128) -> Hold {
    let cap = |scope: &str| Cap {
        scope: scope.into(),
        daily: Some(Units(1_000)),
        monthly: Some(Units(5_000)),
    };
    let caps = [cap("client:a"), cap("team:t")].into();
    Hold { attempt: store.new_attempt(), estimate: Units(estimate), caps }
}
fn access(model: &str) -> ClientAccess {
    ClientAccess {
        client_id: "a".into(),
        models: BTreeSet::from([model.to_owned()]),
        operations: Some(BTreeSet::from(["/v1/models".to_owned()])),
        expires_at: None,
    }
}

/// Drop reservations at random moments. A fresh hold must never outlive its caller.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancelled_reservations_leave_no_hold() {
    let dir = Dir::new();
    let id = prepare_budget_db(&dir.file(), None).unwrap();
    let store = Arc::new(SqliteBudget::new(&dir.file(), &id).unwrap());
    let (mut kept, mut cancelled) = (0, 0);
    // Aim at the time a call takes here and now, so that both outcomes are common.
    let start = Instant::now();
    for _ in 0..5 {
        assert_eq!(store.reserve(&hold(&store, 1)).await, Ok(true));
        kept += 1;
    }
    let span = u64::try_from(start.elapsed().as_micros() / 5 * 4).unwrap();
    for round in 0..40u64 {
        let calls: Vec<_> = (0..10u64)
            .map(|n| {
                let store = store.clone();
                tokio::spawn(async move {
                    let hold = hold(&store, 1);
                    let wait = Duration::from_micros((round * 1_877 + n * 7_919) * 37 % span);
                    tokio::time::timeout(wait, store.reserve(&hold)).await.is_ok_and(|r| {
                        assert_eq!(r, Ok(true));
                        true
                    })
                })
            })
            .collect();
        for call in calls {
            if call.await.unwrap() { kept += 1 } else { cancelled += 1 }
        }
    }
    // The refund of a hold that was refunded by its ticket is queued behind this flush at most.
    for _ in 0..3 {
        store.close(Duration::from_secs(5)).await;
    }
    let caps = hold(&store, 1).caps;
    for (_, balance) in store.balances(&caps).await.unwrap() {
        assert_eq!((balance.pending, balance.committed), (Units(kept), Units(0)));
    }
    assert!(kept > 20 && cancelled > 20, "{kept} kept, {cancelled} cancelled");
}

/// The abort of an operation runs in the refund's transaction.
#[tokio::test]
async fn a_cancelled_operation_is_aborted() {
    let dir = Dir::new();
    let id = prepare_budget_db(&dir.file(), None).unwrap();
    let store = SqliteBudget::new(&dir.file(), &id).unwrap();
    let steps = Arc::new(AtomicUsize::new(0));
    let hold = hold(&store, 5);
    let step = |add: usize| {
        let steps = steps.clone();
        Box::new(move |_: &rusqlite::Connection| {
            steps.fetch_add(add, Ordering::SeqCst);
            Ok(true)
        })
    };
    // The store's thread waits until the caller has begun to wait.
    let (go, asked) = std::sync::mpsc::channel();
    let create = step(1);
    let create = Box::new(move |db: &rusqlite::Connection| {
        asked.recv().unwrap();
        create(db)
    });
    let mut call = Box::pin(store.reserve_operation(&hold, create, step(100)));
    assert!(tokio::time::timeout(Duration::ZERO, &mut call).await.is_err());
    go.send(()).unwrap();
    while steps.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }
    std::thread::sleep(Duration::from_millis(100)); // The answer now waits in the channel.
    drop(call);
    store.close(Duration::from_secs(5)).await;
    assert_eq!(steps.load(Ordering::SeqCst), 101);
    let report = reconcile::inspect(&dir.file(), &hold.attempt.0, Units(5)).unwrap();
    assert_eq!((report.pending, report.operation_owned), (0, true));

    // A callback that panics or ends the transaction changes nothing.
    let bad: [gw_store_sqlite::OperationWrite; 2] = [
        Box::new(|_: &rusqlite::Connection| panic!("test")),
        Box::new(|db: &rusqlite::Connection| db.execute_batch("ROLLBACK").map(|()| true)),
    ];
    for create in bad {
        let hold = self::hold(&store, 5);
        let answer = store.reserve_operation(&hold, create, step(0)).await;
        assert_eq!(answer, Err(StoreError::Unavailable));
        assert!(reconcile::inspect(&dir.file(), &hold.attempt.0, Units(5)).is_err());
    }
}

/// Another process holds the write lock. Timers on the same thread must keep running.
#[tokio::test(flavor = "current_thread")]
async fn a_locked_file_never_blocks_the_runtime() {
    let dir = Dir::new();
    let keys_path = dir.0.join("keys.db");
    let registry = KeyRegistry::open(&keys_path, true).unwrap();
    registry.register("key", &access("m")).unwrap();
    let keys = SqliteKeys::open(&keys_path, false).unwrap();
    let id = prepare_budget_db(&dir.file(), None).unwrap();
    let store = SqliteBudget::new(&dir.file(), &id).unwrap();
    assert!(keys.lookup(&digest("key")).await.unwrap().is_some());

    let lock = |path: &PathBuf| {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        db
    };
    let locks = (lock(&keys_path), lock(&dir.file()));
    let ticks = async {
        let mut worst = Duration::ZERO;
        for _ in 0..300 {
            let before = Instant::now();
            tokio::time::sleep(Duration::from_millis(1)).await;
            worst = worst.max(before.elapsed());
        }
        drop(locks);
        worst
    };
    let digest = digest("key");
    let hold = hold(&store, 1);
    let (found, held, worst) = tokio::join!(keys.lookup(&digest), store.reserve(&hold), ticks);
    assert!(found.unwrap().is_some());
    assert_eq!(held, Ok(true));
    assert!(worst < Duration::from_millis(150), "{worst:?}");

    // A lock that stays is an error after two and five seconds, for everyone who waited.
    let locks = (lock(&keys_path), lock(&dir.file()));
    let start = Instant::now();
    let keys = Arc::new(keys);
    let waits: Vec<_> = (0..200)
        .map(|_| {
            let keys = keys.clone();
            tokio::spawn(async move { keys.lookup(&digest).await })
        })
        .collect();
    for wait in waits {
        assert_eq!(wait.await.unwrap(), Err(StoreError::Unavailable));
    }
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    // The caller learns that the hold is intact and may try again.
    let start = Instant::now();
    assert_eq!(store.try_settle(&hold, Units(1)).await, Err(SettleError::Busy));
    assert!(start.elapsed() < Duration::from_secs(12), "{:?}", start.elapsed());
    drop(locks);
    assert_eq!(store.try_settle(&hold, Units(1)).await, Ok(()));
    assert_eq!(store.try_settle(&hold, Units(1)).await, Ok(()));
    let conflict = Err(SettleError::Refused(StoreError::Conflict));
    assert_eq!(store.try_settle(&hold, Units(2)).await, conflict);
    std::fs::remove_file(dir.file()).unwrap();
    assert_eq!(store.try_settle(&hold, Units(1)).await, Err(SettleError::Unknown));
}

#[tokio::test]
async fn amounts_are_checked() {
    let dir = Dir::new();
    let id = prepare_budget_db(&dir.file(), None).unwrap();
    let store = SqliteBudget::new(&dir.file(), &id).unwrap();
    let mut huge = hold(&store, u128::MAX);
    assert_eq!(store.reserve(&huge).await, Err(StoreError::Overflow));
    huge.estimate = Units(1);
    assert_eq!(store.reserve(&huge).await, Ok(true));
    let most = Units(i128::MAX.unsigned_abs());
    assert_eq!(store.settle(&huge, Units(u128::MAX)).await, Err(StoreError::Overflow));
    assert_eq!(store.settle(&huge, most).await, Ok(()));
    // The balance is far below zero now. A second one can't fit, and nothing changes.
    let caps = huge.caps.clone();
    let before = store.balances(&caps).await.unwrap();
    assert_eq!(before[0].1.remaining, 1_000 - i128::MAX);
    assert_eq!(store.reserve(&hold(&store, 1)).await, Err(StoreError::Exceeded(Shortage::Spent)));
    assert_eq!(store.balances(&caps).await.unwrap(), before);

    let mut other = hold(&store, 1);
    for scope in ["a", "other:a", "client: "] {
        let cap = Cap { scope: scope.into(), daily: Some(Units(1)), monthly: None };
        other.caps = [cap].into();
        assert_eq!(store.reserve(&other).await, Err(StoreError::Unavailable), "{scope}");
    }
    other.caps = [].into();
    assert_eq!(store.reserve(&other).await, Err(StoreError::Unavailable));
}

#[tokio::test]
async fn keys_in_memory() {
    let keys = MemoryKeys::default();
    let find = async |key: &str| keys.lookup(&digest(key)).await.unwrap();
    keys.register("one", access("m")).unwrap();
    assert!(keys.register("one", access("m")).is_err());
    assert_eq!(find("one").await.unwrap().digest, digest("one"));
    assert!(keys.set_blocked("one", true));
    assert!(find("one").await.is_none());
    assert_eq!(keys.rotate("one", "two"), Ok(true));
    assert!(find("two").await.is_none());
    assert!(keys.set_blocked("two", false));
    assert_eq!(find("two").await.unwrap().digest, digest("two"));
    assert!(keys.rotate("two", "one").is_err());
    assert_eq!(keys.rotate("one", "three"), Ok(false));
    keys.revoke("two");
    assert!(find("two").await.is_none());
    assert!(keys.register("two", access("m")).is_err());
    assert!(!keys.set_blocked("two", false));
}

#[tokio::test]
async fn leased_grants() {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    let keys = LeasedKeys::new(2).unwrap();
    assert!(LeasedKeys::new(0).is_err());
    assert!(keys.recheck_after_upload());
    let key = digest("key");
    let grant = |model: &str| vec![(key, access(model))];
    assert_eq!(keys.lookup(&key).await, Err(StoreError::Unavailable));
    assert!(keys.publish(grant("m"), 5, now + 60).is_err());
    assert!(
        keys.publish(vec![(key, ClientAccess { operations: None, ..access("m") })], 5, now)
            .is_err()
    );
    assert_eq!(keys.publish(grant("m"), 5, now), Ok(true));
    assert!(keys.lookup(&key).await.unwrap().is_some());
    assert_eq!(keys.publish(grant("n"), 5, now), Ok(false));
    assert_eq!(keys.publish(vec![], 6, now), Ok(true));
    assert_eq!(keys.lookup(&key).await, Ok(None));
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    assert_eq!(keys.lookup(&key).await, Err(StoreError::Unavailable));
    // Too old on arrival.
    assert_eq!(keys.publish(grant("m"), 7, now - 100), Ok(true));
    assert_eq!(keys.lookup(&key).await, Err(StoreError::Unavailable));
}
