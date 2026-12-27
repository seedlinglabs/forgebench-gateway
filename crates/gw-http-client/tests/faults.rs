//! A proxy that cuts the connection after every possible byte. The client must never say "not
//! sent" once a byte of the request was accepted, and never take a cut reply for a whole one.

mod common;

use common::cut::{Cut, End, NEVER, Wire, no_resumption, relay, request_began};
use common::{Ca, KEY, client, client_with, cx, outbound, read_request, stream_cx, target};
use gw_http_client::{Client, Method, ObjectRequest, Proxies, read_all};
use gw_types::{AttemptCx, ErrorKind, GatewayError, Proof, ProviderClient, Sent};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

struct Lab {
    listener: TcpListener,
    tls: Option<Arc<ServerConfig>>,
    wire: Wire,
    reply: &'static [u8],
    client: Client,
    url: String,
    body: bytes::Bytes,
    /// Sends through `Client::object` instead.
    object: Option<Method>,
}

struct Report {
    result: Result<Vec<u8>, GatewayError>,
    cx: AttemptCx,
    began: bool,
    /// Decrypted request bytes that reached the server.
    served: usize,
    seen: usize,
    given: usize,
}

const BODY: &str = r#"{"messages":[{"role":"user","content":"hello"}]}"#;

impl Lab {
    async fn new(wire: Wire, reply: &'static [u8]) -> Self {
        let ca = Ca::new("fault");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let tls = match wire {
            Wire::Plain => None,
            Wire::Tls12 => Some(no_resumption(ca.tls12(&["localhost"]))),
            Wire::Tls13 | Wire::Tunnel => Some(no_resumption(ca.server(&["localhost"]))),
            Wire::Tickets => Some(ca.server(&["localhost"])),
        };
        let client = client_with(&ca.pem, |o| {
            if wire == Wire::Tunnel {
                let vars = [("HTTPS_PROXY".to_owned(), format!("http://127.0.0.1:{port}"))];
                o.proxies = Proxies::from_env(vars).unwrap();
            }
        });
        let scheme = if tls.is_some() { "https" } else { "http" };
        let host = if tls.is_some() { "localhost" } else { "127.0.0.1" };
        Self {
            listener,
            tls,
            wire,
            reply,
            client,
            url: format!("{scheme}://{host}:{port}/v1/x"),
            body: BODY.into(),
            object: None,
        }
    }

    async fn run(&self, cut: Cut, stream: bool) -> Report {
        let cx = if stream { stream_cx(10.0, 10.0) } else { cx(10.0) };
        let served = Arc::new(Mutex::new(0));
        let network = async {
            let (tcp, _) = self.listener.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            let (near, far) = tokio::io::duplex(1 << 16);
            // A request without a body ends with its head.
            let last = if self.body.is_empty() { "\r\n\r\n" } else { BODY };
            let server = serve(far, self.tls.clone(), self.wire, self.reply, last, served.clone());
            let server = tokio::spawn(server);
            let seen = relay(tcp, near, cut).await;
            server.abort();
            seen
        };
        let send = async {
            let (out, target) = (outbound(&self.url, self.body.clone()), target(KEY));
            let mut reply = match self.object {
                None => self.client.send(out, &target, &cx).await?,
                Some(method) => {
                    let half = self.body.len() / 2;
                    let request = ObjectRequest {
                        method,
                        url: out.url,
                        headers: out.headers,
                        auth: out.auth,
                        body: vec![self.body.slice(..half), self.body.slice(half..)],
                        max_reply: 100,
                        direct: false,
                    };
                    self.client.object(request, &target, &cx).await?
                }
            };
            read_all(&mut *reply.body, 1 << 20).await.map(|b| b.to_vec())
        };
        let (result, (seen, given)) = tokio::join!(send, network);
        // A kept connection would swallow the next case.
        assert_eq!(self.client.connections().0, 0, "{cut:?}");
        let served = *served.lock().unwrap();
        Report {
            result,
            cx,
            began: request_began(self.wire, &seen),
            served,
            seen: seen.len(),
            given,
        }
    }
}

async fn serve(
    mut raw: DuplexStream,
    tls: Option<Arc<ServerConfig>>,
    wire: Wire,
    reply: &'static [u8],
    last: &'static str,
    served: Arc<Mutex<usize>>,
) {
    if wire == Wire::Tunnel {
        if read_request(&mut raw).await.is_none() {
            return;
        }
        let _ = raw.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
    }
    let mut stream: common::Stream = match tls {
        None => Box::new(raw),
        Some(tls) => match TlsAcceptor::from(tls).accept(raw).await {
            Ok(stream) => Box::new(stream),
            Err(_) => return,
        },
    };
    let mut request = Vec::new();
    while !request.ends_with(last.as_bytes()) {
        let mut byte = [0; 512];
        match stream.read(&mut byte).await {
            Ok(n @ 1..) => request.extend_from_slice(&byte[..n]),
            _ => return,
        }
        *served.lock().unwrap() = request.len();
    }
    let _ = stream.write_all(reply).await;
    let _ = stream.shutdown().await; // Sends the TLS close.
}

fn check(cut: Cut, r: &Report, body: &[u8]) {
    let what =
        || format!("{cut:?} seen {} given {} served {} {:?}", r.seen, r.given, r.served, r.result);
    let sent = r.cx.sent() == Sent::Maybe;
    assert!(sent || !(r.began || r.served > 0), "FALSE PROOF: {}", what());
    if cut.end == End::Half {
        // Everything the client wrote was seen, so the claim must be exact.
        assert_eq!(sent, r.began, "{}", what());
    }
    match &r.result {
        Ok(got) => assert!(sent && got == body, "{}", what()),
        Err(e) => {
            assert_eq!(e.sent, r.cx.sent(), "{}", what());
            assert_eq!(e.proof == Proof::Unsent, !sent, "{}", what());
            assert!(
                matches!(e.kind, ErrorKind::Transport | ErrorKind::ReplyRejected),
                "{}",
                what()
            );
        }
    }
}

/// Every offset in both directions, with every kind of cut.
async fn every_offset(
    wire: Wire,
    reply: &'static [u8],
    body: &'static [u8],
    stream: bool,
) -> usize {
    every_offset_of(Lab::new(wire, reply).await, body, stream).await
}

async fn every_offset_of(lab: Lab, body: &'static [u8], stream: bool) -> usize {
    let wire = lab.wire;
    // The first handshake teaches the client which key exchange to offer, so later ones are
    // shorter. Signatures vary by a few bytes.
    let (mut up, mut down) = (0, 0);
    for i in 0..20 {
        let whole = lab.run(Cut { up: NEVER, down: NEVER, end: End::Fin }, stream).await;
        assert_eq!(whole.result.as_ref().unwrap(), body);
        if i > 0 {
            (up, down) = (up.max(whole.seen), down.max(whole.given));
        }
    }
    let (mut unsent, mut maybe, mut complete) = (0, 0, 0);
    let mut count = |cut: Cut, r: &Report| {
        check(cut, r, body);
        *(if r.cx.sent() == Sent::No { &mut unsent } else { &mut maybe }) += 1;
        complete += usize::from(r.result.is_ok());
    };
    for end in [End::Fin, End::Rst] {
        for up in 0..=up {
            let cut = Cut { up, down: NEVER, end };
            count(cut, &lab.run(cut, stream).await);
        }
    }
    for end in [End::Fin, End::Rst, End::Half] {
        for down in 0..=down {
            let cut = Cut { up: NEVER, down, end };
            count(cut, &lab.run(cut, stream).await);
        }
    }
    println!("{up} up, {down} down: {unsent} not sent, {maybe} maybe, {complete} complete");
    assert!(maybe > 0 && (wire == Wire::Plain || unsent > 1000));
    complete
}

const LENGTH: &[u8] = b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\n{\"a\":1}";
const CHUNKED: &[u8] =
    b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n3\r\n{\"a\r\n4;x\r\n\":1}\r\n0\r\n\r\n";
const UNTIL_CLOSE: &[u8] = b"HTTP/1.1 200 OK\r\n\r\n{\"a\":1}";

#[tokio::test(flavor = "multi_thread")]
async fn plain_length() {
    every_offset(Wire::Plain, LENGTH, b"{\"a\":1}", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_chunked_stream() {
    every_offset(Wire::Plain, CHUNKED, b"{\"a\":1}", true).await;
}

/// The same promises for requests about stored objects.
#[tokio::test(flavor = "multi_thread")]
async fn plain_get_and_multipart_post() {
    for (object, body) in [(Method::Get, ""), (Method::Post, BODY)] {
        let mut lab = Lab::new(Wire::Plain, CHUNKED).await;
        (lab.object, lab.body) = (Some(object), body.into());
        every_offset_of(lab, b"{\"a\":1}", true).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn tls13_delete() {
    let mut lab = Lab::new(Wire::Tls13, LENGTH).await;
    (lab.object, lab.body) = (Some(Method::Delete), "".into());
    every_offset_of(lab, b"{\"a\":1}", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ticketed_chunked_stream() {
    every_offset(Wire::Tickets, CHUNKED, b"{\"a\":1}", true).await;
}

/// Without a length, only the TLS close tells a whole reply from a cut one.
#[tokio::test(flavor = "multi_thread")]
async fn tls13_until_close() {
    let complete = every_offset(Wire::Tls13, UNTIL_CLOSE, b"{\"a\":1}", false).await;
    // Only the last offsets, where the TLS close had arrived. Signatures vary by a few bytes.
    assert!((1..=20).contains(&complete), "{complete}");
}

#[tokio::test(flavor = "multi_thread")]
async fn tls12_length() {
    every_offset(Wire::Tls12, LENGTH, b"{\"a\":1}", false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn tunnel_length() {
    every_offset(Wire::Tunnel, LENGTH, b"{\"a\":1}", false).await;
}

/// The provider refuses, and the connection breaks at every byte of that refusal. A byte of the
/// request has left, so the hold stays, whatever else is known. The status is reported if the
/// refusal is whole, and for a stream or a stored object as soon as its head has arrived. An
/// explanation that is too long isn't awaited at all.
#[tokio::test(flavor = "multi_thread")]
async fn resets_inside_an_error_reply() {
    const REFUSED: &[u8] = b"HTTP/1.1 500 No\r\ncontent-length: 25\r\nconnection: close\r\n\r\n{\"error\":{\"message\":\"m\"}}";
    const LONG: &[u8] = b"HTTP/1.1 500 No\r\ncontent-length: 70000\r\n\r\nxxxxxxxxxx";
    for wire in [Wire::Plain, Wire::Tls13] {
        for (reply, stream, object) in [
            (REFUSED, false, None),
            (REFUSED, true, None),
            (REFUSED, false, Some(Method::Post)),
            (LONG, false, None),
        ] {
            let mut lab = Lab::new(wire, reply).await;
            lab.object = object;
            let head = reply.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let early = stream || object.is_some() || reply == LONG;
            let needed = if early { head } else { reply.len() };
            lab.run(Cut { up: NEVER, down: NEVER, end: End::Fin }, stream).await;
            let whole = lab.run(Cut { up: NEVER, down: NEVER, end: End::Fin }, stream).await;
            assert_eq!(whole.result.unwrap_err().status, Some(500));
            let (mut known, mut lost) = (0, 0);
            for end in [End::Rst, End::Fin, End::Half] {
                for down in 1..=whole.given + 4 {
                    let cut = Cut { up: NEVER, down, end };
                    let r = lab.run(cut, stream).await;
                    let e = r.result.unwrap_err();
                    let what = format!("{cut:?} stream {stream} {object:?} {e:?}");
                    assert!(
                        r.cx.sent() == Sent::Maybe || !(r.began || r.served > 0),
                        "FALSE PROOF: {what}"
                    );
                    let sent = r.cx.sent() == Sent::Maybe;
                    assert_eq!((e.sent, e.proof == Proof::Unsent), (r.cx.sent(), !sent), "{what}");
                    let status = (e.kind == ErrorKind::Provider).then_some(500);
                    assert_eq!(e.status, status, "{what}");
                    if wire == Wire::Plain {
                        // A reset may overtake nothing: what arrived before it still counts.
                        assert_eq!(status.is_some(), down >= needed, "{what}");
                    }
                    *(if status.is_some() { &mut known } else { &mut lost }) += 1;
                }
            }
            println!("refusals: status known {known}, not known {lost}");
            assert!(known > 0 && lost > 0);
        }
    }
}

/// Uploads that don't fit into the socket buffers, cut while the client is still writing. Small
/// requests can't show a mark that is set too late, because the kernel takes them whole.
#[tokio::test(flavor = "multi_thread")]
async fn cut_during_a_large_upload() {
    for wire in [Wire::Plain, Wire::Tls12, Wire::Tls13, Wire::Tunnel] {
        let mut lab = Lab::new(wire, LENGTH).await;
        lab.body = vec![b'x'; 16 << 20].into();
        let mut maybe = 0;
        for end in [End::Fin, End::Rst] {
            // Past any handshake, then all over the body.
            for up in
                (1..400).chain((400..6000).step_by(97)).chain((6000..12 << 20).step_by(900_001))
            {
                let cut = Cut { up, down: NEVER, end };
                let r = lab.run(cut, false).await;
                check(cut, &r, b"");
                assert!(r.result.is_err(), "{cut:?}");
                maybe += usize::from(r.began);
            }
        }
        println!("large: {maybe} cuts inside the request");
        assert!(maybe >= 26);
    }
}

/// Drop the send after every number of polls. What the server saw decides what is true. Every
/// case has its own server, because bytes of an earlier one can still be on their way.
#[tokio::test]
async fn cancelled_at_every_poll() {
    let ca = Ca::new("cancel");
    let body = bytes::Bytes::from(vec![b'x'; 16 << 20]);
    for tls in [None, Some(ca.server(&["localhost"]))] {
        let scheme = if tls.is_some() { "https" } else { "http" };
        let client = client(&ca.pem);
        let (mut before, mut after) = (0, 0);
        for polls in (0..40).cycle().take(400) {
            let seen = Arc::new(AtomicUsize::new(0));
            let total = seen.clone();
            let server = common::Server::start(tls.clone(), move |mut s, _| {
                let total = total.clone();
                async move {
                    let mut buf = [0; 4096];
                    while let Ok(n @ 1..) = s.read(&mut buf).await {
                        total.fetch_add(n, Ordering::SeqCst);
                    }
                }
            })
            .await;
            let (cx, target) = (cx(5.0), target(KEY));
            let mut send =
                client.send(outbound(&server.url(scheme, "localhost"), body.clone()), &target, &cx);
            for _ in 0..polls {
                let once = std::future::poll_fn(|c| Poll::Ready(send.as_mut().poll(c).is_ready()));
                assert!(!once.await);
                tokio::time::sleep(Duration::from_micros(200)).await;
                if seen.load(Ordering::SeqCst) > 0 {
                    break;
                }
            }
            drop(send);
            tokio::time::sleep(Duration::from_millis(10)).await;
            let arrived = seen.load(Ordering::SeqCst) > 0;
            assert!(cx.sent() == Sent::Maybe || !arrived, "FALSE PROOF after {polls} polls");
            *(if arrived { &mut after } else { &mut before }) += 1;
            assert_eq!(client.connections(), (0, 0));
        }
        println!("cancelled: {before} before and {after} after a byte arrived");
        assert!(before > 0 && after > 0);
    }
}
