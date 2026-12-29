//! Providers and proxies that misbehave, and callers that give up.

mod common;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::{Ca, KEY, Server, client, client_with, cx, outbound, read_request, stream_cx, target};
use gw_http_client::{Client, Proxies, read_all};
use gw_types::{AttemptCx, Dialect, GatewayError, Proof, ProviderClient, Sent, render};
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn call(
    client: &Client,
    url: &str,
    body: &str,
    cx: &AttemptCx,
) -> Result<Vec<u8>, GatewayError> {
    let mut reply = client.send(outbound(url, body.to_owned()), &target(KEY), cx).await?;
    Ok(read_all(&mut *reply.body, 64 << 20).await?.to_vec())
}

/// Extensions and padding are legal on every chunk. Their sum must not end a long stream.
#[tokio::test]
async fn chunk_extensions_do_not_add_up() {
    let mut wire = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
    for _ in 0..2000 {
        wire.extend_from_slice(b"1;sig=0123456789abcdef\r\nx\r\n");
    }
    wire.extend_from_slice(b"0\r\n\r\n");
    let server = Server::fixed(None, wire.leak()).await;
    let body = call(&client(""), &server.url("http", "127.0.0.1"), "{}", &cx(5.0)).await;
    assert_eq!(body.map(|b| b.len()).map_err(|e| e.message), Ok(2000));
}

/// One endless extension is still refused.
#[tokio::test]
async fn one_chunk_extension_is_bounded() {
    let mut wire = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n1;".to_vec();
    wire.extend_from_slice(&[b'a'; 20 << 10]);
    wire.extend_from_slice(b"\r\nx\r\n0\r\n\r\n");
    let server = Server::fixed(None, wire.leak()).await;
    let body = call(&client(""), &server.url("http", "127.0.0.1"), "{}", &cx(5.0)).await;
    assert!(body.is_err());
}

/// A proxy that repeats its own credential must not get it into an error for the client.
#[tokio::test]
async fn proxy_credentials_are_masked() {
    let basic = STANDARD.encode("user:hunter2-proxy-pass");
    let text = format!("denied Basic {basic} hunter2-proxy-pass");
    let wire = format!("HTTP/1.1 407 {text}\r\ncontent-length: {}\r\n\r\n{text}", text.len());
    let server = Server::fixed(None, wire.leak().as_bytes()).await;
    let proxy = format!("http://user:hunter2-proxy-pass@{}", server.address);
    let client = client_with("", |o| {
        o.proxies = Proxies::from_env([("ALL_PROXY".to_owned(), proxy)]).unwrap();
    });
    for (url, sent) in [("http://a.test/v1", Sent::Maybe), ("https://a.test/v1", Sent::No)] {
        let error = call(&client, url, "{}", &cx(5.0)).await.unwrap_err();
        assert_eq!(error.sent, sent, "{url}");
        assert!(error.message.contains("denied"), "{url}: {}", error.message);
        assert!(!error.message.contains(&basic), "{url}: {}", error.message);
        assert!(!error.message.contains("hunter2"), "{url}: {}", error.message);
    }
}

/// A long refusal isn't cut inside a credential.
#[tokio::test]
async fn a_long_refusal_of_a_proxy_shows_no_part_of_a_credential() {
    for before in 80..100 {
        let text = format!("{} hunter2-proxy-pass", "x".repeat(before));
        let wire = format!("HTTP/1.1 407 {text}\r\ncontent-length: 0\r\n\r\n");
        let server = Server::fixed(None, wire.leak().as_bytes()).await;
        let proxy = format!("http://user:hunter2-proxy-pass@{}", server.address);
        let client = client_with("", |o| {
            o.proxies = Proxies::from_env([("ALL_PROXY".to_owned(), proxy)]).unwrap();
        });
        let error = call(&client, "https://a.test/v1", "{}", &cx(5.0)).await.unwrap_err();
        assert!(error.message.contains("407"), "{}", error.message);
        assert!(!error.message.contains(" h"), "{before}: {}", error.message);
    }
}

/// The resolver reads 0X7F000001 as 127.0.0.1, so it is as odd as 0x7f000001.
#[tokio::test]
async fn hexadecimal_addresses_are_refused_in_any_case() {
    let server = Server::fixed(None, common::OK).await;
    for host in ["0x7f000001", "0X7F000001", "0X7f000001"] {
        let cx = cx(5.0);
        let error = call(&client(""), &server.url("http", host), "{}", &cx).await;
        assert!(error.is_err_and(|e| e.sent == Sent::No), "{host}");
    }
    assert_eq!(server.accepted(), 0);
}

/// `user-agent: forgebench-gateway/VERSION`.
#[tokio::test]
async fn the_user_agent_has_a_version() {
    let heads = Arc::new(Mutex::new(String::new()));
    let seen = heads.clone();
    let server = Server::start(None, move |mut s, _| {
        let seen = seen.clone();
        async move {
            if let Some((head, _)) = read_request(&mut s).await {
                *seen.lock().unwrap() = head;
            }
            let _ = s.write_all(common::OK).await;
        }
    })
    .await;
    call(&client(""), &server.url("http", "127.0.0.1"), "{}", &cx(5.0)).await.unwrap();
    let head = heads.lock().unwrap().clone();
    let agent = head.lines().find_map(|l| l.strip_prefix("user-agent: ")).unwrap();
    assert!(
        agent
            .strip_prefix("forgebench-gateway/")
            .is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit())),
        "{agent}"
    );
    assert!(head.contains("\r\naccept-encoding: gzip, deflate\r\n"));
}

/// Pooled connections that the server closes at any moment, with and without TLS. A request
/// that the server saw is never "not sent", none arrives twice, and no reply goes to another
/// request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn closing_races() {
    let ca = Ca::new("races");
    for tls in [None, Some(ca.server(&["localhost"])), Some(ca.tls12(&["localhost"]))] {
        let scheme = if tls.is_some() { "https" } else { "http" };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (log, count) = (seen.clone(), Arc::new(AtomicUsize::new(0)));
        let server = Server::start(tls, move |mut s, _| {
            let (log, count) = (log.clone(), count.clone());
            async move {
                while let Some((_, body)) = read_request(&mut s).await {
                    let n = count.fetch_add(1, Ordering::SeqCst);
                    let id = String::from_utf8(body).unwrap();
                    log.lock().unwrap().push(id.clone());
                    let mut reply =
                        format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{id}", id.len());
                    if n % 7 == 3 {
                        reply.push_str("HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nstale");
                    }
                    if n % 11 == 5 {
                        reply.truncate(n % reply.len());
                    }
                    if s.write_all(reply.as_bytes()).await.is_err() || s.flush().await.is_err() {
                        return;
                    }
                    if n % 5 == 1 || n % 11 == 5 {
                        // Close around the moment the next request is written.
                        for _ in 0..n % 40 {
                            tokio::task::yield_now().await;
                        }
                        if n % 2 == 0 {
                            let _ = s.shutdown().await;
                        }
                        return;
                    }
                }
            }
        })
        .await;
        let client = Arc::new(client(&ca.pem));
        let url = server.url(scheme, "localhost");
        let tasks: Vec<_> = (0..16)
            .map(|t| {
                let (client, url) = (client.clone(), url.clone());
                tokio::spawn(async move {
                    let mut results = vec![];
                    for i in 0..400 {
                        let (id, cx) = (format!("id-{t}-{i}"), cx(20.0));
                        let result = call(&client, &url, &id, &cx).await;
                        if let Ok(body) = &result {
                            assert_eq!(String::from_utf8_lossy(body), id);
                        }
                        results.push((id, result, cx.sent()));
                    }
                    results
                })
            })
            .collect();
        let mut results = vec![];
        for task in tasks {
            results.extend(task.await.unwrap());
        }
        let log = seen.lock().unwrap().clone();
        let unique: HashSet<_> = log.iter().collect();
        assert_eq!(unique.len(), log.len(), "a request arrived twice");
        let mut failed = 0;
        for (id, result, sent) in results {
            if let Err(e) = &result {
                failed += 1;
                assert_eq!(e.sent, sent);
            }
            if unique.contains(&id) {
                assert_eq!(sent, Sent::Maybe, "{id}");
            }
        }
        assert!(failed > 0, "the races did not happen");
        println!("{scheme}: {} arrived, {failed} failed", log.len());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(client.connections().0, 0, "a place in the pool leaked");
    }
}

/// A caller that polls in turns, for example to send its own keep-alive, must not switch the
/// idle timeout off.
#[tokio::test]
async fn cancelled_polls_do_not_restart_the_idle_timeout() {
    let server = Server::start(None, |mut s, _| async move {
        read_request(&mut s).await;
        let head = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n1\r\nx\r\n";
        s.write_all(head).await.unwrap();
        let _ = s.read(&mut [0; 1]).await;
    })
    .await;
    let (client, target, cx) = (client(""), target(KEY), stream_cx(5.0, 0.2));
    let out = outbound(&server.url("http", "localhost"), "{}");
    let mut body = client.send(out, &target, &cx).await.unwrap().body;
    assert!(body.next().await.unwrap().is_some());
    for _ in 0..40 {
        if let Ok(next) = tokio::time::timeout(Duration::from_millis(50), body.next()).await {
            assert!(next.unwrap_err().message.contains("idle timeout"));
            return;
        }
    }
    panic!("a silent stream was kept for ten times its limit");
}

/// Run alone, with a resolver that never answers: `--dns 192.0.2.1`,
/// `--ignored --exact one_dead_name_leaves_threads_for_others`.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a silent resolver"]
async fn one_dead_name_leaves_threads_for_others() {
    let limit = Duration::from_millis(500);
    let dead = Arc::new(client_with("", |o| o.limits.connect = limit));
    let server = Server::fixed(None, common::OK).await;
    let calls: Vec<_> = (0..600)
        .map(|_| {
            let dead = dead.clone();
            tokio::spawn(async move { call(&dead, "http://dead.test/", "{}", &cx(5.0)).await })
        })
        .collect();
    for result in calls {
        assert_eq!(result.await.unwrap().unwrap_err().sent, Sent::No);
    }
    let result = call(&dead, &server.url("http", "localhost"), "{}", &cx(5.0)).await;
    println!("{result:?}");
    // The runtime would wait for the abandoned lookups.
    std::process::exit(i32::from(result.is_err()));
}

/// Run alone, with a low limit: `--ulimit nofile=256`, `--ignored --exact no_files_left`.
#[tokio::test]
#[ignore = "needs a low limit of open files"]
async fn no_files_left() {
    let server = Server::fixed(None, common::OK).await;
    let (client, url) = (client(""), server.url("http", "localhost"));
    call(&client, &url, "{}", &cx(5.0)).await.unwrap();
    client.close();
    let client = common::client("");
    let mut held = vec![];
    while let Ok(file) = std::fs::File::open("/dev/null") {
        held.push(file);
        assert!(held.len() < 5000, "set a low limit");
    }
    for _ in 0..50 {
        let error = call(&client, &url, "{}", &cx(5.0)).await.unwrap_err();
        assert_eq!((error.sent, error.proof), (Sent::No, Proof::Unsent), "{}", error.message);
    }
    drop(held);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    // The old listener stopped when it ran out of files too.
    let server = Server::fixed(None, common::OK).await;
    call(&client, &server.url("http", "localhost"), "{}", &cx(5.0)).await.unwrap();
    assert_eq!(client.connections().0, 0);
}

/// A key can lie across any two reads, and right at the limit of an error body.
#[tokio::test]
async fn split_and_cut_secrets_are_masked() {
    let text = "bad \u{345}sk-abcdefghijkl and synthetic-key-0123456789";
    for at in 1..text.len() {
        let server = Server::start(None, move |mut s, _| async move {
            read_request(&mut s).await;
            let (a, b) = text.as_bytes().split_at(at);
            let head = format!("HTTP/1.1 400 X\r\ntransfer-encoding: chunked\r\n\r\n{at:x}\r\n");
            let _ = s.write_all(&[head.as_bytes(), a, b"\r\n"].concat()).await;
            tokio::time::sleep(Duration::from_millis(2)).await;
            let size = format!("{:x}\r\n", b.len());
            let _ = s.write_all(&[size.as_bytes(), b, b"\r\n0\r\n\r\n"].concat()).await;
        })
        .await;
        let url = server.url("http", "127.0.0.1");
        let error = call(&client(""), &url, "{}", &cx(5.0)).await.unwrap_err();
        assert_eq!(error.message, "bad \u{345}*** and ***", "{at}");
    }
    // Around 64 KiB, and around the 2000 characters of a message.
    for (from, to) in [((64 << 10) - 40, (64 << 10) + 10), (1960, 2010)] {
        for before in from..to {
            let body = format!("{}{KEY} sk-abcdefghijkl", " ".repeat(before));
            let wire = format!("HTTP/1.1 400 X\r\ncontent-length: {}\r\n\r\n{body}", body.len());
            let server = Server::fixed(None, wire.leak().as_bytes()).await;
            let url = server.url("http", "127.0.0.1");
            let error = call(&client(""), &url, "{}", &cx(5.0)).await.unwrap_err();
            let shown = error.message.trim_start();
            assert!(!shown.contains("syn") && !shown.contains("sk-"), "{before}: {shown}");
        }
    }
}

/// Each piece of an error reply that a client could see, with the key in it.
#[tokio::test]
async fn metadata_with_a_key_is_dropped() {
    let plain = r#"{"error":{"message":"no"}}"#.to_owned();
    let field = |name: &str| format!(r#"{{"error":{{"message":"no","{name}":"{KEY}"}}}}"#);
    let mut replies = vec![
        ("retry-after: 17, 23".to_owned(), plain.clone()),
        ("x-a: b".to_owned(), field("message2")),
    ];
    for name in [
        "retry-after",
        "request-id",
        "x-request-id",
        "content-type",
        "x-ratelimit-remaining-requests",
        "anthropic-ratelimit-tokens-limit",
        "set-cookie",
    ] {
        replies.push((format!("{name}: {KEY}"), plain.clone()));
    }
    for name in ["type", "code", "param", "request_id"] {
        replies.push(("x-a: b".to_owned(), field(name)));
    }
    for (header, body) in replies {
        let size = body.len();
        let wire = format!("HTTP/1.1 503 X\r\n{header}\r\ncontent-length: {size}\r\n\r\n{body}");
        let server = Server::fixed(None, wire.leak().as_bytes()).await;
        let url = server.url("http", "127.0.0.1");
        let error = call(&client(""), &url, "{}", &cx(5.0)).await.unwrap_err();
        for dialect in [Dialect::OpenAi, Dialect::Anthropic] {
            let shown = render(&error, dialect);
            assert!(shown.headers.is_empty(), "{header}: {:?}", shown.headers);
            let want: &[u8] = match dialect {
                Dialect::Anthropic => br#"{"type":"error","error":{"message":"no"}}"#,
                _ => br#"{"error":{"message":"no"}}"#,
            };
            assert_eq!(&*shown.body, want, "{header} {body}"); // metadata_with a key
        }
        assert!(!format!("{error:?}").contains(KEY), "{header} {body}");
    }
}
