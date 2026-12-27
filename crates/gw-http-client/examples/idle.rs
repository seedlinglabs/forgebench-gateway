//! Measures how the client treats idle connections. Two processes, TLS on loopback.
//!
//! idle burst IDLE         bursts of 400 requests, keeping IDLE connections: handshakes and p99
//! idle close              a provider that closes idle connections: lost requests
//! idle memory BYTES [http]  client memory per idle connection after a body of BYTES

#[path = "../tests/common/mod.rs"]
mod common;

use common::{Ca, KEY, client_with, cx, outbound, target};
use gw_http_client::{Client, read_all};
use gw_types::ProviderClient;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

/// Answers after 30 ms. With `close`, it gives up a connection that was idle for that many
/// milliseconds, and what arrives in the 20 ms after that is lost: a FIN that is on its way.
async fn provider(close: u64, tls: bool) {
    let ca = Ca::new("bench");
    let config = tls.then(|| ca.server(&["localhost"]));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    println!("{}", listener.local_addr().unwrap().port());
    println!("{}", ca.pem.replace('\n', "|"));
    let accepted = Arc::new(AtomicUsize::new(0));
    loop {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = tcp.set_nodelay(true);
        let (n, config) = (accepted.clone(), config.clone());
        tokio::spawn(async move {
            n.fetch_add(1, Ordering::SeqCst);
            match config {
                None => answer(tcp, close, n).await,
                Some(config) => {
                    let tls = tokio_rustls::TlsAcceptor::from(config).accept(tcp).await;
                    answer(tls.ok()?, close, n).await
                }
            }
        });
    }
}

async fn answer(stream: impl common::Duplex, close: u64, n: Arc<AtomicUsize>) -> Option<()> {
    let mut s = BufReader::new(stream);
    loop {
        let wait = Duration::from_millis(if close == 0 { 1 << 30 } else { close });
        let mut line = String::new();
        let Ok(read) = timeout(wait, s.read_line(&mut line)).await else {
            sleep(Duration::from_millis(20)).await;
            return None;
        };
        if read.ok()? == 0 {
            return None;
        }
        let mut length = 0;
        while line != "\r\n" {
            line.clear();
            s.read_line(&mut line).await.ok()?;
            if let Some(text) = line.strip_prefix("content-length: ") {
                length = text.trim().parse().ok()?;
            }
        }
        tokio::io::copy(&mut (&mut s).take(length), &mut tokio::io::sink()).await.ok()?;
        sleep(Duration::from_millis(30)).await;
        let body = n.load(Ordering::SeqCst).to_string();
        let reply = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{body}", body.len());
        s.write_all(reply.as_bytes()).await.ok()?;
        s.flush().await.ok()?;
    }
}

/// The number of connections that the provider has seen, and the time it took.
async fn call(client: &Client, url: &str, body: bytes::Bytes) -> Option<(usize, Duration)> {
    let start = Instant::now();
    let (target, cx) = (target(KEY), cx(20.0));
    let mut reply = client.send(outbound(url, body), &target, &cx).await.ok()?;
    let body = read_all(&mut *reply.body, 100).await.ok()?;
    Some((std::str::from_utf8(&body).ok()?.parse().ok()?, start.elapsed()))
}

fn memory() -> usize {
    let text = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = text.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap();
    line.trim().trim_end_matches(" kB").parse().unwrap()
}

async fn burst(client: &Arc<Client>, url: &str, n: usize, body: &bytes::Bytes) -> Vec<Duration> {
    let mut all = JoinSet::new();
    for _ in 0..n {
        let (client, url, body) = (client.clone(), url.to_owned(), body.clone());
        all.spawn(async move { call(&client, &url, body).await.map(|r| r.1) });
    }
    all.join_all().await.into_iter().flatten().collect()
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let number = |i: usize| args.get(i).map_or(0, |a| a.parse().unwrap());
    let tls = args.last().unwrap() != "http";
    if args[0] == "provider" {
        return provider(number(1) as u64, tls).await;
    }
    let close = if args[0] == "close" { "300" } else { "0" };
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args(["provider", close, if tls { "https" } else { "http" }]).stdout(Stdio::piped());
    let mut child = command.spawn().unwrap();
    let mut lines = std::io::BufRead::lines(std::io::BufReader::new(child.stdout.take().unwrap()));
    let port = lines.next().unwrap().unwrap();
    let pem = lines.next().unwrap().unwrap().replace('|', "\n");
    let client = Arc::new(client_with(&pem, |o| {
        if args[0] == "burst" {
            o.limits.idle = number(1);
        }
    }));
    let url = format!("{}://localhost:{port}/", if tls { "https" } else { "http" });
    let small = bytes::Bytes::from(vec![b'x'; 1000]);
    match &*args[0] {
        "burst" => {
            burst(&client, &url, 400, &small).await; // The first one always connects.
            let before = call(&client, &url, small.clone()).await.unwrap().0;
            let mut times = vec![];
            for _ in 0..25 {
                sleep(Duration::from_millis(100)).await;
                times.extend(burst(&client, &url, 400, &small).await);
            }
            let made = call(&client, &url, small).await.unwrap().0 - before;
            times.sort();
            let at = |q: usize| times[times.len() * q / 100].as_secs_f64() * 1000.0;
            println!(
                "keep {}: {} requests, {:.1}% needed a handshake, p50 {:.0} ms, p99 {:.0} ms",
                number(1),
                times.len(),
                made as f64 * 100.0 / times.len() as f64,
                at(50),
                at(99)
            );
        }
        "close" => {
            // 40 requests a second, and every 800 ms a burst that leaves old connections.
            let (mut all, mut n) = (JoinSet::new(), 0);
            for tick in 0..2400_u64 {
                for _ in 0..if tick % 32 == 0 { 40 } else { 1 } {
                    let (client, url, body) = (client.clone(), url.clone(), small.clone());
                    all.spawn(async move { call(&client, &url, body).await.is_some() });
                    n += 1;
                }
                sleep(Duration::from_millis(17 + (tick * 7919) % 17)).await;
            }
            let good = all.join_all().await.into_iter().filter(|ok| *ok).count();
            println!("{n} requests, {} lost", n - good);
        }
        _ => {
            let body = bytes::Bytes::from(vec![b'x'; number(1)]);
            // Warm up on one connection, so that only the others count.
            call(&client, &url, body.clone()).await.unwrap();
            let before = memory();
            burst(&client, &url, 500, &body).await;
            sleep(Duration::from_millis(500)).await;
            let idle = client.connections().1;
            let each = (memory() - before) as f64 / (idle - 1) as f64;
            println!("{} byte bodies, tls {tls}: {idle} idle, {each:.1} KiB each", number(1));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}
