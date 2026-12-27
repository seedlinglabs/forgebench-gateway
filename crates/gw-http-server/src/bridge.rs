//! Whole requests for the Python gateway, over a private Unix socket. Deleted together with Python.
//!
//! The protocol is plain HTTP/1.1. One header, `x-forgebench-front-client: IP:PORT`, names the
//! real client. Python trusts such headers because only this process can reach the socket, so
//! every one that a client sends is removed.
use crate::framing::{self, Dechunk, End, Length, Step, has_word, head_end};
use crate::routes;
use crate::types::{BodyError, Exchange};
use bytes::{Bytes, BytesMut};
use gw_types::HttpRequest;
use std::fmt;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::{Instant, sleep, timeout};

const INNER: &str = "x-forgebench-front-";
/// Shorter than Uvicorn's keep-alive, so a connection is rarely used while Python closes it.
const POOLED: Duration = Duration::from_secs(2);
const MAX_POOLED: usize = 256;
/// How long a full queue at Python's end may keep a request waiting.
const CONNECT: Duration = Duration::from_secs(5);
const MAX_HEAD: usize = 64 << 10;
const READ: usize = 64 << 10;

/// The way to the Python gateway.
pub struct Bridge {
    socket: PathBuf,
    limit: Option<u64>,
    idle: Mutex<Vec<(UnixStream, Instant)>>,
}

/// Why the socket can't be trusted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Exposed;

impl fmt::Display for Exposed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the Python socket needs a directory of this user with mode 0700")
    }
}

impl std::error::Error for Exposed {}

struct Answer {
    status: u16,
    headers: Vec<(String, String)>,
    length: Length,
    close: bool,
}

enum Upload {
    Whole,
    Unreadable(BodyError),
    /// Python stopped reading. It may have answered before that.
    Stopped,
}

impl Bridge {
    /// `socket` may not exist yet, but its directory must be private: clients' credentials pass
    /// through here. `limit` bounds request bodies. They are passed on in pieces, not stored.
    pub fn new(socket: PathBuf, limit: Option<u64>) -> Result<Self, Exposed> {
        let parent = socket.parent().and_then(|p| p.metadata().ok()).ok_or(Exposed)?;
        let own = rustix::process::geteuid().as_raw();
        if !parent.is_dir() || parent.uid() != own || parent.permissions().mode() & 0o077 != 0 {
            return Err(Exposed);
        }
        Ok(Self { socket, limit, idle: Mutex::default() })
    }

    /// Let Python answer. If the body was read before, it is in `req.body`. Otherwise it still
    /// comes from `exchange`. Nothing is ever sent twice.
    pub async fn forward(&self, req: &HttpRequest, exchange: &mut dyn Exchange) {
        let anthropic = routes::is_messages(exchange.route());
        let (status, message) = match self.pass(req, exchange).await {
            Ok(()) => return,
            Err(Failed::Unreadable(e)) => return crate::refuse_body(exchange, e).await,
            Err(Failed::Unreachable) => (503, "Gateway unavailable"),
            Err(Failed::Lost) => (502, "Gateway connection lost"),
        };
        let mut refusal = routes::refusal(status, message, anthropic);
        if status == 502 {
            // Python may have sent the call to the provider already.
            refusal.headers.push(("x-should-retry".into(), "false".into()));
        }
        let _ = exchange.buffered(status, refusal.headers, refusal.body).await;
    }

    async fn pass(&self, req: &HttpRequest, exchange: &mut dyn Exchange) -> Result<(), Failed> {
        let length = match (req.body.len(), exchange.body_length()) {
            (0, Some(n)) if self.limit.is_some_and(|limit| n > limit) => {
                return Err(Failed::Unreadable(BodyError::TooLarge));
            }
            (0, declared) => declared,
            (n, _) => Some(n as u64),
        };
        let head = request_head(req, length);
        let (mut python, begun) = self.open(&head).await?;
        let mut buf = BytesMut::new();
        let mut whole = false;
        let answer = {
            let (mut r, mut w) = python.split();
            let mut answer = pin!(read_head(&mut r, &mut buf));
            let early = {
                let upload = async {
                    if w.write_all(&head[begun..]).await.is_err() {
                        return Upload::Stopped;
                    }
                    if !req.body.is_empty() {
                        let sent = w.write_all(&req.body).await;
                        return if sent.is_ok() { Upload::Whole } else { Upload::Stopped };
                    }
                    self.upload(&mut w, exchange, length.is_none()).await
                };
                tokio::select! {
                    biased;
                    answer = &mut answer => Some(answer),
                    upload = upload => match upload {
                        Upload::Whole => { whole = true; None }
                        Upload::Unreadable(e) => return Err(Failed::Unreadable(e)),
                        Upload::Stopped => Some(
                            timeout(Duration::from_secs(1), &mut answer).await.unwrap_or(None),
                        ),
                    },
                }
            };
            match early {
                Some(answer) => answer,
                None => tokio::select! {
                    biased;
                    answer = &mut answer => answer,
                    // Python sees its client leave, and decides what that means.
                    () = exchange.gone() => return Ok(()),
                },
            }
        };
        let Some(answer) = answer else { return Err(Failed::Lost) };
        let reusable = whole && !answer.close;
        if relay(&mut python, buf, answer, req.method == "HEAD", exchange).await && reusable {
            self.keep(python);
        }
        Ok(())
    }

    async fn upload(
        &self,
        w: &mut (impl AsyncWriteExt + Unpin),
        exchange: &mut dyn Exchange,
        chunked: bool,
    ) -> Upload {
        let mut total = 0;
        loop {
            let piece = match exchange.next_body().await {
                Ok(piece) => piece.unwrap_or_default(),
                Err(e) => return Upload::Unreadable(e),
            };
            total += piece.len() as u64;
            if self.limit.is_some_and(|limit| total > limit) {
                return Upload::Unreadable(BodyError::TooLarge);
            }
            let last = piece.is_empty();
            let sent = if chunked {
                let size = format!("{:x}\r\n", piece.len());
                w.write_all(&[size.as_bytes(), &piece, b"\r\n"].concat()).await
            } else {
                w.write_all(&piece).await
            };
            match sent {
                Ok(()) if last => return Upload::Whole,
                Ok(()) => {}
                Err(_) => return Upload::Stopped,
            }
        }
    }

    /// A connection that has accepted the first bytes of `head`, and their number.
    async fn open(&self, head: &[u8]) -> Result<(UnixStream, usize), Failed> {
        while let Some(mut stream) = self.pooled() {
            // A refused first write proves that Python has seen nothing.
            if let Ok(n @ 1..) = stream.write(head).await {
                return Ok((stream, n));
            }
        }
        let limit = Instant::now() + CONNECT;
        let mut stream = loop {
            match UnixStream::connect(&self.socket).await {
                Ok(stream) => break stream,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < limit => {
                    sleep(Duration::from_millis(5)).await;
                }
                Err(_) => return Err(Failed::Unreachable),
            }
        };
        let own = rustix::process::geteuid().as_raw();
        if stream.peer_cred().map_or(true, |peer| peer.uid() != own) {
            return Err(Failed::Unreachable);
        }
        match stream.write(head).await {
            Ok(n @ 1..) => Ok((stream, n)),
            _ => Err(Failed::Unreachable),
        }
    }

    fn pooled(&self) -> Option<UnixStream> {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some((stream, since)) = idle.pop() {
            if since.elapsed() > POOLED {
                idle.clear(); // Everything below is older.
                return None;
            }
            // Anything but silence means that the connection is closed or out of step.
            let silent = stream.try_read(&mut [0]);
            if silent.is_err_and(|e| e.kind() == io::ErrorKind::WouldBlock) {
                return Some(stream);
            }
        }
        None
    }

    fn keep(&self, stream: UnixStream) {
        let mut idle = self.idle.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.len() < MAX_POOLED {
            idle.push((stream, Instant::now()));
        }
    }
}

enum Failed {
    Unreadable(BodyError),
    /// Python has seen no byte of the request.
    Unreachable,
    Lost,
}

fn request_head(req: &HttpRequest, length: Option<u64>) -> Vec<u8> {
    const HOP: [&str; 8] = [
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "upgrade",
        "expect",
        "transfer-encoding",
        "content-length",
    ];
    let mut out = Vec::with_capacity(1 << 10);
    out.extend_from_slice(req.method.as_bytes());
    out.push(b' ');
    out.extend_from_slice(req.path.as_bytes());
    if let Some(query) = &req.query {
        out.push(b'?');
        out.extend_from_slice(query.as_bytes());
    }
    out.extend_from_slice(b" HTTP/1.1\r\n");
    for (name, value) in &req.headers {
        let inner = name.get(..INNER.len()).is_some_and(|n| n.eq_ignore_ascii_case(INNER));
        if inner || HOP.iter().any(|hop| name.eq_ignore_ascii_case(hop)) {
            continue;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value);
        out.extend_from_slice(b"\r\n");
    }
    if req.header_values("host").next().is_none() {
        out.extend_from_slice(b"host: gateway\r\n");
    }
    // Python splits at the last colon, so an IPv6 address goes without brackets.
    let (ip, port) = (req.peer.ip().to_canonical(), req.peer.port());
    out.extend_from_slice(format!("{INNER}client: {ip}:{port}\r\n").as_bytes());
    match length {
        None => out.extend_from_slice(b"transfer-encoding: chunked\r\n\r\n"),
        // A request without a body says nothing about one, as when it came.
        Some(0) if req.header_values("content-length").next().is_none() => {
            out.extend_from_slice(b"\r\n");
        }
        Some(n) => out.extend_from_slice(format!("content-length: {n}\r\n\r\n").as_bytes()),
    }
    out
}

/// `None` if Python closes the connection or answers nonsense.
async fn read_head(r: &mut (impl AsyncRead + Unpin), buf: &mut BytesMut) -> Option<Answer> {
    let mut scan = 0;
    loop {
        match head_end(buf, &mut scan, MAX_HEAD) {
            End::At(n) => {
                let head = buf.split_to(n).freeze();
                scan = 0;
                match parse_answer(&head)? {
                    Answer { status: 100..200, .. } => continue,
                    answer => return Some(answer),
                }
            }
            End::More => {}
            End::Bad | End::TooLarge => return None,
        }
        buf.reserve(READ);
        if r.read_buf(buf).await.unwrap_or(0) == 0 {
            return None;
        }
    }
}

fn parse_answer(head: &Bytes) -> Option<Answer> {
    let mut headers = [httparse::EMPTY_HEADER; 256];
    let mut parsed = httparse::Response::new(&mut headers);
    match parsed.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => return None,
    }
    let status = parsed.code.filter(|s| (100..600).contains(s) && *s != 101)?;
    let length = framing::length(parsed.headers.iter().map(|h| (h.name, h.value)))?;
    let latin1 = |v: &[u8]| v.iter().map(|b| char::from(*b)).collect();
    Some(Answer {
        status,
        close: parsed.version != Some(1)
            || parsed
                .headers
                .iter()
                .any(|h| h.name.eq_ignore_ascii_case("connection") && has_word(h.value, "close")),
        length,
        headers: parsed.headers.iter().map(|h| (h.name.to_owned(), latin1(h.value))).collect(),
    })
}

/// Pass the reply on as it arrives. True if it was complete and nothing followed it.
async fn relay(
    python: &mut UnixStream,
    mut buf: BytesMut,
    answer: Answer,
    head_only: bool,
    exchange: &mut dyn Exchange,
) -> bool {
    let known = match answer.length {
        Length::Known(n) => Some(n),
        Length::None | Length::Chunked => None,
    };
    if exchange.relay(answer.status, answer.headers, known).await.is_err() {
        return false;
    }
    let mut chunks = Dechunk::default();
    let mut left = known;
    let mut done = head_only || matches!(answer.status, 204 | 304) || known == Some(0);
    while !done {
        let data = match (&mut left, answer.length) {
            (Some(left), _) => {
                let n = usize::try_from(*left).unwrap_or(usize::MAX).min(buf.len());
                *left -= n as u64;
                done = *left == 0;
                buf.split_to(n).freeze()
            }
            (None, Length::Chunked) => {
                let Some((data, end)) = unchunk(&mut chunks, &mut buf) else { return false };
                done = end;
                data
            }
            _ => buf.split().freeze(),
        };
        if exchange.chunk(&data).await.is_err() {
            return false;
        }
        if done {
            break;
        }
        buf.reserve(READ);
        let n = tokio::select! {
            biased;
            n = python.read_buf(&mut buf) => n.unwrap_or(0),
            () = exchange.gone() => return false,
        };
        if n == 0 {
            // Without a length, the end of the connection is the end of the body.
            if answer.length != Length::None {
                return false;
            }
            done = true;
        }
    }
    let framed = head_only || answer.length != Length::None;
    exchange.end().await.is_ok() && framed && buf.is_empty()
}

/// All body bytes that are here, and whether the body is complete.
fn unchunk(chunks: &mut Dechunk, buf: &mut BytesMut) -> Option<(Bytes, bool)> {
    let mut first = Bytes::new();
    let mut joined = Vec::new();
    loop {
        match chunks.next(buf).ok()? {
            Step::Data(data) if first.is_empty() => first = data,
            Step::Data(data) => {
                if joined.is_empty() {
                    joined.extend_from_slice(&first);
                }
                joined.extend_from_slice(&data);
            }
            step => {
                let data = if joined.is_empty() { first } else { joined.into() };
                return Some((data, step == Step::End));
            }
        }
    }
}
