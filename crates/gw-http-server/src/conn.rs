//! One client connection: read a head, let the application answer, repeat.
use crate::config::Config;
use crate::framing::{Dechunk, End, Length, Step, head_end};
use crate::head::{self, Delimited, Head, Refused, Response};
use crate::io::Io;
use crate::routes::{self, Health, Local};
use crate::types::{BodyError, Exchange, Service};
use bytes::{Buf, Bytes, BytesMut};
use gw_types::{BoxFuture, Gone, ResponseWriter};
use socket2::{SockRef, TcpKeepalive};
use std::future::poll_fn;
use std::io::IoSlice;
use std::net::SocketAddr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until, timeout};

/// Bytes read ahead while a request is being served, to notice when the client leaves.
const MAX_EARLY: usize = 64 << 10;
const HEAD_READ: usize = 4 << 10;
const BODY_READ: usize = 64 << 10;
/// How long a stop waits for a request head that has begun to arrive.
const LATE_HEAD: Duration = Duration::from_secs(2);
/// How long a stop keeps an idle connection open for a request that is already on its way.
const LAST_CALL: Duration = Duration::from_millis(50);
const LINGER: Duration = Duration::from_secs(2);

/// How far a graceful stop has come.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Phase {
    Run,
    /// Finish what is here.
    Drain,
    /// `gone` resolves, so that requests settle and end.
    Cut,
    /// Drop what is left.
    Kill,
}

/// Shared by all connections of a server.
pub(crate) struct Core {
    pub config: Config,
    pub phase: watch::Sender<Phase>,
    pub ready: AtomicBool,
}

impl Core {
    pub(crate) fn new(config: Config) -> Arc<Self> {
        let phase = watch::Sender::new(Phase::Run);
        Arc::new(Self { config, phase, ready: AtomicBool::new(true) })
    }

    fn health(&self) -> Health {
        match (*self.phase.borrow(), self.ready.load(Ordering::Relaxed)) {
            (Phase::Run, true) => Health::Healthy,
            (Phase::Run, false) => Health::Starting,
            _ => Health::Stopping,
        }
    }
}

struct Conn {
    core: Arc<Core>,
    io: Io,
    buf: BytesMut,
    phase: watch::Receiver<Phase>,
    peer: SocketAddr,
}

/// Resolves in phase `at` or later.
async fn reached(phase: &mut watch::Receiver<Phase>, at: Phase) {
    let _ = phase.wait_for(|p| *p >= at).await;
}

/// Serve a connection to its end.
pub(crate) async fn serve(
    core: Arc<Core>,
    service: Arc<dyn Service>,
    stream: TcpStream,
    peer: SocketAddr,
) {
    let _ = stream.set_nodelay(true);
    // A client whose path died can't say that it left. After 20 s of silence its kernel is asked
    // every 10 s, and three missing answers end the connection.
    let ask = TcpKeepalive::new().with_time(Duration::from_secs(20));
    let ask = ask.with_interval(Duration::from_secs(10)).with_retries(3);
    let _ = SockRef::from(&stream).set_tcp_keepalive(&ask);
    let mut phase = core.phase.subscribe();
    let mut kill = phase.clone();
    let io = match core.config.tls.clone() {
        None => Io::Tcp(stream),
        Some(tls) => {
            let shake = tokio_rustls::TlsAcceptor::from(tls).accept(stream);
            tokio::select! {
                done = timeout(core.config.head_timeout, shake) => match done {
                    Ok(Ok(stream)) => Io::Tls(Box::new(stream)),
                    _ => return,
                },
                () = reached(&mut phase, Phase::Cut) => return,
            }
        }
    };
    let mut conn = Conn { core, io, buf: BytesMut::new(), phase, peer };
    tokio::select! {
        biased;
        () = conn.run(&*service) => {}
        () = reached(&mut kill, Phase::Kill) => {}
    }
}

enum Next {
    Request(Box<Head>),
    Refuse(Refused),
    End,
}

/// What happens to the connection after a response.
#[derive(PartialEq, Eq)]
enum After {
    Keep,
    Close,
    /// Close, but the client may still be sending.
    Linger,
    /// The response is broken, and only a reset can say so.
    Reset,
}

impl Conn {
    async fn run(&mut self, service: &dyn Service) {
        loop {
            let after = match self.next_head().await {
                Next::Request(head) => self.exchange(*head, service).await,
                Next::Refuse((status, message)) => {
                    self.refuse(status, message).await;
                    After::Linger
                }
                Next::End => After::Close,
            };
            match after {
                After::Keep => {}
                After::Reset => return self.io.reset_on_close(),
                // Unread bytes would turn the close into a reset and lose the response.
                After::Close if self.buf.is_empty() => return self.io.shutdown().await,
                After::Close | After::Linger => return self.linger().await,
            }
        }
    }

    async fn next_head(&mut self) -> Next {
        let config = &self.core.config;
        let mut scan = 0;
        let mut began: Option<Instant> = None;
        let mut limit = Instant::now() + config.keep_alive;
        let mut stopping = false;
        loop {
            // Blank lines before a request are tolerated, as RFC 9112 asks.
            while scan == 0 && self.buf.starts_with(b"\r\n") {
                self.buf.advance(2);
            }
            let found = if *self.buf == *b"\r" {
                End::More
            } else {
                head_end(&self.buf, &mut scan, config.max_head)
            };
            match found {
                End::At(n) => {
                    let head = self.buf.split_to(n).freeze();
                    let parsed = head::parse(
                        &head,
                        self.peer,
                        config.max_headers,
                        config.unversioned_routes,
                    );
                    return match parsed {
                        Ok(head) => Next::Request(Box::new(head)),
                        Err(refused) => Next::Refuse(refused),
                    };
                }
                End::Bad => return Next::Refuse((400, "Invalid HTTP request")),
                End::TooLarge => return Next::Refuse((431, "Request headers too large")),
                End::More => {}
            }
            let idle = self.buf.is_empty() && began.is_none();
            if idle {
                self.buf = BytesMut::new();
            }
            let n = tokio::select! {
                biased;
                n = self.io.fill(&mut self.buf, HEAD_READ) => n,
                () = reached(&mut self.phase, Phase::Drain), if !stopping => {
                    stopping = true;
                    if idle {
                        // A request may be on its way, or not yet seen by the event loop.
                        limit = Instant::now() + LAST_CALL;
                        continue;
                    }
                    limit = limit.min(Instant::now() + LATE_HEAD);
                    continue;
                }
                () = sleep_until(limit) => {
                    return if idle { Next::End } else { Next::Refuse((408, "Request timed out")) };
                }
            };
            if n == 0 {
                return Next::End;
            }
            if began.is_none() {
                let now = Instant::now();
                began = Some(now);
                limit = now + if stopping { LATE_HEAD } else { config.head_timeout };
            }
        }
    }

    async fn exchange(&mut self, head: Head, service: &dyn Service) -> After {
        let Head { req, route, length, http10, close, expects } = head;
        let body = match length {
            Length::None | Length::Known(0) => Body::Done,
            Length::Known(n) => Body::Known(n),
            Length::Chunked => Body::Chunked(Dechunk::default()),
        };
        let local = if self.core.config.health_routes {
            routes::health(&req.method, &route, self.core.health())
        } else {
            None
        };
        let mut turn = Turn {
            id: new_id(),
            declared: match length {
                Length::None => Some(0),
                Length::Known(n) => Some(n),
                Length::Chunked => None,
            },
            head_only: req.method == "HEAD",
            alias: None,
            route,
            body,
            http10,
            close,
            expects,
            out: Out::Idle,
            torn: false,
            left: false,
            waited: Duration::ZERO,
            arrived: 0,
            conn: self,
        };
        if let Some(local) = local {
            turn.local(local).await;
            return turn.after();
        }
        let whole = {
            let mut call = pin!(async { service.call(req, &mut turn).await });
            // A bug in one request must not become a silent hang-up.
            poll_fn(|cx| match catch_unwind(AssertUnwindSafe(|| call.as_mut().poll(cx))) {
                Ok(poll) => poll.map(|()| true),
                Err(_) => std::task::Poll::Ready(false),
            })
            .await
        };
        if turn.out == Out::Idle && !turn.left && !turn.torn {
            let why = if whole { "gave no response" } else { "panicked" };
            (turn.conn.core.config.log)(&format!("request {} {why}", turn.id));
            let anthropic = routes::is_messages(&turn.route);
            turn.local(routes::refusal(500, "Internal Server Error", anthropic)).await;
        }
        turn.after()
    }

    /// Answer something that isn't a request.
    async fn refuse(&mut self, status: u16, message: &str) {
        let mut turn = Turn {
            id: new_id(),
            declared: None,
            head_only: false,
            alias: None,
            route: String::new(),
            body: Body::Done,
            http10: false,
            close: true,
            expects: false,
            out: Out::Idle,
            torn: false,
            left: false,
            waited: Duration::ZERO,
            arrived: 0,
            conn: self,
        };
        turn.local(routes::refusal(status, message, false)).await;
    }

    /// Close only once the client has had time to read the answer.
    async fn linger(&mut self) {
        self.io.shutdown().await;
        let limit = Instant::now() + LINGER;
        let mut budget = 256usize << 20;
        loop {
            self.buf.clear();
            let n = tokio::select! {
                n = self.io.fill(&mut self.buf, BODY_READ) => n,
                () = sleep_until(limit) => 0,
            };
            budget = budget.saturating_sub(n);
            if n == 0 || budget == 0 {
                return;
            }
        }
    }
}

fn new_id() -> String {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    rand::random::<[u8; 16]>()
        .iter()
        .flat_map(|b| [HEX[usize::from(b >> 4)], HEX[usize::from(b & 15)]])
        .map(char::from)
        .collect()
}

enum Body {
    Known(u64),
    Chunked(Dechunk),
    Done,
    /// It can't be read to its end.
    Broken(BodyError),
}

#[derive(PartialEq, Eq)]
enum Out {
    Idle,
    /// This many body bytes are still due.
    Length(u64),
    Chunked,
    Close,
    /// The response has no body, whatever the application writes.
    Empty,
    Done,
}

/// One request and its response on a connection.
struct Turn<'c> {
    conn: &'c mut Conn,
    id: String,
    route: String,
    declared: Option<u64>,
    alias: Option<String>,
    head_only: bool,
    http10: bool,
    close: bool,
    /// The client waits for `100 Continue`.
    expects: bool,
    body: Body,
    out: Out,
    /// A write began and didn't finish, so nothing sensible can follow.
    torn: bool,
    left: bool,
    /// How long the body has kept us waiting, and how much of it came.
    waited: Duration,
    arrived: u64,
}

impl Turn<'_> {
    fn after(self) -> After {
        let unread = self.unread();
        if self.torn || self.out != Out::Done {
            return if self.http10 { After::Reset } else { After::Close };
        }
        if unread {
            return After::Linger;
        }
        if let Body::Known(n) = self.body {
            self.conn
                .buf
                .advance(usize::try_from(n).unwrap_or(usize::MAX).min(self.conn.buf.len()));
        }
        if self.close || self.left { After::Close } else { After::Keep }
    }

    /// Whether body bytes may still arrive that nobody will read.
    fn unread(&self) -> bool {
        match self.body {
            Body::Done => false,
            Body::Known(n) => n > self.conn.buf.len() as u64,
            Body::Chunked(_) | Body::Broken(_) => true,
        }
    }

    async fn send(&mut self, parts: &[&[u8]]) -> Result<(), Gone> {
        if self.torn {
            return Err(Gone);
        }
        // If the caller drops this future half way, the response stays torn.
        self.torn = true;
        let limit = self.conn.core.config.write_timeout;
        let Conn { io, phase, .. } = &mut *self.conn;
        let mut slices = [IoSlice::new(&[]); 4];
        let mut count = 0;
        for part in parts.iter().filter(|p| !p.is_empty()) {
            slices[count] = IoSlice::new(part);
            count += 1;
        }
        let mut slices = &mut slices[..count];
        loop {
            let whole = slices.is_empty();
            let step =
                async { if whole { io.flush().await.map(|()| 0) } else { io.write(slices).await } };
            let done = tokio::select! {
                biased;
                done = timeout(limit, step) => done,
                () = reached(phase, Phase::Cut) => return Err(Gone),
            };
            match done {
                Ok(Ok(_)) if whole => break,
                Ok(Ok(n @ 1..)) => IoSlice::advance_slices(&mut slices, n),
                _ => return Err(Gone),
            }
        }
        self.torn = false;
        Ok(())
    }

    async fn open(
        &mut self,
        status: u16,
        headers: &[(String, String)],
        length: Option<u64>,
        relayed: bool,
        body: &[u8],
    ) -> Result<(), Gone> {
        if self.out != Out::Idle {
            self.torn = true;
            return Err(Gone);
        }
        let asked = |(n, v): &(String, String)| {
            n.eq_ignore_ascii_case("connection") && v.eq_ignore_ascii_case("close")
        };
        let stopping = *self.conn.phase.borrow() >= Phase::Drain;
        self.close |= stopping || self.unread() || headers.iter().any(asked);
        let bare = matches!(status, 204 | 304);
        let delimited = match length {
            _ if bare => Delimited::None,
            Some(n) => Delimited::Length(n),
            None if self.http10 => Delimited::Close,
            None => Delimited::Chunked,
        };
        let response = Response {
            status,
            headers,
            body: delimited,
            close: self.close,
            relayed,
            id: &self.id,
            route: &self.route,
            litellm: self.conn.core.config.litellm_correlation,
            alias: self.alias.as_deref(),
        };
        let Ok(head) = response.encode() else {
            (self.conn.core.config.log)(&format!(
                "request {} has an invalid response head",
                self.id
            ));
            let local = routes::refusal(500, "Internal Server Error", false);
            Box::pin(self.local(local)).await;
            return Err(Gone);
        };
        self.out = match delimited {
            _ if bare || self.head_only => Out::Empty,
            Delimited::Length(n) => Out::Length(n),
            Delimited::Chunked => Out::Chunked,
            Delimited::Close | Delimited::None => Out::Close,
        };
        let body = if self.out == Out::Empty { &[] } else { body };
        self.send(&[&head, body]).await
    }

    async fn whole(
        &mut self,
        status: u16,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(), Gone> {
        self.open(status, headers, Some(body.len() as u64), false, body).await?;
        self.out = Out::Done;
        Ok(())
    }

    async fn local(&mut self, local: Local) {
        let _ = self.whole(local.status, &local.headers, &local.body).await;
    }

    /// Wait for more of the body.
    async fn fill(&mut self, want: usize) -> Result<(), BodyError> {
        if std::mem::take(&mut self.expects) && self.conn.buf.is_empty() {
            self.send(&[b"HTTP/1.1 100 Continue\r\n\r\n"]).await.map_err(|Gone| BodyError::Gone)?;
        }
        let config = &self.conn.core.config;
        let mut limit = config.body_timeout;
        if config.body_rate > 0 {
            let earned = self.arrived as f64 / f64::from(config.body_rate);
            let all = limit.saturating_add(Duration::from_secs_f64(earned));
            limit = limit.min(all.saturating_sub(self.waited));
        }
        let began = Instant::now();
        let Conn { io, buf, phase, .. } = &mut *self.conn;
        let filled = tokio::select! {
            biased;
            n = timeout(limit, io.fill(buf, want)) => n,
            () = reached(phase, Phase::Cut) => Ok(0),
        };
        self.waited += began.elapsed();
        let error = match filled {
            Ok(n @ 1..) => {
                self.arrived += n as u64;
                return Ok(());
            }
            Ok(0) => {
                self.left = true;
                BodyError::Gone
            }
            Err(_) => BodyError::Timeout,
        };
        self.body = Body::Broken(error);
        Err(error)
    }

    async fn piece(&mut self) -> Result<Option<Bytes>, BodyError> {
        loop {
            let buf = &mut self.conn.buf;
            match &mut self.body {
                Body::Done => return Ok(None),
                Body::Broken(error) => return Err(*error),
                Body::Known(left) => {
                    if !buf.is_empty() {
                        let n = usize::try_from(*left).unwrap_or(usize::MAX).min(buf.len());
                        *left -= n as u64;
                        if *left == 0 {
                            self.body = Body::Done;
                        }
                        return Ok(Some(buf.split_to(n).freeze()));
                    }
                }
                Body::Chunked(chunks) => match chunks.next(buf) {
                    Ok(Step::Data(data)) => return Ok(Some(data)),
                    Ok(Step::More) => {}
                    Ok(Step::End) => {
                        self.body = Body::Done;
                        return Ok(None);
                    }
                    Err(_) => self.body = Body::Broken(BodyError::Malformed),
                },
            }
            if !matches!(self.body, Body::Broken(_)) {
                self.fill(BODY_READ).await?;
            }
        }
    }

    async fn read_all(&mut self, limit: u64) -> Result<Bytes, BodyError> {
        if let Body::Known(n) = self.body {
            if n > limit {
                return Err(BodyError::TooLarge);
            }
            let n = usize::try_from(n).map_err(|_| BodyError::TooLarge)?;
            // Memory is only used as bytes arrive.
            self.conn.buf.reserve(n.saturating_sub(self.conn.buf.len()));
            while self.conn.buf.len() < n {
                self.fill(BODY_READ).await?;
            }
            self.body = Body::Done;
            let whole = self.conn.buf.split_to(n).freeze();
            if self.conn.buf.is_empty() {
                // The rest of its allocation would keep the body in memory while the reply streams.
                self.conn.buf = BytesMut::new();
            }
            return Ok(whole);
        }
        let mut whole = BytesMut::new();
        while let Some(data) = self.piece().await? {
            if (whole.len() + data.len()) as u64 > limit {
                self.body = Body::Broken(BodyError::TooLarge);
                return Err(BodyError::TooLarge);
            }
            whole.extend_from_slice(&data);
        }
        Ok(whole.freeze())
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), Gone> {
        if data.is_empty() {
            return Ok(());
        }
        match &mut self.out {
            Out::Chunked => {
                let size = format!("{:x}\r\n", data.len());
                self.send(&[size.as_bytes(), data, b"\r\n"]).await
            }
            Out::Length(left) if *left >= data.len() as u64 => {
                *left -= data.len() as u64;
                self.send(&[data]).await
            }
            Out::Close => self.send(&[data]).await,
            Out::Empty => Ok(()),
            Out::Length(_) | Out::Idle | Out::Done => {
                self.torn = true;
                Err(Gone)
            }
        }
    }

    async fn finish(&mut self) -> Result<(), Gone> {
        match self.out {
            Out::Chunked => self.send(&[b"0\r\n\r\n"]).await?,
            Out::Length(0) | Out::Close | Out::Empty | Out::Done => {}
            Out::Length(_) | Out::Idle => {
                self.torn = true;
                return Err(Gone);
            }
        }
        self.out = Out::Done;
        Ok(())
    }

    async fn wait_gone(&mut self) {
        while !self.left {
            let Conn { io, buf, phase, .. } = &mut *self.conn;
            let full = buf.len() >= MAX_EARLY;
            let watch = async {
                if full {
                    let left = io.hung_up().await;
                    if !left {
                        sleep(Duration::from_millis(500)).await;
                    }
                    left
                } else {
                    io.fill(buf, 1 << 10).await == 0
                }
            };
            tokio::select! {
                biased;
                left = watch => self.left = left,
                () = reached(phase, Phase::Cut) => return,
            }
        }
    }
}

impl ResponseWriter for Turn<'_> {
    fn buffered(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move { self.whole(status, &headers, &body).await })
    }

    fn start(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move { self.open(status, &headers, None, false, &[]).await })
    }

    fn chunk<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), Gone>> {
        Box::pin(self.write(data))
    }

    fn end(&mut self) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(self.finish())
    }

    fn gone(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(self.wait_gone())
    }

    fn cut(&self) -> bool {
        *self.conn.phase.borrow() >= Phase::Cut
    }
}

impl Exchange for Turn<'_> {
    fn route(&self) -> &str {
        &self.route
    }

    fn request_id(&self) -> &str {
        &self.id
    }

    fn body_length(&self) -> Option<u64> {
        self.declared
    }

    fn read_body(&mut self, limit: u64) -> BoxFuture<'_, Result<Bytes, BodyError>> {
        Box::pin(self.read_all(limit))
    }

    fn next_body(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, BodyError>> {
        Box::pin(self.piece())
    }

    fn granted_alias(&mut self, alias: &str) {
        self.alias = Some(alias.to_owned());
    }

    fn relay(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        length: Option<u64>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move { self.open(status, &headers, length, true, &[]).await })
    }
}
