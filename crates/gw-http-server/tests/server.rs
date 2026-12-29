//! The server over real sockets.
#![allow(missing_docs)]
mod common;
use common::*;
use gw_http_server::{Config, Stop};
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;
use tokio::time::sleep;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_on_one_connection() {
    let s = Running::new(Config::default());
    let mut c = s.client().await;
    assert_eq!(c.ask(get("/a?b=1")).await.text(), "GET /a b=1 0:");
    assert_eq!(c.ask(post("/p", "hello")).await.text(), "POST /p - 5:hello");
    // Pipelined, with a stream in between, and cut anywhere.
    let mut all = post("/1", "one") + &get("/stream") + &get("/204") + &get("/304");
    all += "HEAD /h HTTP/1.1\r\nhost: t\r\n\r\n";
    all += "POST /c HTTP/1.1\r\nhost: t\r\ntransfer-encoding: chunked\r\n\r\n3;a=b\r\nabc\r\n2\r\nde\r\n0\r\nx: y\r\n\r\n\r\n";
    all += &post("/2", "two");
    for cut in (0..all.len()).step_by(7) {
        c.send(&all[..cut]).await;
        sleep(ms(1)).await;
        c.send(&all[cut..]).await;
        assert_eq!(c.read().await.text(), "POST /1 - 3:one");
        assert_eq!(c.read().await.body, b"x".repeat(15));
        for status in [204, 304] {
            let r = c.head().await;
            assert_eq!(r.status, status);
            assert!(r.all("content-length").is_empty() && r.all("transfer-encoding").is_empty());
        }
        assert_eq!(c.head().await.all("content-length"), ["12"]);
        assert_eq!(c.read().await.text(), "POST /c - 5:abcde");
        assert_eq!(c.read().await.text(), "POST /2 - 3:two");
    }
    drop(c);
    assert_eq!(s.finish().await.cut, 0);
}

#[tokio::test]
async fn http_1_0_gets_one_response_without_chunks() {
    let s = Running::new(Config::default());
    let got = s.all("GET /a HTTP/1.0\r\nconnection: keep-alive\r\n\r\n").await;
    assert!(got.contains("connection: close") && got.ends_with("GET /a - 0:"), "{got}");
    let got = s.all("GET /stream HTTP/1.0\r\n\r\n").await;
    assert!(!got.contains("transfer-encoding") && got.ends_with(&"x".repeat(15)), "{got}");
    // Only a reset can say that such a response is incomplete.
    let mut c = s.client().await;
    c.send("GET /torn HTTP/1.0\r\n\r\n").await;
    use tokio::io::AsyncReadExt;
    let mut got = vec![];
    assert!(c.s.read_to_end(&mut got).await.is_err(), "{got:?}");
}

#[tokio::test]
async fn unread_bodies() {
    let s = Running::new(Config::default());
    let mut c = s.client().await;
    // All here: the connection goes on.
    assert_eq!(c.ask(post("/unread", "hello")).await.status, 401);
    assert_eq!(c.ask(post("/p", "x")).await.text(), "POST /p - 1:x");
    // Not all here, chunked, or waiting for permission: the client learns that it ends.
    for raw in [
        "POST /unread HTTP/1.1\r\nhost: t\r\ncontent-length: 99\r\n\r\nhello",
        "POST /unread HTTP/1.1\r\nhost: t\r\ntransfer-encoding: chunked\r\n\r\n0\r\n\r\n",
        "POST /unread HTTP/1.1\r\nhost: t\r\ncontent-length: 5\r\nexpect: 100-continue\r\n\r\n",
    ] {
        let mut c = s.client().await;
        let r = c.ask(raw).await;
        assert_eq!((r.status, r.all("connection")), (401, vec!["close"]));
        assert!(!c.more().await);
    }
    // A large upload is answered although the client is still sending it.
    let mut c = s.client().await;
    c.send(format!("POST /p HTTP/1.1\r\nhost: t\r\ncontent-length: {}\r\n\r\n", 17 * MIB)).await;
    c.send(vec![b'a'; 17 * MIB]).await;
    assert_eq!(c.read().await.status, 413);
    assert_eq!(s.app.notes.lock().unwrap()[..], ["TooLarge"]);
}

#[tokio::test]
async fn expect_continue() {
    let s = Running::new(Config::default());
    let mut c = s.client().await;
    c.send("POST /p HTTP/1.1\r\nhost: t\r\ncontent-length: 2\r\nexpect: 100-continue\r\n\r\n")
        .await;
    assert_eq!(c.head().await.status, 100);
    assert_eq!(c.ask("hi").await.text(), "POST /p - 2:hi");
    // A client that doesn't wait isn't told to go on.
    let head = "POST /p HTTP/1.1\r\nhost: t\r\ncontent-length: 2\r\nexpect: 100-continue\r\n\r\nhi";
    assert_eq!(c.ask(head).await.text(), "POST /p - 2:hi");
}

#[tokio::test]
async fn timeouts() {
    let config = Config {
        keep_alive: ms(300),
        head_timeout: ms(500),
        body_timeout: ms(300),
        ..Config::default()
    };
    let s = Running::new(config);
    let (t, got) = seconds(s.all("")).await;
    assert!(got.is_empty() && (0.25..1.0).contains(&t), "{t} {got}");
    let (t, got) = seconds(s.all("GET / HT")).await;
    assert!(got.starts_with("HTTP/1.1 408") && (0.45..1.0).contains(&t), "{t} {got}");
    // One byte at a time doesn't buy more time for a head.
    let mut c = s.client().await;
    let (t, ()) = seconds(async {
        for b in get(&"a".repeat(1000)).bytes() {
            c.send([b]).await;
            if tokio::time::timeout(ms(20), c.more()).await.is_ok() {
                break;
            }
        }
    })
    .await;
    assert!(t < 1.0 && c.buf.starts_with(b"HTTP/1.1 408"), "{t}");
    let got = s.all("POST / HTTP/1.1\r\nhost: t\r\ncontent-length: 9\r\n\r\nabc").await;
    assert!(got.starts_with("HTTP/1.1 408"), "{got}");
    // Nor for a body, whose memory is taken before it comes, whether its length is known or not.
    for (framing, byte) in
        [("content-length: 999999", "a"), ("transfer-encoding: chunked", "1\r\na\r\n")]
    {
        let mut c = s.client().await;
        c.send(format!("POST /p HTTP/1.1\r\nhost: t\r\n{framing}\r\n\r\n")).await;
        let (t, ()) = seconds(async {
            for _ in 0..200 {
                c.send(byte).await;
                if tokio::time::timeout(ms(20), c.more()).await.is_ok() {
                    break;
                }
            }
        })
        .await;
        assert!((0.25..1.0).contains(&t) && c.buf.starts_with(b"HTTP/1.1 408"), "{framing} {t}");
    }
    // A body that keeps the pace may take longer than one timeout.
    let mut c = s.client().await;
    c.send("POST /p HTTP/1.1\r\nhost: t\r\ncontent-length: 40000\r\n\r\n").await;
    let (t, ()) = seconds(async {
        for _ in 0..10 {
            tokio::time::sleep(ms(60)).await;
            c.send("a".repeat(4000)).await;
        }
        while !c.buf.starts_with(b"HTTP/1.1 200") {
            c.more().await;
        }
    })
    .await;
    assert!(t > 0.55, "{t}");
    // The idle time starts anew after each response.
    let mut c = s.client().await;
    for _ in 0..4 {
        c.ask(get("/")).await;
        sleep(ms(200)).await;
    }
    assert!(!c.more().await);
}

#[tokio::test]
async fn a_leaving_client_is_noticed() {
    let s = Running::new(Config::default());
    for early in [0, 100, 90_000] {
        for path in ["/wait", "/drip"] {
            s.app.notes.lock().unwrap().clear();
            let mut c = s.client().await;
            c.send(get(path)).await;
            if path == "/wait" {
                s.app.until("waiting").await
            } else {
                drop(c.head().await)
            }
            c.send(vec![b'G'; early]).await;
            sleep(ms(50)).await;
            assert!(!s.app.notes.lock().unwrap().contains(&"gone".into()), "too soon");
            drop(c);
            // A failed write says it too.
            let noticed = || s.app.notes.lock().unwrap().iter().any(|n| n != "waiting");
            let (t, ()) = seconds(async {
                while !noticed() {
                    sleep(ms(5)).await
                }
            })
            .await;
            assert!(t < if early > 65536 { 1.5 } else { 0.2 }, "{path} {early} {t}");
        }
    }
    // An application that doesn't look finishes its work.
    let mut c = s.client().await;
    c.send(get("/slow")).await;
    s.app.until("waiting").await;
    drop(c);
    s.app.until("slow true").await;
}

#[tokio::test]
async fn a_client_that_stops_reading_is_cut_off() {
    let s = Running::new(Config { write_timeout: ms(300), ..Config::default() });
    let mut c = s.client().await;
    c.send(get("/flood")).await;
    c.head().await;
    sleep(ms(1500)).await;
    let notes = s.app.notes.lock().unwrap().clone();
    let count = notes[0].strip_prefix("write failed after ").unwrap().parse::<usize>().unwrap();
    assert!(count * 65536 < 64 * MIB, "{count}");
}

#[tokio::test]
async fn broken_applications() {
    let quiet = Config { log: Arc::new(|_| {}), ..Config::default() };
    let s = Running::new(quiet);
    let mut c = s.client().await;
    for path in ["/panic", "/silent", "/inject"] {
        let r = c.ask(get(path)).await;
        assert_eq!(
            (r.status, r.all("x-request-id").len(), r.all("b").len()),
            (500, 1, 0),
            "{path}"
        );
        assert!(r.text().contains("Internal Server Error"));
    }
    assert_eq!(c.ask(get("/ok")).await.status, 200);
    let got = s.all(get("/torn")).await;
    assert!(got.ends_with("3\r\nxxx\r\n"), "{got}");
}

#[tokio::test]
async fn request_ids_and_correlation() {
    let s = Running::new(Config {
        litellm_correlation: true,
        unversioned_routes: true,
        ..Config::default()
    });
    let mut c = s.client().await;
    let mut seen = HashSet::new();
    for (alias, shown) in [("gpt 4", true), ("é", false), (" a", false), (&"a".repeat(513), false)]
    {
        let r = c.ask(post("/alias", alias)).await;
        let id = r.all("x-request-id")[0];
        assert!(id.len() == 32 && seen.insert(id.to_owned()));
        assert_eq!(r.all("x-litellm-call-id"), [id]);
        assert_eq!(r.all("x-litellm-model-group"), if shown { vec![alias] } else { vec![] });
    }
    let r = c.ask(get("/v1/messages")).await;
    assert_eq!(r.all("request-id"), r.all("x-request-id"));
    assert_eq!(c.ask(get("/models/a%2Fb")).await.text(), "GET /v1/models/a/b - 0:");
}

#[tokio::test]
async fn a_graceful_stop() {
    let s = Running::new(Config::default());
    let (mut idle, mut slow, mut half) = (s.client().await, s.client().await, s.client().await);
    idle.ask(get("/")).await;
    slow.send(get("/slow") + &get("/never")).await;
    half.send("GET /half HT").await;
    s.app.until("waiting").await;
    s.stop.send_replace(Stop::Graceful);
    let (t, more) = seconds(idle.more()).await;
    assert!(!more && t < 0.15, "{t}");
    half.send("TP/1.1\r\nhost: t\r\n\r\n").await;
    let r = half.read().await;
    assert_eq!((r.text(), r.all("connection")), ("GET /half - 0:", vec!["close"]));
    let r = slow.read().await;
    assert_eq!((r.text(), r.all("connection")), ("slow", vec!["close"]));
    assert!(!slow.more().await, "the pipelined request isn't started");
    assert!(tokio::net::TcpStream::connect(s.address).await.is_err());
    let report = s.task.await.unwrap();
    assert_eq!((report.cut, s.app.calls.load(SeqCst)), (0, 3));
}

/// The kernel has accepted these connections, but the server hasn't looked at them yet.
#[tokio::test]
async fn a_stop_answers_what_waits_in_the_queue() {
    use std::io::{Read, Write};
    let s = Running::new(Config::default());
    sleep(ms(20)).await;
    let mut waiting = vec![];
    for i in 0..50 {
        let mut c = std::net::TcpStream::connect(s.address).unwrap();
        c.write_all(get(&format!("/{i}")).as_bytes()).unwrap();
        waiting.push(c);
    }
    s.stop.send_replace(Stop::Graceful);
    assert_eq!(s.task.await.unwrap().cut, 0);
    for (i, mut c) in waiting.into_iter().enumerate() {
        let mut got = String::new();
        c.read_to_string(&mut got).unwrap();
        assert!(got.ends_with(&format!("GET /{i} - 0:")), "{i} {got}");
    }
}

#[tokio::test]
async fn a_port_in_use_is_an_error() {
    let s = Running::new(Config::default());
    let again = gw_http_server::Server::bind(s.address, Config::default());
    assert_eq!(again.err().unwrap().kind(), std::io::ErrorKind::AddrInUse);
}

#[tokio::test]
async fn a_stop_that_runs_out_of_time() {
    let config = || Config {
        graceful_timeout: ms(300),
        settle_timeout: ms(300),
        log: Arc::new(|_| {}),
        ..Config::default()
    };
    let s = Running::new(config());
    let mut clients = vec![];
    for path in ["/wait", "/drip", "/deaf"] {
        let mut c = s.client().await;
        c.send(get(path)).await;
        clients.push(c);
    }
    let mut c = s.client().await;
    c.send(get("/flood")).await;
    c.head().await;
    clients.push(c);
    sleep(ms(200)).await;
    s.stop.send_replace(Stop::Graceful);
    let (t, report) = seconds(s.task).await;
    let report = report.unwrap();
    assert_eq!((report.cut, report.dropped), (4, 1), "only the deaf one is dropped");
    assert!((0.55..1.0).contains(&t), "{t}");
    let mut notes = s.app.notes.lock().unwrap().clone();
    notes.retain(|n| n == "gone");
    assert_eq!(notes.len(), 2);
    // A second request to stop skips the first wait.
    let s = Running::new(Config { graceful_timeout: Duration::from_secs(60), ..config() });
    let mut c = s.client().await;
    c.send(get("/wait")).await;
    s.app.until("waiting").await;
    s.stop.send_replace(Stop::Graceful);
    sleep(ms(50)).await;
    s.stop.send_replace(Stop::Now);
    let (t, report) = seconds(s.task).await;
    assert!(t < 0.2 && report.unwrap().dropped == 0, "{t}");
}

#[tokio::test]
async fn connections_beyond_the_limit_wait() {
    let s = Running::new(Config { max_connections: Some(3), ..Config::default() });
    let mut held = vec![];
    for _ in 0..3 {
        let mut c = s.client().await;
        assert_eq!(c.ask(get("/")).await.status, 200);
        held.push(c);
    }
    let mut late = s.client().await;
    late.send(get("/late")).await;
    assert!(tokio::time::timeout(ms(300), late.more()).await.is_err());
    held.pop();
    assert_eq!(late.read().await.text(), "GET /late - 0:");
}

#[tokio::test]
async fn health() {
    let s = Running::new(Config::default());
    let mut c = s.client().await;
    assert_eq!(c.ask(get("/healthz")).await.text(), r#"{"status":"ok"}"#);
    assert_eq!(c.ask(get("/health/liveness?x")).await.text(), r#""I'm alive!""#);
    assert_eq!(c.ask(get("/health/readiness")).await.status, 200);
    let r = c.ask(post("/health/readiness", "")).await;
    assert_eq!((r.status, r.all("allow")), (405, vec!["GET"]));
    assert_eq!(s.app.calls.load(SeqCst), 0);
}

/// Random damage to valid input must always end in a response or a close, and never in two answers
/// for one request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damaged_input() {
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};
    let config = Config {
        head_timeout: ms(100),
        body_timeout: ms(100),
        keep_alive: ms(100),
        ..Config::default()
    };
    let s = Arc::new(Running::new(config));
    let valid = post("/p", "hello")
        + "POST /c HTTP/1.1\r\nhost: t\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
    let tasks: Vec<_> = (0..16u64)
        .map(|seed| {
            let (s, valid) = (s.clone(), valid.clone().into_bytes());
            tokio::spawn(async move {
                let mut rng = StdRng::seed_from_u64(seed);
                for _ in 0..250 {
                    let mut raw = valid.clone();
                    for _ in 0..rng.random_range(1..4) {
                        if raw.is_empty() {
                            break;
                        }
                        let at = rng.random_range(0..raw.len());
                        match rng.random_range(0..4) {
                            0 => raw[at] = rng.random(),
                            1 => drop(raw.remove(at)),
                            2 => raw.insert(
                                at,
                                *b"\r\n :;0f,\0"[..].get(rng.random_range(0..9)).unwrap(),
                            ),
                            _ => raw.truncate(at.max(1)),
                        }
                    }
                    if raw.is_empty() {
                        continue;
                    }
                    let got = s.all(&raw).await;
                    let answers = got.matches("HTTP/1.1 ").count();
                    assert!(
                        answers <= 3,
                        "{answers} answers to {:?}",
                        String::from_utf8_lossy(&raw)
                    );
                    assert!(!got.contains("HTTP/1.1 500"), "{:?}", String::from_utf8_lossy(&raw));
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(s.client().await.ask(get("/")).await.status, 200);
}
