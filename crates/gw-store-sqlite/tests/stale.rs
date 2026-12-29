//! Lookups race with every way to change a key. An answer that began after a change had returned,
//! and ended before the next one began, must show exactly that change.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

use gw_store_sqlite::{ClientAccess, KeyRegistry, SqliteKeys, digest};
use gw_types::KeyStore;
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn access(models: &[&str]) -> ClientAccess {
    ClientAccess {
        client_id: "a".into(),
        models: models.iter().map(|m| (*m).to_owned()).collect(),
        operations: None,
        expires_at: None,
    }
}

/// The key to ask for, and how many models it has now. `None` if it must be refused.
type Expected = (String, Option<usize>);

struct World {
    /// Odd while a change runs.
    step: AtomicU64,
    now: Mutex<Expected>,
    end: AtomicBool,
}

impl World {
    fn change(&self, next: Expected, run: impl FnOnce()) {
        self.step.fetch_add(1, SeqCst);
        run();
        *self.now.lock().unwrap() = next;
        self.step.fetch_add(1, SeqCst);
        std::thread::sleep(Duration::from_micros(400));
    }
}

/// Put a changed copy in place of the file, as a restored backup would be.
fn replace(path: &Path, sql: &str) {
    let copy = path.with_extension("new");
    std::fs::copy(path, &copy).unwrap();
    std::fs::set_permissions(&copy, std::fs::Permissions::from_mode(0o600)).unwrap();
    Connection::open(&copy).unwrap().execute_batch(sql).unwrap();
    std::fs::rename(&copy, path).unwrap();
}

fn rounds(wal: bool, seconds: u64) -> (u64, u64) {
    let name = format!("gw-stale-{}-{wal}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = dir.join("keys.db");
    let registry = KeyRegistry::open(&path, true).unwrap();
    let id = registry.register("key-0", &access(&["m", "n"])).unwrap();
    let keys = Arc::new(SqliteKeys::open(&path, false).unwrap());
    let world = Arc::new(World {
        step: AtomicU64::new(0),
        now: Mutex::new(("key-0".into(), Some(2))),
        end: AtomicBool::new(false),
    });
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let (keys, world) = (keys.clone(), world.clone());
            std::thread::spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
                let mut judged = 0u64;
                while !world.end.load(SeqCst) {
                    let before = world.step.load(SeqCst);
                    let (key, wanted) = world.now.lock().unwrap().clone();
                    let answer = runtime.block_on(keys.lookup(&digest(&key)));
                    if before % 2 == 1 || world.step.load(SeqCst) != before {
                        continue;
                    }
                    // A lookup may fail while a writer holds the lock, but none does now.
                    let models = answer.unwrap().map(|caller| caller.models.len());
                    assert_eq!(models, wanted, "step {before}, {key}");
                    judged += 1;
                }
                judged
            })
        })
        .collect();
    let (until, mut n) = (Instant::now() + Duration::from_secs(seconds), 0u64);
    if wal {
        world.change(("key-0".into(), Some(2)), || {
            let db = Connection::open(&path).unwrap();
            db.busy_timeout(Duration::from_secs(5)).unwrap();
            db.execute_batch("PRAGMA journal_mode = WAL").unwrap();
        });
    }
    while Instant::now() < until && !readers.iter().any(std::thread::JoinHandle::is_finished) {
        let key = format!("key-{n}");
        let is = |models| (key.clone(), models);
        world.change(is(None), || assert!(registry.set_blocked(&id, true).unwrap()));
        world.change(is(Some(2)), || assert!(registry.set_blocked(&id, false).unwrap()));
        world.change(is(Some(1)), || assert!(registry.update(&id, &access(&["m"])).unwrap()));
        world.change(is(Some(2)), || assert!(registry.update(&id, &access(&["m", "n"])).unwrap()));
        if !wal {
            world.change(is(None), || replace(&path, "UPDATE client_keys SET blocked = 1"));
            world.change(is(Some(2)), || replace(&path, "UPDATE client_keys SET blocked = 0"));
        }
        n += 1;
        let next = format!("key-{n}");
        world.change(is(None), || assert!(registry.rotate(&key, &next).unwrap()));
        world.change((next, Some(2)), || {});
    }
    world.end.store(true, SeqCst);
    let judged = readers.into_iter().map(|reader| reader.join().unwrap()).sum();
    assert!(registry.revoke(&format!("key-{n}")).unwrap());
    let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
    assert!(runtime.block_on(keys.lookup(&digest(&format!("key-{n}")))).unwrap().is_none());
    std::fs::remove_dir_all(&dir).unwrap();
    (n, judged)
}

#[test]
fn no_answer_is_older_than_the_last_change() {
    let seconds = std::env::var("STALE_SECONDS").map_or(3, |n| n.parse().unwrap());
    for wal in [false, true] {
        let (rounds, judged) = rounds(wal, seconds);
        println!("wal {wal}: {rounds} rounds of changes, {judged} lookups judged");
        assert!(rounds > 0 && judged > 100);
    }
}
