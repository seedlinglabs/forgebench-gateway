//! A proxy that cuts the connection after every possible byte. The client must never say "not
//! sent" once a byte of the request was accepted, and never take a cut reply for a whole one.

mod common;

use common::{Ca, KEY, client, client_with, cx, outbound, read_request, stream_cx, target};
use gw_http_client::{Client, Proxies, read_all};
use gw_types::{AttemptCx, ErrorKind, GatewayError, Proof, ProviderClient, Sent};
use socket2::SockRef;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;
use tokio_rustls::rustls::server::NoServerSessionStorage;

#[derive(Clone, Copy, Debug, PartialEq)]
enum End {
    Fin,
    Rst,
    /// Close only the direction to the client and keep reading, to learn all it wrote.
    Half,
}

#[derive(Clone, Copy, Debug)]
struct Cut {
    /// Bytes accepted from the client before the cut.
    up: usize,
    /// Bytes given to the client before the cut.
    down: usize,
    end: End,
}

/// Forward between the client and an in-memory server. Returns what the client wrote.
async fn relay(client: TcpStream, server: DuplexStream, cut: Cut) -> (Vec<u8>, usize) {
    let (mut client_r, mut client_w) = client.into_split();
    let (mut server_r, mut server_w) = tokio::io::split(server);
    let (mut seen, mut given) = (Vec::new(), 0);
    let (mut a, mut b) = (vec![0; 4096], vec![0; 4096]);
    let mut open = true;
    while seen.len() < cut.up && given < cut.down {
        let (up, down) = ((cut.up - seen.len()).min(4096), (cut.down - given).min(4096));
        tokio::select! {
            n = client_r.read(&mut a[..up]) => match n {
                Ok(n @ 1..) => {
                    seen.extend_from_slice(&a[..n]);
                    let _ = server_w.write_all(&a[..n]).await;
                }
                _ => return (seen, given), // The client left first.
            },
            n = server_r.read(&mut b[..down]), if open => match n {
                Ok(n @ 1..) => {
                    if client_w.write_all(&b[..n]).await.is_err() {
                        break;
                    }
                    given += n;
                }
                _ => {
                    open = false;
                    let _ = client_w.shutdown().await;
                }
            },
        }
    }
    match cut.end {
        End::Half => {
            let _ = client_w.shutdown().await;
            let _ =
                tokio::time::timeout(Duration::from_secs(5), client_r.read_to_end(&mut seen)).await;
        }
        End::Fin => {}
        End::Rst => {
            let client = client_r.reunite(client_w).unwrap();
            let _ = SockRef::from(&client).set_linger(Some(Duration::ZERO));
        }
    }
    (seen, given)
}

/// Whether a byte of the request itself is in what the client wrote.
#[derive(Clone, Copy, PartialEq)]
enum Wire {
    Plain,
    Tls12,
    Tls13,
    /// TLS 1.3 that resumes earlier sessions, so the handshakes differ in length.
    Resumed,
    /// TLS 1.3 after a CONNECT request.
    Tunnel,
}

fn request_began(wire: Wire, mut seen: &[u8]) -> bool {
    if wire == Wire::Plain {
        return !seen.is_empty();
    }
    if wire == Wire::Tunnel {
        let Some(at) = seen.windows(4).position(|w| w == b"\r\n\r\n") else { return false };
        seen = &seen[at + 4..];
    }
    // In TLS 1.3 the first encrypted record finishes the handshake.
    let mut handshake = usize::from(wire != Wire::Tls12);
    while seen.len() >= 5 {
        if seen[0] == 23 {
            if handshake == 0 {
                return true;
            }
            handshake -= 1;
        }
        let end = 5 + usize::from(u16::from_be_bytes([seen[3], seen[4]]));
        seen = seen.get(end..).unwrap_or(&[]);
    }
    // The first byte of a record header is also a byte that was accepted.
    handshake == 0 && seen.first() == Some(&23)
}

struct Lab {
    listener: TcpListener,
    tls: Option<Arc<ServerConfig>>,
    wire: Wire,
    reply: &'static [u8],
    client: Client,
    url: String,
    body: bytes::Bytes,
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
            Wire::Resumed => Some(ca.server(&["localhost"])),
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
        }
    }

    async fn run(&self, cut: Cut, stream: bool) -> Report {
        let cx = if stream { stream_cx(10.0, 10.0) } else { cx(10.0) };
        let served = Arc::new(Mutex::new(0));
        let network = async {
            let (tcp, _) = self.listener.accept().await.unwrap();
            tcp.set_nodelay(true).unwrap();
            let (near, far) = tokio::io::duplex(1 << 16);
            let server = serve(far, self.tls.clone(), self.wire, self.reply, served.clone());
            let server = tokio::spawn(server);
            let seen = relay(tcp, near, cut).await;
            server.abort();
            seen
        };
        let send = async {
            let mut reply =
                self.client.send(outbound(&self.url, self.body.clone()), &target(KEY), &cx).await?;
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

/// Every handshake then has the same length, give or take a signature byte.
fn no_resumption(config: Arc<ServerConfig>) -> Arc<ServerConfig> {
    let mut config = (*config).clone();
    config.send_tls13_tickets = 0;
    config.session_storage = Arc::new(NoServerSessionStorage {});
    Arc::new(config)
}

async fn serve(
    mut raw: DuplexStream,
    tls: Option<Arc<ServerConfig>>,
    wire: Wire,
    reply: &'static [u8],
    served: Arc<Mutex<usize>>,
) {
    if wire == Wire::Tunnel {
        if read_request(&mut raw).await.is_none() {
            return;
        }
        raw.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
    }
    let mut stream: common::Stream = match tls {
        None => Box::new(raw),
        Some(tls) => match TlsAcceptor::from(tls).accept(raw).await {
            Ok(stream) => Box::new(stream),
            Err(_) => return,
        },
    };
    let mut request = Vec::new();
    while !request.ends_with(BODY.as_bytes()) {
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

const NEVER: usize = usize::MAX;

/// Every offset in both directions, with every kind of cut.
async fn every_offset(
    wire: Wire,
    reply: &'static [u8],
    body: &'static [u8],
    stream: bool,
) -> usize {
    let lab = Lab::new(wire, reply).await;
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

#[tokio::test(flavor = "multi_thread")]
async fn resumed_chunked_stream() {
    every_offset(Wire::Resumed, CHUNKED, b"{\"a\":1}", true).await;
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
