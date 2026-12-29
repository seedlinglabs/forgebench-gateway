//! `Client::object`: GET, DELETE and POST in parts, limits, streams and refusals.

mod common;

use bytes::Bytes;
use common::{KEY, OK, Server, client, client_with, cx, read_request, stream_cx, target};
use flate2::{Compression, write::GzEncoder};
use gw_http_client::{Client, Method, ObjectRequest, Proxies, read_all};
use gw_types::{AttemptCx, AuthStyle, ErrorKind, GatewayError, Proof, Sent};
use std::io::Write as _;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

fn ask(method: Method, url: &str) -> ObjectRequest {
    ObjectRequest {
        method,
        url: url.into(),
        headers: vec![("accept-encoding", "identity".into())],
        auth: AuthStyle::Bearer,
        body: vec![],
        max_reply: 1 << 20,
        direct: false,
    }
}

async fn whole(
    client: &Client,
    request: ObjectRequest,
    cx: &AttemptCx,
) -> Result<Bytes, GatewayError> {
    let mut reply = client.object(request, &target(KEY), cx).await?;
    read_all(&mut *reply.body, usize::MAX).await
}

#[tokio::test]
async fn the_exact_requests() {
    let log = Arc::new(Mutex::new(vec![]));
    let seen = log.clone();
    let server = Server::start(None, move |mut s, _| {
        let seen = seen.clone();
        async move {
            while let Some(request) = read_request(&mut s).await {
                seen.lock().unwrap().push(request);
                s.write_all(OK).await.unwrap();
            }
        }
    })
    .await;
    let client = client_with("", |o| o.user_agent = Some("x/1".into()));
    let url = server.url("http", "127.0.0.1");
    let mut upload = ask(Method::Post, &url);
    upload.headers.push(("content-type", "multipart/form-data; boundary=b".into()));
    upload.body = ["--b\r\n\r\n", "", "file", "\r\n--b--\r\n"].map(Bytes::from).into();
    let mut range = ask(Method::Get, &url);
    range.headers.push(("range", "bytes=0-3".into()));
    let requests = [
        (ask(Method::Get, &url), "GET", "", ""),
        (ask(Method::Delete, &url), "DELETE", "", ""),
        (range, "GET", "range: bytes=0-3\r\n", ""),
        // A cancel has no body and still says so.
        (ask(Method::Post, &url), "POST", "", "content-length: 0\r\n"),
        (
            upload,
            "POST",
            "content-type: multipart/form-data; boundary=b\r\n",
            "content-length: 20\r\n",
        ),
    ];
    for (request, method, header, length) in requests {
        let body = request.body.concat();
        whole(&client, request, &cx(5.0)).await.unwrap();
        let got = log.lock().unwrap().pop().unwrap();
        let want = format!(
            "{method} /v1/x HTTP/1.1\r\nhost: {}\r\naccept: */*\r\nuser-agent: x/1\r\n\
             accept-encoding: identity\r\n{header}authorization: Bearer {KEY}\r\n{length}\r\n",
            server.address
        );
        assert_eq!(got, (want, body));
    }
    assert_eq!((server.accepted(), client.connections()), (1, (0, 1)), "one kept connection");
}

#[tokio::test]
async fn refused_before_sending() {
    let server = Server::fixed(None, OK).await;
    let (client, url) = (client(""), server.url("http", "127.0.0.1"));
    let mut cases = vec![ask(Method::Get, "https://u:p@h/x"), ask(Method::Get, "https://h/a b")];
    for method in [Method::Get, Method::Delete] {
        cases.push(ObjectRequest { body: vec!["x".into()], ..ask(method, &url) });
    }
    for (name, value) in [("api-key", "k"), ("authorization", "k"), ("content-length", "1")] {
        cases.push(ObjectRequest { headers: vec![(name, value.into())], ..ask(Method::Get, &url) });
    }
    cases
        .push(ObjectRequest { headers: vec![("a", "b\r\nc: d".into())], ..ask(Method::Get, &url) });
    for request in cases {
        assert!(!format!("{request:?}").contains("http"));
        let e = whole(&client, request, &cx(5.0)).await.unwrap_err();
        assert_eq!((e.sent, e.proof), (Sent::No, Proof::Unsent), "{e:?}");
    }
    assert_eq!(server.accepted(), 0);
}

#[tokio::test]
async fn replies_are_bounded() {
    let mut gz = GzEncoder::new(vec![], Compression::default());
    gz.write_all(&vec![b' '; 1 << 20]).unwrap();
    let gz = gz.finish().unwrap();
    let packed = [
        format!("HTTP/1.1 200 X\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\n\r\n", gz.len())
            .as_bytes(),
        &gz,
    ]
    .concat();
    let chunked =
        b"HTTP/1.1 200 X\r\ntransfer-encoding: chunked\r\n\r\n4\r\nabcd\r\n3\r\nefg\r\n0\r\n\r\n";
    for (reply, max, fits) in [
        (OK.to_vec(), 7, true),
        (OK.to_vec(), 6, false),
        (chunked.to_vec(), 7, true),
        (chunked.to_vec(), 6, false),
        (packed.clone(), 1 << 20, true),
        (packed, (1 << 20) - 1, false),
        // It says how long it will be, so nothing is read.
        (b"HTTP/1.1 200 X\r\ncontent-length: 999999999999\r\n\r\n".to_vec(), 100, false),
    ] {
        let server = Server::fixed(None, reply.leak()).await;
        let client = client("");
        let request =
            ObjectRequest { max_reply: max, ..ask(Method::Get, &server.url("http", "127.0.0.1")) };
        match whole(&client, request, &cx(5.0)).await {
            Ok(_) => assert!(fits),
            Err(e) => {
                assert!(!fits, "{e:?}");
                assert_eq!((e.kind, e.proof), (ErrorKind::ReplyRejected, Proof::Unknown));
                assert_eq!(client.connections().0, 0);
            }
        }
    }
}

/// A download of 64 MiB takes longer than the deadline of its start, in small pieces.
#[tokio::test]
async fn downloads_are_streamed() {
    let server = Server::start(None, |mut s, _| async move {
        read_request(&mut s).await;
        let block = vec![b'x'; 1 << 20];
        s.write_all(b"HTTP/1.1 200 X\r\ncontent-length: 67108864\r\n\r\n").await.unwrap();
        for i in 0..64 {
            if i % 16 == 0 {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            s.write_all(&block).await.unwrap();
        }
    })
    .await;
    let (client, target, cx) = (client(""), target(KEY), stream_cx(0.4, 1.0));
    let request =
        ObjectRequest { max_reply: 64 << 20, ..ask(Method::Get, &server.url("http", "127.0.0.1")) };
    let mut reply = client.object(request, &target, &cx).await.unwrap();
    let (mut n, mut largest) = (0, 0);
    while let Some(chunk) = reply.body.next().await.unwrap() {
        (n, largest) = (n + chunk.len(), largest.max(chunk.len()));
    }
    assert!(n == 64 << 20 && largest <= 64 << 10, "{n} {largest}");
}

/// A 404 proves that a file is gone, also if the explanation is lost. The text stays masked.
#[tokio::test]
async fn refusals_keep_their_status() {
    let url = |s: &Server| s.url("http", "127.0.0.1");
    let server = Server::start(None, |mut s, _| async move {
        read_request(&mut s).await;
        s.write_all(b"HTTP/1.1 404 X\r\ncontent-length: 50\r\n\r\n{").await.unwrap();
    })
    .await;
    let e = whole(&client(""), ask(Method::Delete, &url(&server)), &cx(5.0)).await.unwrap_err();
    assert_eq!((e.kind, e.status, e.proof), (ErrorKind::Provider, Some(404), Proof::Unknown));
    let text = format!(r#"{{"error":{{"message":"no {KEY}","code":"missing"}}}}"#);
    let reply = format!("HTTP/1.1 401 X\r\ncontent-length: {}\r\n\r\n{text}", text.len());
    let server = Server::fixed(None, reply.leak().as_bytes()).await;
    let e = whole(&client(""), ask(Method::Get, &url(&server)), &cx(5.0)).await.unwrap_err();
    assert_eq!((e.status, &*e.message, e.code.as_deref()), (Some(401), "no ***", Some("missing")));
    let moved = b"HTTP/1.1 302 X\r\nlocation: http://127.0.0.1:1/\r\ncontent-length: 0\r\n\r\n";
    let server = Server::fixed(None, moved).await;
    let e = whole(&client(""), ask(Method::Get, &url(&server)), &cx(5.0)).await.unwrap_err();
    assert_eq!((e.status, server.accepted()), (Some(502), 1));
}

/// A GET could be repeated safely, but only the caller may decide that.
#[tokio::test]
async fn nothing_is_repeated_after_the_first_byte() {
    let server = Server::start(None, |mut s, _| async move {
        read_request(&mut s).await;
    })
    .await;
    for method in [Method::Get, Method::Delete, Method::Post] {
        let before = server.accepted();
        let cx = AttemptCx { max_connects: 3, ..cx(5.0) };
        let request = ask(method, &server.url("http", "127.0.0.1"));
        let e = whole(&client(""), request, &cx).await.unwrap_err();
        assert_eq!((e.sent, e.proof), (Sent::Maybe, Proof::Unknown));
        assert_eq!((server.accepted() - before, cx.evidence.sends()), (1, 1));
    }
}

#[tokio::test]
async fn direct_requests_ignore_the_proxy() {
    let server = Server::fixed(None, OK).await;
    let vars = [("ALL_PROXY".to_owned(), "http://127.0.0.1:1".to_owned())];
    let client = client_with("", |o| o.proxies = Proxies::from_env(vars).unwrap());
    let url = server.url("http", "127.0.0.1");
    let e = whole(&client, ask(Method::Get, &url), &cx(5.0)).await.unwrap_err();
    assert_eq!(e.sent, Sent::No);
    let direct = ObjectRequest { direct: true, ..ask(Method::Get, &url) };
    assert!(whole(&client, direct, &cx(5.0)).await.is_ok());
}
