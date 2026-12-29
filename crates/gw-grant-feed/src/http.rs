//! One request of the control plane. Each connection carries one, so there is nothing to confuse.

use crate::feed::Shared;
use crate::grants::{Applied, Refusal, Status};
use crate::wire::read_snapshot;
use bytes::{Buf, Bytes, BytesMut};
use serde::Serialize;
use std::io::{self, BufReader, Read};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, timeout, timeout_at};

pub(crate) trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

const PATH: &str = "/v1/grants";
const MOST_HEAD: usize = 8 << 10;
const PIECE: usize = 64 << 10;

enum Method {
    Get,
    Put,
    Patch,
}

struct Head {
    method: Method,
    /// Of a message.
    state: String,
    length: u64,
    wants_continue: bool,
}

/// What every answer holds.
#[derive(Serialize)]
struct Answer<'a> {
    #[serde(flatten)]
    status: Status,
    #[serde(flatten)]
    applied: Option<Applied>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot_needed: Option<bool>,
}

fn bad(text: &str) -> Refusal {
    Refusal::new(400, "request", text)
}

pub(crate) async fn answer(shared: &Shared, mut stream: Box<dyn Stream>, id: u64) {
    let mut buffer = BytesMut::with_capacity(MOST_HEAD);
    let read = timeout(shared.limits.head, head(shared, &mut stream, &mut buffer)).await;
    let result = match read {
        Err(_) | Ok(Ok(None)) => return,
        Ok(Err(refusal)) => Err(refusal),
        Ok(Ok(Some(head))) => {
            shared.known(id);
            message(shared, &mut stream, buffer, head).await
        }
    };
    let (status, body) = match &result {
        // Whoever has no token learns nothing about this gateway.
        Err(refusal) if refusal.status == 401 => (401, r#"{"error":"token"}"#.to_owned()),
        result => {
            let refusal = result.as_ref().err();
            let answer = Answer {
                status: shared.grants.status(),
                applied: result.as_ref().ok().copied().flatten(),
                error: refusal.map(|r| r.code),
                message: refusal.map(|r| r.text.as_str()),
                snapshot_needed: refusal.map(|r| r.snapshot_needed),
            };
            let body = serde_json::to_string(&answer).unwrap_or_default();
            (refusal.map_or(200, |r| r.status), body)
        }
    };
    let head = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: application/json\r\ncache-control: no-store\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n",
        if status == 200 { "OK" } else { "Refused" },
        body.len()
    );
    let finish = async {
        stream.write_all(head.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.flush().await?;
        stream.shutdown().await?;
        // Closing with unread bytes would be a reset, and the answer could get lost with it.
        let mut left = 4 << 20;
        let mut waste = vec![0; 16 << 10];
        while left > 0 {
            match stream.read(&mut waste).await? {
                0 => break,
                n => left = usize::saturating_sub(left, n),
            }
        }
        io::Result::Ok(())
    };
    let _ = timeout(Duration::from_secs(2), finish).await;
}

/// Read and judge the head. `None` if the peer left. Leaves the start of the body in `buffer`.
async fn head(
    shared: &Shared,
    stream: &mut Box<dyn Stream>,
    buffer: &mut BytesMut,
) -> Result<Option<Head>, Refusal> {
    loop {
        if let Some((length, head)) = parse(shared, buffer)? {
            buffer.advance(length);
            return Ok(Some(head));
        }
        if buffer.len() >= MOST_HEAD {
            return Err(Refusal::new(431, "request", "The head is too long"));
        }
        let room = MOST_HEAD - buffer.len();
        match stream.take(room as u64).read_buf(buffer).await {
            Ok(0) | Err(_) => return Ok(None),
            Ok(_) => {}
        }
    }
}

fn parse(shared: &Shared, buffer: &[u8]) -> Result<Option<(usize, Head)>, Refusal> {
    let mut lines = [httparse::EMPTY_HEADER; 48];
    let mut request = httparse::Request::new(&mut lines);
    let length = match request.parse(buffer) {
        Ok(httparse::Status::Complete(length)) => length,
        Ok(httparse::Status::Partial) => return Ok(None),
        Err(_) => return Err(bad("Invalid HTTP")),
    };
    // More than one is as good as none.
    let only = |name: &str| {
        let mut found = request.headers.iter().filter(|h| h.name.eq_ignore_ascii_case(name));
        match (found.next(), found.next()) {
            (Some(header), None) => std::str::from_utf8(header.value).ok(),
            _ => None,
        }
    };
    let there = |name: &str| request.headers.iter().any(|h| h.name.eq_ignore_ascii_case(name));
    if let Some(token) = &shared.token {
        let given = only("authorization").and_then(|value| value.split_at_checked(7));
        let given = given.filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer "));
        if !given.is_some_and(|(_, given)| token.matches(given)) {
            shared.refuse("a request without the right token");
            return Err(Refusal::new(401, "token", ""));
        }
    }
    if request.path != Some(PATH) {
        return Err(Refusal::new(404, "request", "The only path is /v1/grants"));
    }
    let method = match request.method {
        Some("GET") => Method::Get,
        Some("PUT") => Method::Put,
        Some("PATCH") => Method::Patch,
        _ => return Err(Refusal::new(405, "request", "Use GET, PUT or PATCH")),
    };
    if there("transfer-encoding") {
        return Err(Refusal::new(411, "request", "Send a content-length"));
    }
    if matches!(method, Method::Get) {
        let head = Head { method, state: String::new(), length: 0, wants_continue: false };
        return Ok(Some((length, head)));
    }
    let digits = |text: &&str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let size = only("content-length").filter(digits).and_then(|text| text.parse().ok());
    let size = size.ok_or_else(|| Refusal::new(411, "request", "Send a content-length"))?;
    let Some(state) = only("if-match") else {
        let text = "Name the state from before the grants were read in if-match";
        return Err(Refusal::apart("state", text).with_status(428));
    };
    let head = Head {
        method,
        state: state.trim_matches('"').to_owned(),
        length: size,
        wants_continue: there("expect"),
    };
    Ok(Some((length, head)))
}

async fn message(
    shared: &Shared,
    stream: &mut Box<dyn Stream>,
    buffer: BytesMut,
    head: Head,
) -> Result<Option<Applied>, Refusal> {
    let (most, places) = match head.method {
        Method::Get => return Ok(None),
        Method::Put => (shared.limits.snapshot, &shared.snapshots),
        Method::Patch => (shared.limits.change, &shared.changes),
    };
    if head.length > most {
        return Err(Refusal::new(413, "too_large", "The message is too large"));
    }
    // A change could still be the repeat of the newest one.
    if matches!(head.method, Method::Put) && !shared.grants.expects(&head.state) {
        return Err(crate::grants::Grants::moved());
    }
    let busy = || Refusal::new(503, "busy", "Too many messages at once");
    let _place = places.try_acquire().map_err(|_| busy())?;
    if head.wants_continue {
        let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").await;
        let _ = stream.flush().await;
    }
    let mut body = Body {
        stream,
        buffer,
        left: head.length,
        idle: shared.limits.idle,
        end: Instant::now() + shared.limits.total,
    };
    let applied = match head.method {
        Method::Patch => {
            let mut whole = BytesMut::new();
            while let Some(piece) = body.next().await? {
                whole.extend_from_slice(&piece);
            }
            shared.grants.change(&head.state, &whole)?
        }
        _ => snapshot(shared, &mut body, &head.state).await?,
    };
    // Before the answer: whoever hears that a gateway has its grants may send requests at once.
    shared.tell();
    if applied.applied && matches!(head.method, Method::Put) {
        let status = shared.grants.status();
        let revision = status.revision.unwrap_or_default();
        (shared.log)(&format!("Grant feed: snapshot {revision} with {} keys", status.count));
    }
    Ok(Some(applied))
}

async fn snapshot(shared: &Shared, body: &mut Body<'_>, state: &str) -> Result<Applied, Refusal> {
    let failed = || Refusal::new(500, "failed", "Unable to read the snapshot");
    let (pieces, queue) = mpsc::channel(4);
    let (done, result) = oneshot::channel();
    let (garbage, waste) = std::sync::mpsc::channel::<Box<dyn Send>>();
    let (left, most) = (body.left, shared.grants.most());
    let work = move || {
        lower_priority();
        let pipe = Pipe { queue, piece: Bytes::new(), left };
        let _ = done.send(read_snapshot(BufReader::with_capacity(PIECE, pipe), most));
        // Freeing a million old grants takes a while too.
        drop(waste.recv());
    };
    let thread = std::thread::Builder::new().name("gw-grants-read".into());
    thread.spawn(work).map_err(|_| failed())?;
    while let Some(piece) = body.next().await? {
        if pieces.send(piece).await.is_err() {
            break;
        }
    }
    drop(pieces);
    let snapshot = result.await.map_err(|_| failed())?.map_err(Refusal::invalid)?;
    let (applied, old) = shared.grants.replace(state, snapshot)?;
    let _ = garbage.send(Box::new(old));
    Ok(applied)
}

/// This thread gets what the requests leave. On other systems it would change the whole process.
fn lower_priority() {
    #[cfg(target_os = "linux")]
    let _ = rustix::process::setpriority_process(None, 19);
}

struct Body<'a> {
    stream: &'a mut Box<dyn Stream>,
    buffer: BytesMut,
    left: u64,
    idle: Duration,
    end: Instant,
}

impl Body<'_> {
    /// `None` after exactly the announced length.
    async fn next(&mut self) -> Result<Option<Bytes>, Refusal> {
        if self.left == 0 {
            return Ok(None);
        }
        if self.buffer.is_empty() {
            self.buffer.reserve(PIECE);
            let until = self.end.min(Instant::now() + self.idle);
            match timeout_at(until, self.stream.read_buf(&mut self.buffer)).await {
                Err(_) => return Err(Refusal::new(408, "timeout", "The message took too long")),
                Ok(Ok(0) | Err(_)) => return Err(bad("The message is incomplete")),
                Ok(Ok(_)) => {}
            }
        }
        let size = usize::try_from(self.left).unwrap_or(usize::MAX).min(self.buffer.len());
        self.left -= size as u64;
        Ok(Some(self.buffer.split_to(size).freeze()))
    }
}

/// The body on the thread that parses it. An early end is an error, never the end of the text.
struct Pipe {
    queue: mpsc::Receiver<Bytes>,
    piece: Bytes,
    left: u64,
}

impl Read for Pipe {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            return Ok(0);
        }
        if self.piece.is_empty() {
            self.piece = self.queue.blocking_recv().ok_or(io::ErrorKind::UnexpectedEof)?;
        }
        let size = out.len().min(self.piece.len());
        out[..size].copy_from_slice(&self.piece[..size]);
        self.piece.advance(size);
        self.left -= size as u64;
        Ok(size)
    }
}
