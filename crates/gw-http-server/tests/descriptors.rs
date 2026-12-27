//! A process without free descriptors delays connections and loses none. Alone in its process.
#![allow(missing_docs)]
mod common;
use common::*;
use gw_http_server::Config;
use rustix::process::{Resource, Rlimit, setrlimit};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exhausted_descriptors() {
    let told = Arc::new(AtomicUsize::new(0));
    let count = told.clone();
    let log = Arc::new(move |_: &str| {
        count.fetch_add(1, SeqCst);
    });
    let s = Running::new(Config { log, ..Config::default() });
    let open = || std::fs::read_dir("/proc/self/fd").map(|d| d.count() as u64);
    let before = open().unwrap();
    // The clients have their descriptors already. The server gets too few for all of them.
    let sockets: Vec<_> = (0..60).map(|_| tokio::net::TcpSocket::new_v4().unwrap()).collect();
    let limit = Some(open().unwrap() + 20);
    setrlimit(Resource::Nofile, Rlimit { current: limit, maximum: limit }).unwrap();
    let mut clients = vec![];
    for socket in sockets {
        let mut c = Client::new(socket.connect(s.address).await.unwrap());
        c.send(get("/a")).await;
        clients.push(c);
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(told.load(SeqCst), 1, "one message, not one per attempt");
    for mut c in clients {
        assert_eq!(c.read().await.text(), "GET /a - 0:");
    }
    for _ in 0..100 {
        if open().is_ok_and(|n| n <= before) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("{:?} descriptors, {before} before", open());
}
