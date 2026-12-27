//! The bridge against a stand-in for Python that shows every byte.
#![allow(missing_docs)]
mod common;
use bytes::Bytes;
use common::*;
use gw_http_server::{Bridge, Config, Exchange, Service};
use gw_types::{BoxFuture, HttpRequest};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{UnixListener, UnixStream};
use tokio::time::sleep;

struct Front {
    bridge: Bridge,
    /// Read the body first, as after a look at the model.
    reads: bool,
}

impl Service for Front {
    fn call<'a>(&'a self, mut req: HttpRequest, out: &'a mut dyn Exchange) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if self.reads {
                req.body = out.read_body(1 << 30).await.unwrap();
            }
            self.bridge.forward(&req, out).await;
        })
    }
}

struct Lab {
    front: Running,
    python: UnixListener,
    socket: PathBuf,
}

fn lab(name: &str, reads: bool, limit: Option<u64>) -> Lab {
    let dir = std::env::temp_dir().join(format!("gw-bridge-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).unwrap();
    let socket = dir.join("python.sock");
    assert!(Bridge::new(socket.clone(), None).is_err(), "others could read the directory");
    std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o700)).unwrap();
    let python = UnixListener::bind(&socket).unwrap();
    let bridge = Bridge::new(socket.clone(), limit).unwrap();
    let app = Arc::new(App::default());
    let config = Config { health_routes: false, ..Config::default() };
    let front = Running::with(config, app, Arc::new(Front { bridge, reads }));
    Lab { front, python, socket }
}

impl Lab {
    async fn accept(&self) -> Client<UnixStream> {
        Client::new(self.python.accept().await.unwrap().0)
    }
}

/// The request head as Python got it, without its last line, which names the client.
async fn seen(p: &mut Client<UnixStream>) -> String {
    let head = p.head_text().await;
    let i = head.find("x-forgebench-front-client: 127.0.0.1:").expect("the client's address");
    let (before, after) = head.split_at(i);
    format!("{before}{}", &after[after.find('\n').unwrap() + 1..])
}

impl Client<UnixStream> {
    async fn head_text(&mut self) -> String {
        loop {
            if let Some(i) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                return String::from_utf8(self.buf.drain(..i + 4).collect()).unwrap();
            }
            assert!(self.more().await);
        }
    }

    async fn expect(&mut self, bytes: &[u8]) {
        while self.buf.len() < bytes.len() {
            assert!(self.more().await);
        }
        assert_eq!(self.buf.drain(..bytes.len()).collect::<Vec<_>>(), bytes);
    }
}

#[tokio::test]
async fn whole_requests_unchanged() {
    for reads in [false, true] {
        let lab = lab(if reads { "read" } else { "whole" }, reads, None);
        let mut c = lab.front.client().await;
        c.send(
            "POST /a%20b?x=%2F&y HTTP/1.1\r\nHost: G.Test\r\nX-MiXed: a\r\nx-dup: 1\r\nx-dup: 2\r\n\
             Connection: keep-alive\r\nX-ForgeBench-Front-Client: 6.6.6.6:1\r\n\
             x-forgebench-front-session: 1\r\nx-forgebench-frontier: kept\r\nx-empty:\r\n\
             content-length: 5\r\nExpect: 100-continue\r\n\r\n",
        )
        .await;
        assert_eq!(c.head().await.status, 100);
        c.send("hello").await;
        let mut p = lab.accept().await;
        assert_eq!(
            seen(&mut p).await,
            "POST /a%20b?x=%2F&y HTTP/1.1\r\nHost: G.Test\r\nX-MiXed: a\r\nx-dup: 1\r\nx-dup: 2\r\n\
             x-forgebench-frontier: kept\r\nx-empty: \r\ncontent-length: 5\r\n\r\n"
        );
        p.expect(b"hello").await;
        p.send(b"HTTP/1.1 201 Created\r\ndate: then\r\nserver: uvicorn\r\nx-two: 1\r\nx-two: 2\r\nx-latin: \xe9\r\nx-request-id: python\r\ncontent-length: 4\r\n\r\ndo").await;
        sleep(Duration::from_millis(20)).await;
        p.send("ne").await;
        while !c.buf.ends_with(b"done") {
            assert!(c.more().await);
        }
        let raw = std::mem::take(&mut c.buf);
        let text: String = raw.iter().map(|b| char::from(*b)).collect();
        let id = text.split("x-request-id: ").nth(1).unwrap().split('\r').next().unwrap();
        assert!(id.len() == 32, "the ID of this process");
        assert_eq!(
            text.replace(id, "ID"),
            "HTTP/1.1 201 Created\r\ndate: then\r\nserver: uvicorn\r\nx-two: 1\r\nx-two: 2\r\nx-latin: \u{e9}\r\nx-request-id: ID\r\ncontent-length: 4\r\n\r\ndone"
        );
        // The same connection serves the next request, chunked both ways.
        c.send("POST /c HTTP/1.1\r\nhost: t\r\ntransfer-encoding: chunked\r\n\r\n3;x\r\nabc\r\n")
            .await;
        if reads {
            c.send("0\r\n\r\n").await;
        }
        let head = seen(&mut p).await;
        if reads {
            assert!(head.ends_with("host: t\r\ncontent-length: 3\r\n\r\n"), "{head}");
            p.expect(b"abc").await;
        } else {
            assert!(head.ends_with("host: t\r\ntransfer-encoding: chunked\r\n\r\n"), "{head}");
            p.expect(b"3\r\nabc\r\n").await;
            c.send("0\r\n\r\n").await;
            p.expect(b"0\r\n\r\n").await;
        }
        p.send(
            "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n",
        )
        .await;
        assert_eq!(c.head().await.all("transfer-encoding"), ["chunked"]);
        for part in ["one", "two"] {
            p.send(format!("3\r\n{part}\r\n")).await;
            let (t, data) = seconds(c.chunk()).await;
            assert!(data == part.as_bytes() && t < 0.2);
        }
        p.send("1\r\na\r\n1\r\nb\r\n0\r\n\r\n").await;
        assert_eq!((c.chunk().await, c.chunk().await), (b"ab".to_vec(), vec![]));
        c.send("HEAD /h HTTP/1.0\r\n\r\n").await;
        assert!(seen(&mut p).await.starts_with("HEAD /h HTTP/1.1\r\nhost: gateway\r\n"));
        p.send("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n").await;
        let rest = c.rest().await;
        assert!(rest.ends_with("content-length: 9\r\nconnection: close\r\n\r\n"), "{rest}");
    }
}

#[tokio::test]
async fn failures_are_told_apart() {
    let lab = lab("failures", false, Some(10));
    // Python closes without an answer: it may have worked, so SDKs must not try again.
    let mut c = lab.front.client().await;
    c.send(post("/v1/messages", "x")).await;
    let mut p = lab.accept().await;
    seen(&mut p).await;
    drop(p);
    let r = c.read().await;
    assert_eq!((r.status, r.all("x-should-retry")), (502, vec!["false"]));
    assert!(r.text().starts_with(r#"{"type":"error","error":{"message":"#), "{}", r.text());
    // Python dies inside an answer: the client sees it break off.
    c.send(get("/")).await;
    let mut p = lab.accept().await;
    seen(&mut p).await;
    p.send("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\nhalf").await;
    drop(p);
    let rest = c.rest().await;
    assert!(rest.ends_with("\r\n\r\nhalf"), "{rest}");
    // Python answers before it has the body, and closes.
    let mut c = lab.front.client().await;
    c.send("POST / HTTP/1.1\r\nhost: t\r\ncontent-length: 9\r\n\r\nabc").await;
    let mut p = lab.accept().await;
    seen(&mut p).await;
    p.send("HTTP/1.1 401 X\r\ncontent-length: 2\r\n\r\nno").await;
    let r = c.read().await;
    assert_eq!((r.status, r.text(), r.all("connection")), (401, "no", vec!["close"]));
    assert!(!p.more().await, "the connection to Python can't be used again");
    // The client leaves: Python sees that too.
    for partial in [false, true] {
        let mut c = lab.front.client().await;
        let raw = post("/", "12345");
        c.send(&raw[..raw.len() - usize::from(partial)]).await;
        let mut p = lab.accept().await;
        seen(&mut p).await;
        drop(c);
        p.buf.clear();
        let (t, ()) = seconds(async { while p.more().await {} }).await;
        assert!(t < 0.2, "{t}");
    }
    // Bodies over the limit and broken ones end here.
    let mut c = lab.front.client().await;
    assert_eq!(c.ask(post("/", "12345678901")).await.status, 413);
    let chunked = "POST / HTTP/1.1\r\nhost: t\r\ntransfer-encoding: chunked\r\n\r\n";
    for (body, status) in [("b\r\n12345678901\r\n", 413), ("zz\r\n", 400)] {
        assert_eq!(lab.front.client().await.ask(format!("{chunked}{body}")).await.status, status);
    }
    // Nobody listens.
    std::fs::remove_file(&lab.socket).unwrap();
    let r = lab.front.client().await.ask(get("/")).await;
    assert_eq!((r.status, r.all("x-should-retry").len()), (503, 0));
}

#[tokio::test]
async fn a_pooled_connection_that_python_closed_is_replaced() {
    let lab = lab("pooled", false, None);
    let mut c = lab.front.client().await;
    for _ in 0..20 {
        c.send(get("/")).await;
        let mut p = lab.accept().await;
        seen(&mut p).await;
        p.send("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
        assert_eq!(c.read().await.status, 200);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_bodies_are_not_stored() {
    let lab = lab("large", false, None);
    let mut c = lab.front.client().await;
    let size = 200 * MIB;
    let sender = tokio::spawn(async move {
        c.send(format!("PUT / HTTP/1.1\r\nhost: t\r\ncontent-length: {size}\r\n\r\n")).await;
        let block = Bytes::from(vec![b'z'; MIB]);
        for _ in 0..size / MIB {
            c.send(&block).await;
        }
        c.read().await.status
    });
    let mut p = lab.accept().await;
    seen(&mut p).await;
    let mut got = p.buf.len();
    let mut most = 0;
    while got < size {
        p.buf.clear();
        assert!(p.more().await);
        got += p.buf.len();
        most = most.max(resident());
    }
    p.send("HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").await;
    assert_eq!(sender.await.unwrap(), 200);
    assert!(most < 60 << 10, "{most} KiB resident");
}

fn resident() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}
