//! No notice is lost, whatever the threads do.
#![allow(clippy::unwrap_used)]

use forgebench_gateway_native::engine::Engine;
use forgebench_gateway_native::ready::Ready;
use std::collections::HashSet;
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use tokio::io::unix::AsyncFd;

#[tokio::test]
#[allow(deprecated)] // The port outlives the watcher here.
async fn every_notice_arrives_once() {
    let ready = Arc::new(Ready::new().unwrap());
    let writers: Vec<_> = (0..4_u64)
        .map(|w| {
            let ready = ready.clone();
            thread::spawn(move || (0..20_000).for_each(|i| ready.notify(w * 20_000 + i)))
        })
        .collect();
    let (watched, mut seen) = (AsyncFd::new(ready.fd()).unwrap(), HashSet::new());
    while seen.len() < 80_000 {
        // Only when the socket says so, as an event loop does.
        let wait = tokio::time::timeout(Duration::from_secs(5), watched.readable());
        wait.await.expect("a notice was lost").unwrap().clear_ready();
        ready.take().into_iter().for_each(|n| assert!(seen.insert(n)));
    }
    writers.into_iter().for_each(|w| w.join().unwrap());
}

#[test]
fn a_closed_engine_is_dead_and_closing_twice_is_fine() {
    let engine = Engine::new(None, None).unwrap();
    assert!(engine.alive() && engine.ours());
    engine.close();
    engine.close();
    assert!(!engine.alive());
    assert_eq!(engine.connections(), (0, 0));
}
