//! In a process of its own, because it needs two descriptors for each connection and many systems
//! allow 1,024.

mod common;

use common::{KEY, OK, Server, client, cx, outbound, read_request, target};
use gw_http_client::{Client, Limits, read_all};
use gw_types::ProviderClient;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::time::sleep;

/// Above the 200 idle connections that Python kept.
const BURST: usize = 400;

async fn call(client: &Client, url: &str) {
    let (target, cx) = (target(KEY), cx(20.0));
    let mut reply = client.send(outbound(url, "{}"), &target, &cx).await.unwrap();
    read_all(&mut *reply.body, 100).await.unwrap();
}

#[test]
fn as_many_stay_idle_as_may_be_open() {
    let limits = Limits::default();
    assert_eq!((limits.connections, limits.idle), (500, 500));
}

/// The newest connection is used first, and a whole burst stays for the next one.
#[tokio::test]
async fn bursts_reuse_every_connection_and_single_requests_the_newest() {
    let log = Arc::new(Mutex::new(vec![]));
    let seen = log.clone();
    let server = Server::start(None, move |mut s, n| {
        let seen = seen.clone();
        async move {
            while read_request(&mut s).await.is_some() {
                seen.lock().unwrap().push(n);
                sleep(Duration::from_millis(100)).await;
                s.write_all(OK).await.unwrap();
            }
        }
    })
    .await;
    let client = Arc::new(client(""));
    let url = server.url("http", "127.0.0.1");
    for _ in 0..3 {
        let mut burst = tokio::task::JoinSet::new();
        for _ in 0..BURST {
            let (client, url) = (client.clone(), url.clone());
            burst.spawn(async move { call(&client, &url).await });
        }
        burst.join_all().await;
        assert_eq!((server.accepted(), client.connections()), (BURST, (0, BURST)));
    }
    log.lock().unwrap().clear();
    for _ in 0..5 {
        call(&client, &url).await;
    }
    let log = log.lock().unwrap();
    assert!(log.iter().all(|n| *n == log[0]), "{log:?}");
}
