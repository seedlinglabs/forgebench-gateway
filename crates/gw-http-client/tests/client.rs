//! Pools, deadlines, streams, compression, errors and what is written to the wire.

mod common;

use bytes::Bytes;
use common::{
    KEY, OK, Server, Stream, client, client_with, cx, outbound, read_request, stream_cx, target,
};
use flate2::{Compression, write::GzEncoder};
use gw_http_client::{Answer, Client, read_all};
use gw_types::{
    AttemptCx, AuthStyle, ErrorKind, GatewayError, Outbound, Proof, ProviderClient, Sent,
};
use std::io::Write as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::sleep;

async fn call(
    client: &Client,
    url: &str,
    key: &str,
    cx: &AttemptCx,
) -> Result<Bytes, GatewayError> {
    let target = target(key);
    let mut reply = client.send(outbound(url, "{}"), &target, cx).await?;
    read_all(&mut *reply.body, 1 << 20).await
}

async fn write(s: &mut Stream, data: impl AsRef<[u8]>) {
    let _ = s.write_all(data.as_ref()).await;
    let _ = s.flush().await;
}

/// Replies with `reply` once, then waits for the client to leave.
async fn once(reply: impl Into<Vec<u8>>) -> Server {
    let reply = Arc::new(reply.into());
    Server::start(None, move |mut s, _| {
        let reply = reply.clone();
        async move {
            read_request(&mut s).await;
            write(&mut s, &*reply).await;
            let _ = s.read(&mut [0; 1]).await;
        }
    })
    .await
}

fn gzip(text: &[u8]) -> Vec<u8> {
    let mut gz = GzEncoder::new(vec![], Compression::default());
    gz.write_all(text).unwrap();
    gz.finish().unwrap()
}

fn with_length(head: &str, body: &[u8]) -> Vec<u8> {
    [format!("HTTP/1.1 {head}\r\ncontent-length: {}\r\n\r\n", body.len()).as_bytes(), body].concat()
}

#[tokio::test]
async fn connections_are_kept_per_credential() {
    // Each connection remembers the keys it carried.
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let server = Server::start(None, move |mut s, n| {
        let seen = seen.clone();
        async move {
            while let Some((head, _)) = read_request(&mut s).await {
                let key = head.lines().find(|l| l.starts_with("authorization")).unwrap().to_owned();
                seen.lock().unwrap().push((n, key));
                write(&mut s, OK).await;
            }
        }
    })
    .await;
    let client = client("");
    let url = server.url("http", "127.0.0.1");
    for i in 0..12 {
        call(&client, &url, &format!("key-{}", i % 3), &cx(5.0)).await.unwrap();
    }
    assert_eq!((server.accepted(), client.connections()), (3, (0, 3)));
    let log = log.lock().unwrap();
    assert!(log.iter().all(|(n, key)| *key == format!("authorization: Bearer key-{n}")), "{log:?}");
}

#[tokio::test]
async fn only_clean_connections_are_kept() {
    let url = |s: &Server| s.url("http", "127.0.0.1");
    for (reply, kept) in [
        (with_length("200 OK", b"{}"), true),
        (with_length("204 OK", b""), true),
        (with_length("400 Bad", b"{}"), true),
        (with_length("200 OK\r\nconnection: Close", b"{}"), false),
        ([with_length("200 OK", b"{}"), with_length("200 OK", b"evil")].concat(), false),
        (b"HTTP/1.0 200 OK\r\ncontent-length: 2\r\n\r\n{}".to_vec(), false),
    ] {
        let server = once(reply.clone()).await;
        let client = client("");
        let _ = call(&client, &url(&server), KEY, &cx(5.0)).await;
        sleep(Duration::from_millis(5)).await;
        assert_eq!(
            client.connections(),
            (0, usize::from(kept)),
            "{}",
            String::from_utf8_lossy(&reply)
        );
    }

    // The provider closes after each reply without saying so. No request may be lost.
    let served = Arc::new(AtomicUsize::new(0));
    let count = served.clone();
    let server = Server::start(None, move |mut s, _| {
        let count = count.clone();
        async move {
            read_request(&mut s).await;
            count.fetch_add(1, Ordering::SeqCst);
            write(&mut s, OK).await;
        }
    })
    .await;
    let client = client("");
    for _ in 0..30 {
        call(&client, &url(&server), KEY, &cx(5.0)).await.unwrap();
        sleep(Duration::from_millis(3)).await;
    }
    assert_eq!(served.load(Ordering::SeqCst), 30);
}

#[tokio::test]
async fn pool_limits() {
    let server = Server::start(None, |mut s, _| async move {
        while read_request(&mut s).await.is_some() {
            sleep(Duration::from_millis(100)).await;
            write(&mut s, OK).await;
        }
    })
    .await;
    let url = server.url("http", "127.0.0.1");
    let client = client_with("", |o| {
        o.limits.connections = 2;
        o.limits.idle = 1;
        o.limits.connect = Duration::from_millis(150);
        o.limits.keep_alive = Duration::from_millis(200);
    });
    let client = Arc::new(client);
    let mut calls = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (client, url) = (client.clone(), url.clone());
        calls.spawn(async move { call(&client, &url, KEY, &cx(5.0)).await });
    }
    let results = calls.join_all().await;
    let failed: Vec<_> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(failed.len(), 4, "two rounds of two fit into the wait");
    for e in failed {
        assert_eq!((&*e.message, e.sent), ("PoolTimeout: Provider pool timed out", Sent::No));
    }
    assert!(server.accepted() <= 3 && client.connections() == (0, 1));
    // Nobody uses the origin again, and the idle connection still goes away.
    sleep(Duration::from_millis(400)).await;
    assert_eq!(client.connections(), (0, 0));
    client.close();
    let e = call(&client, &url, KEY, &cx(5.0)).await.unwrap_err();
    assert_eq!((&*e.message, e.proof), ("PoolTimeout: Provider pool closed", Proof::Unsent));
}

#[tokio::test]
async fn idle_connections_of_other_credentials_make_room() {
    let server = Server::fixed(None, OK).await;
    let client = client_with("", |o| o.limits.connections = 2);
    for i in 0..6 {
        call(&client, &server.url("http", "127.0.0.1"), &format!("k{i}"), &cx(5.0)).await.unwrap();
        assert!(client.connections().1 <= 2);
    }
}

#[tokio::test]
async fn failed_connections_are_tried_again_and_sent_requests_never() {
    let client = client("");
    let limited = |n| AttemptCx { max_connects: n, ..cx(5.0) };
    for (tries, least) in [(1, 0), (3, 150)] {
        let (start, cx) = (Instant::now(), limited(tries));
        let e = call(&client, "http://127.0.0.1:1/", KEY, &cx).await.unwrap_err();
        assert_eq!((&*e.message, e.sent), ("ConnectError: connection refused", Sent::No));
        assert!(start.elapsed() >= Duration::from_millis(least));
        assert_eq!(cx.evidence.sends(), 0);
    }
    for reply in ["", "HTTP/1.1 200 OK\r\ncontent-le"] {
        let server = Server::start(None, move |mut s, _| async move {
            read_request(&mut s).await;
            write(&mut s, reply).await;
        })
        .await;
        let cx = limited(3);
        let e = call(&client, &server.url("http", "127.0.0.1"), KEY, &cx).await.unwrap_err();
        assert_eq!((e.kind, e.sent, e.proof), (ErrorKind::Transport, Sent::Maybe, Proof::Unknown));
        assert_eq!((server.accepted(), cx.evidence.sends()), (1, 1));
    }
}

#[tokio::test]
async fn deadlines() {
    let client = client("");
    let silent = once("").await;
    let half = once("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{").await;
    let error = once("HTTP/1.1 500 X\r\ncontent-length: 9\r\n\r\n{").await;
    for (server, kind) in [
        (&silent, ErrorKind::Transport),
        (&half, ErrorKind::ReplyRejected),
        (&error, ErrorKind::Transport),
    ] {
        let start = Instant::now();
        let e = call(&client, &server.url("http", "127.0.0.1"), KEY, &cx(0.1)).await.unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!((e.kind, &*e.message, e.sent), (kind, "TimeoutError", Sent::Maybe));
    }
    let expired = cx(0.0);
    let e = call(&client, &silent.url("http", "127.0.0.1"), KEY, &expired).await.unwrap_err();
    assert_eq!((&*e.message, e.proof), ("TimeoutError", Proof::Unsent));

    // The first chunk has the deadline. Later ones have the idle limit, however long it takes,
    // and the time the client needs doesn't count.
    let server = Server::start(None, |mut s, _| async move {
        read_request(&mut s).await;
        write(&mut s, "HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n").await;
        for i in 0..6 {
            write(&mut s, format!("1\r\n{i}\r\n")).await;
            sleep(Duration::from_millis(100)).await;
        }
        sleep(Duration::from_secs(5)).await;
    })
    .await;
    let (target, cx) = (target(KEY), stream_cx(0.3, 0.25));
    let mut reply =
        client.send(outbound(&server.url("http", "127.0.0.1"), "{}"), &target, &cx).await.unwrap();
    let mut got = vec![];
    let e = loop {
        match reply.body.next().await {
            Ok(Some(chunk)) => got.extend_from_slice(&chunk),
            Ok(None) => panic!("ended"),
            Err(e) => break e,
        }
        if got.len() == 1 {
            sleep(Duration::from_millis(350)).await;
        }
    };
    assert_eq!(
        (&got[..], &*e.message),
        (&b"012345"[..], "ReadTimeout: Provider stream idle timeout")
    );
    assert_eq!(reply.body.next().await.unwrap_err(), e, "a broken body never ends");
    assert_eq!(client.connections().0, 0);
}

#[tokio::test]
async fn compressed_replies() {
    let client = client("");
    let packed = gzip(b"{\"b\":2}");
    let gz = "200 OK\r\ncontent-encoding: gzip";
    let zeros = gzip(&vec![b' '; 3 << 20]);
    for (reply, want) in [
        (with_length(gz, &packed), Ok("{\"b\":2}")),
        (with_length(gz, b""), Ok("")),
        (with_length(gz, b"{}"), Err("DecodingError: Invalid gzip header")),
        (
            with_length(gz, &packed[..packed.len() - 1]),
            Err("DecodingError: Compressed body ended early"),
        ),
        (
            with_length("200 OK\r\ncontent-encoding: br", b"x"),
            Err("DecodingError: Unsupported content encoding"),
        ),
        (with_length(gz, &zeros), Err("Provider reply too large")),
    ] {
        let server = once(reply).await;
        let got = call(&client, &server.url("http", "127.0.0.1"), KEY, &cx(5.0)).await;
        match (got, want) {
            (Ok(got), Ok(want)) => assert_eq!(got, want),
            (Err(e), Err(want)) => {
                assert_eq!((&*e.message, e.kind), (want, ErrorKind::ReplyRejected))
            }
            (got, want) => panic!("{got:?} {want:?}"),
        }
    }

    // Each event of a compressed stream arrives when it was flushed, not at the end.
    let (tell, mut told) = tokio::sync::mpsc::channel::<()>(1);
    let told = Arc::new(tokio::sync::Mutex::new(async move || told.recv().await));
    let server = Server::start(None, move |mut s, _| {
        let told = told.clone();
        async move {
            read_request(&mut s).await;
            write(&mut s, "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\n\r\n").await;
            let mut gz = GzEncoder::new(vec![], Compression::default());
            for i in 0..5 {
                gz.write_all(format!("data: {i}\n\n").as_bytes()).unwrap();
                gz.flush().unwrap();
                write(&mut s, std::mem::take(gz.get_mut())).await;
                (told.lock().await)().await;
            }
            write(&mut s, gz.finish().unwrap()).await;
        }
    })
    .await;
    let (target, cx) = (target(KEY), stream_cx(5.0, 5.0));
    let mut reply =
        client.send(outbound(&server.url("http", "127.0.0.1"), "{}"), &target, &cx).await.unwrap();
    for i in 0..5 {
        assert_eq!(reply.body.next().await.unwrap().unwrap(), format!("data: {i}\n\n"));
        tell.send(()).await.unwrap();
    }
    assert_eq!(reply.body.next().await.unwrap(), None);
}

#[tokio::test]
async fn a_slow_reader_slows_the_provider() {
    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let server = Server::start(None, move |mut s, _| {
        let count = count.clone();
        async move {
            read_request(&mut s).await;
            write(&mut s, "HTTP/1.1 200 OK\r\n\r\n").await;
            let block = vec![b'x'; 64 << 10];
            while s.write_all(&block).await.is_ok() {
                count.fetch_add(block.len(), Ordering::SeqCst);
            }
            count.store(usize::MAX, Ordering::SeqCst);
        }
    })
    .await;
    let client = client("");
    let (target, cx) = (target(KEY), stream_cx(5.0, 5.0));
    let mut reply =
        client.send(outbound(&server.url("http", "127.0.0.1"), "{}"), &target, &cx).await.unwrap();
    assert!(reply.body.next().await.unwrap().is_some());
    sleep(Duration::from_millis(300)).await;
    let stalled = sent.load(Ordering::SeqCst);
    sleep(Duration::from_millis(200)).await;
    assert_eq!(sent.load(Ordering::SeqCst), stalled);
    assert!(stalled < 32 << 20, "{stalled}");
    // Leaving closes the connection at once.
    reply.body.close().await;
    assert!(reply.body.next().await.is_err());
    sleep(Duration::from_millis(50)).await;
    assert_eq!((sent.load(Ordering::SeqCst), client.connections()), (usize::MAX, (0, 0)));
}

#[tokio::test]
async fn answers_before_the_upload_ends() {
    let body = "x".repeat(20 << 20);
    let client = client("");
    let (target, send_cx) = (target(KEY), cx(5.0));
    // A refusal ends the upload, although the provider reads no further.
    let server = Server::start(None, |mut s, _| async move {
        let _ = s.read(&mut [0; 1000]).await;
        write(&mut s, with_length("413 Too Large", br#"{"error":{"message":"too big"}}"#)).await;
        sleep(Duration::from_secs(5)).await;
    })
    .await;
    let start = Instant::now();
    let out = outbound(&server.url("http", "127.0.0.1"), body.clone());
    let e = client.send(out, &target, &send_cx).await.unwrap_err();
    assert_eq!((e.status, &*e.message, e.proof), (Some(413), "too big", Proof::Unknown));
    assert!(start.elapsed() < Duration::from_secs(2) && client.connections() == (0, 0));

    // Interim answers and an early 2xx don't.
    let server = Server::start(None, |mut s, _| async move {
        let mut head = [0; 1000];
        s.read_exact(&mut head).await.unwrap();
        write(&mut s, "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Hints\r\na: b\r\n\r\nHTTP/1.1 200 OK\r\n\r\n").await;
        let (mut n, mut buf) = (1000, vec![0; 1 << 16]);
        while n < 20 << 20 {
            n += s.read(&mut buf).await.unwrap();
        }
        write(&mut s, "done").await;
    })
    .await;
    let out = outbound(&server.url("http", "127.0.0.1"), body);
    let mut reply = client.send(out, &target, &send_cx).await.unwrap();
    assert_eq!(read_all(&mut *reply.body, 100).await.unwrap(), "done");
}

#[tokio::test]
async fn provider_errors_are_masked_and_bounded() {
    let client = client("");
    let echo = format!(
        r#"{{"error":{{"message":"bad {KEY} and extra-secret","type":"auth","code":"{KEY}"}}}}"#
    );
    let gz = "500 X\r\ncontent-encoding: gzip";
    for (reply, status, message) in [
        (with_length("401 No", echo.as_bytes()), 401, "bad *** and ***"),
        (with_length(gz, &gzip(echo.as_bytes())), 500, "bad *** and ***"),
        (with_length(gz, &gzip(&vec![0; 1 << 24])), 500, "Provider error body omitted"),
        (with_length("500 X", &vec![b'x'; 65537]), 500, "Provider error body omitted"),
        (
            with_length("302 Go\r\nlocation: http://127.0.0.1:1/", b"moved"),
            502,
            "provider answered HTTP 302: moved",
        ),
        (with_length("500 X", KEY.repeat(1000).as_bytes()), 500, &"*".repeat(2000)),
    ] {
        let server = once(reply).await;
        let cx = AttemptCx { secrets: vec![gw_types::Secret::new("extra-secret")], ..cx(5.0) };
        let e = call(&client, &server.url("http", "127.0.0.1"), KEY, &cx).await.unwrap_err();
        assert_eq!((e.kind, e.status, &*e.message), (ErrorKind::Provider, Some(status), message));
        assert_eq!((e.sent, e.proof), (Sent::Maybe, Proof::Unknown));
        assert!(!format!("{e:?}").contains(KEY));
    }
    // The explanation is cut off. A stream still reports the status, as in Python.
    let server = Server::start(None, |mut s, _| async move {
        read_request(&mut s).await;
        write(&mut s, "HTTP/1.1 503 X\r\nretry-after: 9\r\ncontent-length: 100\r\n\r\nhalf a key")
            .await;
    })
    .await;
    let url = server.url("http", "127.0.0.1");
    let e = call(&client, &url, KEY, &cx(5.0)).await.unwrap_err();
    assert_eq!((e.kind, e.status), (ErrorKind::Transport, None));
    let e = call(&client, &url, KEY, &stream_cx(5.0, 1.0)).await.unwrap_err();
    assert_eq!((e.status, &*e.message, e.retry_after.as_deref()), (Some(503), "", Some("9")));
}

#[tokio::test]
async fn the_exact_request() {
    let log = Arc::new(Mutex::new(vec![]));
    let seen = log.clone();
    let server = Server::start(None, move |mut s, _| {
        let seen = seen.clone();
        async move {
            while let Some(request) = read_request(&mut s).await {
                seen.lock().unwrap().push(request);
                write(&mut s, OK).await;
            }
        }
    })
    .await;
    let client = client("");
    let url = server.url("http", "localhost");
    let port = server.address.port();
    for (auth, line) in [
        (AuthStyle::Bearer, "authorization: Bearer k"),
        (AuthStyle::DeepgramToken, "authorization: Token k"),
        (AuthStyle::XApiKey, "x-api-key: k"),
        (AuthStyle::ApiKey, "api-key: k"),
        (AuthStyle::GoogApiKey, "x-goog-api-key: k"),
        (AuthStyle::XiApiKey, "xi-api-key: k"),
    ] {
        let out = Outbound { auth, ..outbound(&url, "{\"é\":1}") };
        client.send(out, &target("k"), &cx(5.0)).await.unwrap();
        let (head, body) = log.lock().unwrap().pop().unwrap();
        let want = format!(
            "POST /v1/x HTTP/1.1\r\nhost: localhost:{port}\r\naccept: */*\r\naccept-encoding: gzip, deflate\r\n\
             user-agent: forgebench-gateway/{}\r\ncontent-type: application/json\r\n{line}\r\ncontent-length: 8\r\n\r\n",
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!((head, body), (want, "{\"é\":1}".into()));
    }
    let own = Outbound {
        headers: vec![("user-agent", "x/1".into()), ("accept", "a/b".into())],
        ..outbound(&url, "")
    };
    client.send(own, &target("k"), &cx(5.0)).await.unwrap();
    let head = log.lock().unwrap().pop().unwrap().0;
    assert!(
        head.contains("user-agent: x/1\r\naccept: a/b\r\n") && head.matches("accept:").count() == 1
    );

    let served = server.accepted();
    let bad: [(&'static str, &str); 7] = [
        ("x-api-key", "k"),
        ("Host", "h"),
        ("content-length", "1"),
        ("a b", "c"),
        ("", "c"),
        ("a", "b\r\nc: d"),
        ("content-type", " x"),
    ];
    for (name, value) in bad {
        let out = Outbound { headers: vec![(name, value.into())], ..outbound(&url, "") };
        let e = client.send(out, &target("k"), &cx(5.0)).await.unwrap_err();
        assert_eq!((e.sent, e.proof), (Sent::No, Proof::Unsent), "{name}");
    }
    for key in ["", "secret\r\nx: y", "secret "] {
        let e = client.send(outbound(&url, ""), &target(key), &cx(5.0)).await.unwrap_err();
        assert!(e.sent == Sent::No && !e.message.contains("secret"));
    }
    assert_eq!(server.accepted(), served);
}

/// A second send in one attempt can't erase the first one.
#[tokio::test]
async fn an_earlier_send_is_not_forgotten() {
    let server = Server::fixed(None, OK).await;
    let (client, cx) = (client(""), cx(5.0));
    call(&client, &server.url("http", "127.0.0.1"), KEY, &cx).await.unwrap();
    let e = call(&client, "http://127.0.0.1:1/", KEY, &cx).await.unwrap_err();
    assert_eq!((e.sent, e.proof), (Sent::Maybe, Proof::Unknown));
}

#[tokio::test]
async fn pinned_origins_are_bounded() {
    let ca = common::Ca::new("pins");
    let names: Vec<String> = (0..5).map(|i| format!("c{i}.test")).collect();
    let names: Vec<&str> = names.iter().map(|n| &**n).collect();
    let server = Server::fixed(Some(ca.server(&names)), OK).await;
    let client = client_with(&ca.pem, |o| {
        o.limits.pinned_origins = 2;
        o.limits.connect = Duration::from_millis(300);
    });
    let (target, cx) = (target(KEY), cx(5.0));
    let ip = "127.0.0.1".parse().unwrap();
    let send = |i: usize| {
        let out = outbound(&server.url("https", names[i]), "{}");
        let (client, target, cx) = (&client, &target, &cx);
        async move { client.send_pinned(&out, target, cx, ip).await }
    };
    for i in 0..5 {
        read_all(&mut *send(i).await.unwrap().body, 100).await.unwrap();
        assert!(client.connections().1 <= 2);
    }
    // Two unread replies hold both places. The next origin waits, then gets one.
    let (first, _second) = (send(0).await.unwrap(), send(1).await.unwrap());
    assert_eq!(send(2).await.unwrap_err().message, "PoolTimeout: Provider pool timed out");
    let (third, ()) = tokio::join!(send(2), async {
        sleep(Duration::from_millis(50)).await;
        drop(first);
    });
    assert_eq!(third.unwrap().head.status, 200);
}

/// A caller with its own masking gets the refusal as the provider wrote it, and the masked error.
#[tokio::test]
async fn a_refusal_with_its_original_text() {
    let body = format!("{{\"error\":{{\"message\":\"no {KEY}\"}}}}");
    let head = format!("HTTP/1.1 429 X\r\nX-Echo: {KEY}\r\nretry-after: 7\r\n");
    let server = once(format!("{head}content-length: {}\r\n\r\n{body}", body.len())).await;
    let (client, url) = (client(""), server.url("http", "127.0.0.1"));
    let answer = client.answer(&outbound(&url, "{}"), &target(KEY), &cx(5.0)).await.unwrap();
    assert!(!format!("{answer:?}").contains(KEY));
    let Answer::Refused(refusal) = answer else { panic!("not a refusal") };
    assert_eq!((refusal.head.status, refusal.head.header("x-echo")), (429, Some(KEY)));
    assert_eq!(refusal.body, body);
    assert_eq!((refusal.error.status, &*refusal.error.message), (Some(429), "no ***"));

    let server = once(common::OK).await;
    let url = server.url("http", "127.0.0.1");
    let answer = client.answer(&outbound(&url, "{}"), &target(KEY), &cx(5.0)).await.unwrap();
    assert!(matches!(answer, Answer::Reply(reply) if reply.head.status == 200));
}
