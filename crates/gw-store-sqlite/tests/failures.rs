//! Failed reads, a locked or full disk, and callers that give up.

use gw_store_sqlite::{
    ClientAccess, KeyRegistry, SettleError, SqliteBudget, SqliteKeys, digest, prepare_budget_db,
};
use gw_types::{BudgetStore, Cap, Hold, KeyStore, StoreError, Units};
use rusqlite::Connection;
use std::collections::BTreeSet;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

struct Dir(PathBuf);
impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("gw-failures-{}-{n}", std::process::id()));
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

fn store(dir: &Dir) -> (Arc<SqliteBudget>, String) {
    let id = prepare_budget_db(&dir.file(), None).unwrap();
    (Arc::new(SqliteBudget::new(&dir.file(), &id).unwrap()), id)
}
fn hold(store: &SqliteBudget) -> Hold {
    let cap = Cap {
        scope: "client:a".into(),
        daily: Some(Units(100_000)),
        monthly: Some(Units(200_000)),
    };
    Hold { attempt: store.new_attempt(), estimate: Units(1), caps: [cap].into() }
}
fn exclusive(path: &Path) -> Connection {
    let db = Connection::open(path).unwrap();
    db.execute_batch("BEGIN EXCLUSIVE").unwrap();
    db
}
async fn pending(store: &SqliteBudget, hold: &Hold) -> u128 {
    store.balances(&hold.caps).await.unwrap()[0].1.pending.0
}
/// Poll once, so that the write is queued, and then lose interest. False if the answer was
/// quicker than that.
async fn abandon(call: impl Future) -> bool {
    let mut call = Box::pin(call);
    std::future::poll_fn(|cx| std::task::Poll::Ready(call.as_mut().poll(cx).is_pending())).await
}

/// A read that failed after BEGIN left the transaction open. Every later read failed too,
/// and the next batch of reservations and settlements with it.
#[tokio::test]
async fn a_failed_read_harms_nobody_else() {
    let dir = Dir::new();
    let (store, id) = store(&dir);
    let hold = hold(&store);
    assert_eq!(store.reserve(&hold).await, Ok(true));
    store.balances(&hold.caps).await.unwrap();
    let lock = exclusive(&dir.file());
    assert_eq!(store.balances(&hold.caps).await, Err(StoreError::Unavailable));
    drop(lock);
    assert!(store.balances(&hold.caps).await.is_ok(), "reads stay broken");

    // A read that failed on its content kept its shared lock, so no other process could commit.
    let other = Connection::open(dir.file()).unwrap();
    other.busy_timeout(Duration::from_millis(300)).unwrap();
    other.execute("UPDATE budget_ledger SET id = ?", ["0".repeat(32)]).unwrap();
    assert_eq!(store.balances(&hold.caps).await, Err(StoreError::Unavailable));
    other.execute("UPDATE budget_ledger SET id = ?", [&id]).expect("other writers are locked out");
    assert_eq!(store.try_settle(&hold, Units(1)).await, Ok(()), "a settlement paid for the read");
}

/// Each batch of 128 waited its own five seconds, so the last of many calls waited minutes.
#[tokio::test]
async fn a_locked_ledger_costs_one_wait() {
    let dir = Dir::new();
    let (store, _) = store(&dir);
    assert_eq!(store.reserve(&hold(&store)).await, Ok(true));
    let lock = exclusive(&dir.file());
    let start = Instant::now();
    let calls: Vec<_> = (0..800)
        .map(|_| {
            let store = store.clone();
            tokio::spawn(async move { store.reserve(&hold(&store)).await })
        })
        .collect();
    for call in calls {
        assert_eq!(call.await.unwrap(), Err(StoreError::Unavailable));
    }
    assert!(start.elapsed() < Duration::from_secs(16), "{:?}", start.elapsed());
    drop(lock);
    assert_eq!(pending(&store, &hold(&store)).await, 1);
}

/// A settlement whose caller has left must outlast a short failure that is not a lock.
#[tokio::test]
async fn an_abandoned_settlement_survives_a_short_failure() {
    let dir = Dir::new();
    let (store, _) = store(&dir);
    let hold = hold(&store);
    assert_eq!(store.reserve(&hold).await, Ok(true));
    let away = dir.0.join("away.db");
    std::fs::rename(dir.file(), &away).unwrap();
    while !abandon(store.try_settle(&hold, Units(1))).await {}
    tokio::time::sleep(Duration::from_millis(500)).await;
    std::fs::rename(&away, dir.file()).unwrap();
    let end = Instant::now() + Duration::from_secs(10);
    while pending(&store, &hold).await != 0 {
        assert!(Instant::now() < end, "the settlement is lost");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A request ID is optional and blocks the queue, so it must give up after 100 ms even
/// when the connection has to be opened again first.
#[tokio::test]
async fn a_note_never_waits_long() {
    let dir = Dir::new();
    let (store, _) = store(&dir);
    let hold = hold(&store);
    assert_eq!(store.reserve(&hold).await, Ok(true));
    let other = Connection::open(dir.file()).unwrap();
    other.execute_batch("CREATE TABLE other(x); BEGIN EXCLUSIVE").unwrap();
    let start = Instant::now();
    store.note_request(&hold, "openai", &format!("req_{}", "a".repeat(32))).await;
    assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
}

fn access() -> ClientAccess {
    ClientAccess {
        client_id: "a".into(),
        models: BTreeSet::from(["m".to_owned()]),
        operations: None,
        expires_at: None,
    }
}

/// One damaged row must not deny the other requests in its batch.
#[tokio::test]
async fn one_bad_row_denies_only_itself() {
    let dir = Dir::new();
    let registry = KeyRegistry::open(&dir.file(), true).unwrap();
    registry.register("good", &access()).unwrap();
    registry.register("bad", &access()).unwrap();
    registry.register("deep", &access()).unwrap();
    let db = Connection::open(dir.file()).unwrap();
    db.execute("UPDATE client_keys SET key_id = x'ff' WHERE digest = ?", [digest("bad")]).unwrap();
    let deep = "[".repeat(300_000);
    db.execute("UPDATE client_keys SET models = ?1 WHERE digest = ?2", (deep, digest("deep")))
        .unwrap();
    let keys = SqliteKeys::open(&dir.file(), false).unwrap();
    let (good, bad, deep) = (digest("good"), digest("bad"), digest("deep"));
    assert!(keys.lookup(&deep).await.is_err());
    for _ in 0..200 {
        let (a, b, c) =
            tokio::join!(keys.lookup_active(&bad), keys.lookup(&good), keys.lookup_active(&good));
        assert!(a.is_err());
        assert!(b.is_ok_and(|k| k.is_some()) && c.is_ok_and(|k| k.is_some()));
    }
}

/// Never failed. Changes, restores and journal modes in random order, checked at the next lookup.
#[tokio::test]
async fn no_change_or_restore_is_missed() {
    let dir = Dir::new();
    let path = dir.file();
    let registry = KeyRegistry::open(&path, true).unwrap();
    let id = registry.register("key", &access()).unwrap();
    let keys = SqliteKeys::open(&path, false).unwrap();
    let backup = dir.0.join("backup.db");
    let (mut blocked, mut saved, mut wal) = (false, None, false);
    let mut seed = 7u64;
    for step in 0..1_500 {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        let action = (seed >> 33) % 8;
        let run = |sql: &str| {
            Connection::open(&path).unwrap().query_row(sql, [], |_| Ok(())).unwrap();
        };
        match action {
            0..=2 => {
                blocked = !blocked;
                assert_eq!(registry.set_blocked(&id, blocked), Ok(true));
            }
            3 if !wal => {
                std::fs::copy(&path, &backup).unwrap();
                saved = Some(blocked);
            }
            // In place, as `cp` does, and by rename.
            4 | 5 if !wal && saved.is_some() => {
                if action == 4 {
                    let bytes = std::fs::read(&backup).unwrap();
                    std::fs::write(&path, bytes).unwrap();
                } else {
                    let next = dir.0.join("next.db");
                    std::fs::copy(&backup, &next).unwrap();
                    std::fs::set_permissions(&next, PermissionsExt::from_mode(0o600)).unwrap();
                    std::fs::rename(&next, &path).unwrap();
                }
                blocked = saved.unwrap();
            }
            6 => {
                wal = !wal;
                // The reader keeps the file open, which can refuse the way back to DELETE.
                let mode: String = Connection::open(&path)
                    .unwrap()
                    .query_row(
                        &format!("PRAGMA journal_mode={}", if wal { "WAL" } else { "DELETE" }),
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or_else(|_| "wal".into());
                wal = mode == "wal";
            }
            7 if wal => run("PRAGMA wal_checkpoint(TRUNCATE)"),
            _ => {}
        }
        let found = keys.lookup(&digest("key")).await.unwrap();
        assert_eq!(found.is_none(), blocked, "step {step}, action {action}, wal {wal}");
    }
}

/// Never failed. Needs a small file system: REVIEW_SMALL=/small with `--tmpfs /small:size=2m`.
#[tokio::test]
async fn a_full_disk_loses_nothing() {
    let Ok(small) = std::env::var("REVIEW_SMALL") else { return };
    let dir = Dir(PathBuf::from(small).join("full"));
    std::fs::create_dir(&dir.0).unwrap();
    std::fs::set_permissions(&dir.0, PermissionsExt::from_mode(0o700)).unwrap();
    let (store, _) = store(&dir);
    let first = hold(&store);
    assert_eq!(store.reserve(&first).await, Ok(true));
    let filler = dir.0.join("filler");
    let mut size = 4 << 20;
    while size > 0 {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().create(true).append(true).open(&filler).unwrap();
        if file.write_all(&vec![0; size]).is_err() {
            size /= 2;
        }
    }
    let mut kept = 1;
    let (mut refused, mut holds) = (0, Vec::new());
    for _ in 0..50 {
        let hold = hold(&store);
        match store.reserve(&hold).await {
            Ok(true) => holds.push(hold),
            Err(StoreError::Unavailable) => refused += 1,
            other => panic!("{other:?}"),
        }
    }
    kept += holds.len() as u128;
    assert!(refused > 0);
    assert_eq!(store.try_settle(&first, Units(1)).await, Err(SettleError::Unknown));
    std::fs::remove_file(&filler).unwrap();
    assert_eq!(pending(&store, &first).await, kept);
    assert_eq!(store.try_settle(&first, Units(1)).await, Ok(()));
    assert_eq!(pending(&store, &first).await, kept - 1);
}

/// Callers of the shared trait repeat a settlement for as long as it says `Retry`. A cap that
/// changed under a hold never settles, so it has to say something else.
#[tokio::test]
async fn a_changed_cap_is_not_retried_through_the_trait() {
    let dir = Dir::new();
    let (store, _) = store(&dir);
    let mut hold = hold(&store);
    assert_eq!(store.reserve(&hold).await, Ok(true));
    let mut caps = hold.caps.to_vec();
    let cap = caps[0].daily.or(caps[0].monthly).unwrap();
    if caps[0].daily.is_some() {
        caps[0].daily = Some(Units(cap.0 + 1));
    } else {
        caps[0].monthly = Some(Units(cap.0 + 1));
    }
    hold.caps = caps.into();
    let shared: &dyn BudgetStore = &*store;
    let answer = shared.try_settle(&hold, Units(1)).await;
    assert!(matches!(answer, Err(gw_types::SettleFailure::Refused(_))), "{answer:?}");
}
