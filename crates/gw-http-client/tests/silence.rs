//! Silence that means nothing, and silence that means that the other side is gone. The tests that
//! cut a path need root and `iptables`, best in a container of its own.
#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

mod common;

use common::{Ca, KEY, client_with, outbound, read_request, stream_cx, target};
use gw_http_client::Client;
use gw_types::{AttemptCx, GatewayError, Proof, ProviderClient, Sent};
use std::net::SocketAddr;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::sleep;
use tokio_rustls::TlsAcceptor;

const HEAD: &str =
    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n";
const EVENT: &str = "3\r\nabc\r\n";
const END: &str = "0\r\n\r\n";

/// What a provider does with its next request: waits, and what it then writes.
type Script = &'static [(u64, &'static str)];

struct Provider {
    address: SocketAddr,
    /// The gateway's port of each connection.
    ports: Arc<Mutex<Vec<u16>>>,
    asked: Arc<AtomicUsize>,
}

async fn play(mut s: impl AsyncRead + AsyncWrite + Unpin, script: Script, asked: Arc<AtomicUsize>) {
    while read_request(&mut s).await.is_some() {
        asked.fetch_add(1, SeqCst);
        for (wait, text) in script {
            sleep(Duration::from_secs(*wait)).await;
            if s.write_all(text.as_bytes()).await.is_err() || s.flush().await.is_err() {
                return;
            }
        }
    }
}

impl Provider {
    async fn start(ca: Option<&Ca>, script: Script) -> Self {
        let tls = ca.map(|ca| TlsAcceptor::from(ca.server(&["localhost"])));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (ports, asked) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicUsize::new(0)));
        let (seen, count) = (ports.clone(), asked.clone());
        tokio::spawn(async move {
            loop {
                let (tcp, peer) = listener.accept().await.unwrap();
                seen.lock().unwrap().push(peer.port());
                let (tls, count) = (tls.clone(), count.clone());
                tokio::spawn(async move {
                    match tls {
                        None => play(tcp, script, count).await,
                        Some(tls) => play(tls.accept(tcp).await.unwrap(), script, count).await,
                    }
                });
            }
        });
        Self { address, ports, asked }
    }

    fn url(&self, tls: bool) -> String {
        format!("http{}://localhost:{}/v1/x", if tls { "s" } else { "" }, self.address.port())
    }

    fn port(&self) -> u16 {
        *self.ports.lock().unwrap().last().unwrap()
    }

    async fn asked(&self, times: usize) {
        while self.asked.load(SeqCst) < times {
            sleep(Duration::from_millis(5)).await;
        }
    }

    /// Drop everything that the provider sends to this port from now on.
    fn cut(&self, port: u16) {
        let (from, to) = (self.address.port().to_string(), port.to_string());
        let rule = ["-I", "INPUT", "-p", "tcp", "--sport", &from, "--dport", &to, "-j", "DROP"];
        assert!(Command::new("iptables").args(rule).status().unwrap().success());
    }
}

/// The bytes of the body, or the error and whether the head had come.
async fn call(client: &Client, url: &str, cx: &AttemptCx) -> Result<usize, (GatewayError, bool)> {
    let target = target(KEY);
    let mut reply = client.send(outbound(url, "{}"), &target, cx).await.map_err(|e| (e, false))?;
    let mut size = 0;
    while let Some(chunk) = reply.body.next().await.map_err(|e| (e, true))? {
        size += chunk.len();
    }
    Ok(size)
}

/// Plain and with TLS at the same time.
async fn both<F: Future<Output = ()>>(test: impl Fn(Option<Ca>) -> F) {
    tokio::join!(test(None), test(Some(Ca::new("silence"))));
}

fn client(ca: Option<&Ca>) -> Client {
    client_with(ca.map_or("", |ca| &ca.pem), |_| {})
}

#[tokio::test]
#[ignore = "needs root and iptables"]
async fn a_dead_path_ends_the_wait_for_the_head() {
    both(|ca| async move {
        let provider = Provider::start(ca.as_ref(), &[(200, HEAD)]).await;
        let (client, url) = (client(ca.as_ref()), provider.url(ca.is_some()));
        let cx = stream_cx(300.0, 300.0);
        let cut = async {
            provider.asked(1).await;
            provider.cut(provider.port());
            Instant::now()
        };
        let (result, began) = tokio::join!(call(&client, &url, &cx), cut);
        let (error, head) = result.unwrap_err();
        let seconds = began.elapsed().as_secs();
        assert!((40..60).contains(&seconds) && !head, "{seconds} s, {error:?}");
        // The provider has the request and may bill it, so the hold has to stay.
        assert_eq!((error.sent, error.proof), (Sent::Maybe, Proof::Unknown));
    })
    .await;
}

#[tokio::test]
#[ignore = "needs root and iptables"]
async fn a_dead_path_ends_an_open_stream() {
    both(|ca| async move {
        let provider = Provider::start(ca.as_ref(), &[(0, HEAD), (0, EVENT), (200, END)]).await;
        let (client, url) = (client(ca.as_ref()), provider.url(ca.is_some()));
        let cx = stream_cx(300.0, 300.0);
        let cut = async {
            provider.asked(1).await;
            sleep(Duration::from_secs(1)).await;
            provider.cut(provider.port());
            Instant::now()
        };
        let (result, began) = tokio::join!(call(&client, &url, &cx), cut);
        let (error, head) = result.unwrap_err();
        let seconds = began.elapsed().as_secs();
        assert!((40..60).contains(&seconds) && head, "{seconds} s, {error:?}");
        assert_eq!(error.proof, Proof::Unknown);
    })
    .await;
}

/// A connection of the pool that died while it rested is replaced, and no request is lost.
#[tokio::test]
#[ignore = "needs root and iptables"]
async fn a_dead_resting_connection_is_never_used() {
    both(|ca| async move {
        let provider = Provider::start(ca.as_ref(), &[(0, HEAD), (0, EVENT), (0, END)]).await;
        let (client, url) = (client(ca.as_ref()), provider.url(ca.is_some()));
        assert_eq!(call(&client, &url, &stream_cx(20.0, 20.0)).await.unwrap(), 3);
        provider.cut(provider.port());
        sleep(Duration::from_secs(65)).await;
        let began = Instant::now();
        assert_eq!(call(&client, &url, &stream_cx(20.0, 20.0)).await.unwrap(), 3);
        assert!(began.elapsed() < Duration::from_secs(2));
        assert_eq!(provider.ports.lock().unwrap().len(), 2);
    })
    .await;
}

/// A reasoning model may think for minutes, before the head and between two events.
#[tokio::test]
#[ignore = "takes four minutes"]
async fn a_provider_that_thinks_for_minutes_is_not_cut() {
    const SLOW: [Script; 2] =
        [&[(240, HEAD), (0, EVENT), (0, END)], &[(0, HEAD), (0, EVENT), (240, EVENT), (0, END)]];
    both(|ca| async move {
        for_each_at_once(SLOW, |script| {
            let ca = ca.as_ref();
            async move {
                let provider = Provider::start(ca, script).await;
                let (client, url) = (client(ca), provider.url(ca.is_some()));
                let size = call(&client, &url, &stream_cx(300.0, 300.0)).await.unwrap();
                assert_eq!(size, 3 * script.iter().filter(|(_, text)| *text == EVENT).count());
            }
        })
        .await;
    })
    .await;
}

async fn for_each_at_once<F: Future<Output = ()>>(scripts: [Script; 2], run: impl Fn(Script) -> F) {
    let [a, b] = scripts;
    tokio::join!(run(a), run(b));
}

/// Keepalive probes don't make a healthy connection look used.
#[tokio::test]
#[ignore = "takes a minute"]
async fn a_healthy_connection_is_used_again_after_a_rest() {
    both(|ca| async move {
        let provider = Provider::start(ca.as_ref(), &[(0, HEAD), (0, EVENT), (0, END)]).await;
        let (client, url) = (client(ca.as_ref()), provider.url(ca.is_some()));
        for rest in [0, 65] {
            sleep(Duration::from_secs(rest)).await;
            assert_eq!(call(&client, &url, &stream_cx(20.0, 20.0)).await.unwrap(), 3);
        }
        assert_eq!(provider.ports.lock().unwrap().len(), 1);
    })
    .await;
}

#[tokio::test]
async fn the_begin_of_a_stream_can_have_its_own_limit() {
    let provider = Provider::start(None, &[(2, HEAD), (0, EVENT), (0, END)]).await;
    let (url, short) = (provider.url(false), Duration::from_millis(500));
    let client = client_with("", |options| options.limits.stream_start = Some(short));
    let (error, _) = call(&client, &url, &stream_cx(20.0, 20.0)).await.unwrap_err();
    assert_eq!((error.sent, error.proof), (Sent::Maybe, Proof::Unknown));
    assert_eq!(error.message, "ReadTimeout: The provider did not begin its stream in time");
    // A buffered reply has the time of the whole call.
    assert_eq!(call(&client, &url, &common::cx(20.0)).await.unwrap(), 3);
}
