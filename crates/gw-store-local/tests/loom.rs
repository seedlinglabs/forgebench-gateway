//! Interleavings of two or three calls that share windows. Run with
//! `RUSTFLAGS="--cfg gw_loom" cargo test --test loom --release`.
#![cfg(gw_loom)]

use gw_store_local::{MemoryMinutes, MinuteLimits, Verdict};
use gw_types::{Bounds, Clock};
use loom::sync::Arc;
use loom::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

struct Still;
impl Clock for Still {
    fn mono(&self) -> Duration {
        Duration::from_secs(1)
    }
    fn wall(&self) -> f64 {
        1.0
    }
}

/// `a` and `b` share a team window with room for `rpm` calls. Each also has two own ones.
fn store(rpm: u64) -> MemoryMinutes {
    let wide = Bounds { rpm: Some(9), tpm: Some(900) };
    let mut limits = MinuteLimits::default();
    for id in ["a", "b"] {
        limits.clients.get_or_insert_default().insert(id.into(), wide);
        limits.client_models.insert((id.into(), "m".into()), wide);
        limits.membership.insert(id.into(), "t".into());
    }
    limits.teams = Some([("t".to_owned(), Bounds { rpm: Some(rpm), tpm: Some(100) })].into());
    limits.team_models.insert(("t".into(), "m".into()), wide);
    MemoryMinutes::clients(&limits, std::sync::Arc::new(Still)).unwrap()
}

fn explore(calls: &'static [(&'static str, bool)], rpm: u64) {
    let mut model = loom::model::Builder::new();
    // With three threads, all schedules of up to three forced switches. That finds nearly
    // every real bug, and exploring all of them takes far longer than a minute.
    model.preemption_bound = (calls.len() > 2).then_some(3);
    model.check(move || {
        let store = Arc::new(store(rpm));
        let live = Arc::new(AtomicU64::new(0));
        let committed = Arc::new(AtomicU64::new(0));
        let threads: Vec<_> = calls
            .iter()
            .map(|&(client, commit)| {
                let (store, live, committed) = (store.clone(), live.clone(), committed.clone());
                loom::thread::spawn(move || {
                    let (verdict, _, hold) = store.try_hold(client, "m", 10).unwrap();
                    let Some(hold) = hold else {
                        assert_ne!(verdict, Verdict::Accepted);
                        return;
                    };
                    assert!(live.fetch_add(1, Ordering::SeqCst) < rpm);
                    if commit {
                        committed.fetch_add(1, Ordering::SeqCst);
                        hold.commit();
                    } else {
                        live.fetch_sub(1, Ordering::SeqCst);
                        drop(hold);
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        // Exactly the committed calls remain, in the shared window and in all others.
        let count = committed.load(Ordering::SeqCst);
        let mut seen = [0; 2];
        for (seen, client) in seen.iter_mut().zip(["a", "b"]) {
            let (_, windows, _) = store.try_hold(client, "m", 0).unwrap();
            assert_eq!(windows.len(), 4);
            for window in &windows {
                assert_eq!(window.tokens, window.requests * 10);
            }
            let own = windows.iter().map(|w| w.requests).min().unwrap();
            assert!(windows.iter().filter(|w| w.requests == count).count() >= 2);
            *seen = own;
        }
        assert_eq!(seen[0] + seen[1], count);
    });
}

#[test]
fn two_calls_for_one_place() {
    explore(&[("a", true), ("b", true)], 1);
    explore(&[("a", true), ("b", false)], 1);
    explore(&[("a", false), ("a", true)], 1);
}

#[test]
fn three_calls_for_two_places() {
    explore(&[("a", true), ("b", false), ("b", true)], 2);
}
