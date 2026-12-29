//! A client whose path died can't say that it left. Its stream has to end all the same.
#![allow(clippy::unwrap_used)]

mod common;

use common::{Running, get};
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::time::sleep;

#[tokio::test]
#[ignore = "needs root and iptables"]
async fn a_client_that_is_gone_without_a_word_is_noticed() {
    let running = Running::new(gw_http_server::Config::default());
    let (mut gone, mut healthy) = (running.client().await, running.client().await);
    gone.send(get("/wait")).await;
    running.app.until("waiting").await;
    healthy.send(get("/deaf")).await;
    let ports = [gone.s.local_addr().unwrap().port(), running.address.port()];
    let [from, to] = ports.map(|port| port.to_string());
    let rule = ["-I", "INPUT", "-p", "tcp", "--sport", &from, "--dport", &to, "-j", "DROP"];
    assert!(Command::new("iptables").args(rule).status().unwrap().success());
    let began = Instant::now();
    while !running.app.notes.lock().unwrap().contains(&"gone".to_owned()) {
        assert!(began.elapsed() < Duration::from_secs(60), "never noticed");
        sleep(Duration::from_millis(100)).await;
    }
    assert!(began.elapsed() > Duration::from_secs(40));
    // The other one is as silent, but alive, so nobody closed it.
    let mut byte = [0];
    let read = healthy.s.try_read(&mut byte);
    assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}
