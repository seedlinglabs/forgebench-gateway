//! A provider that follows a script, a client that can leave, and stores that can fail.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used, clippy::panic)]

pub mod ledger;

use bytes::Bytes;
use gw_attempts::{Attempts, Parts, ReadOn, Settings};
use gw_policy_rules::{EmbeddingPrice, PriceBook, SpeechPrice, TextPrice, TextRates};
use gw_types::*;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;

/// A place where a test can pause, fail or end a request.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub enum Point {
    Claim,
    Slot,
    MinuteHold,
    Reserve,
    MinuteCommit,
    Connect,
    Write,
    FirstChunk,
    MidBody,
    EndOfBody,
    Settle,
    Start,
    Chunk,
    Release,
}

/// Called at every point. The default does nothing but let other tasks run.
#[derive(Clone, Default)]
pub struct Hooks(Arc<HookState>);
#[derive(Default)]
struct HookState {
    /// Yields at each point, so that a cancellation can land there.
    yields: AtomicUsize,
    stop_at: Mutex<Option<Point>>,
    reached: Notify,
    go: Notify,
    pub seen: Mutex<Vec<Point>>,
    /// The client has gone. Set by a test, or by a provider that hangs.
    left: tokio::sync::watch::Sender<bool>,
}
impl Hooks {
    pub fn leave(&self) {
        self.0.left.send_replace(true);
    }
    pub fn has_left(&self) -> bool {
        *self.0.left.borrow()
    }
    async fn left(&self) {
        let _ = self.0.left.subscribe().wait_for(|left| *left).await;
    }
    pub fn yielding(count: usize) -> Self {
        let hooks = Self::default();
        hooks.0.yields.store(count, SeqCst);
        hooks
    }
    /// Hold the request at this point until [`resume`](Self::resume).
    pub fn pause_at(&self, point: Point) {
        *self.0.stop_at.lock().unwrap() = Some(point);
    }
    pub async fn reached(&self) {
        self.0.reached.notified().await;
    }
    pub fn resume(&self) {
        self.0.go.notify_one();
    }
    pub fn seen(&self) -> Vec<Point> {
        self.0.seen.lock().unwrap().clone()
    }
    pub async fn at(&self, point: Point) {
        self.0.seen.lock().unwrap().push(point);
        for _ in 0..self.0.yields.load(SeqCst) {
            tokio::task::yield_now().await;
        }
        let here = {
            let mut stop = self.0.stop_at.lock().unwrap();
            if *stop == Some(point) { stop.take() } else { None }
        };
        if here.is_some() {
            self.0.reached.notify_one();
            self.0.go.notified().await;
        }
    }
}

#[derive(Clone, Debug)]
pub enum Last {
    Clean,
    Cut,
    Idle,
    /// Really nothing more, for tests that end the wait themselves.
    Hang,
}

#[derive(Clone, Debug)]
pub enum Act {
    Answer {
        status: u16,
        headers: Vec<(String, String)>,
        chunks: Vec<Bytes>,
        last: Last,
    },
    /// As in the golden corpus: `connect`, `connect_timeout`, `write`, `read`, `read_timeout`.
    Fail(String),
}

impl Act {
    pub fn json(status: u16, body: &str) -> Self {
        let headers = vec![("content-type".into(), "application/json".into())];
        Self::Answer { status, headers, chunks: vec![body.to_owned().into()], last: Last::Clean }
    }
    pub fn events(events: &[&str], last: Last) -> Self {
        let headers = vec![("content-type".into(), "text/event-stream".into())];
        let chunks = events.iter().map(|e| Bytes::from((*e).to_owned())).collect();
        Self::Answer { status: 200, headers, chunks, last }
    }
}

#[derive(Clone, Debug)]
pub struct Request {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

/// Behaves like `gw-http-client`, with the same error texts and proofs.
pub type Choose = Box<dyn Fn(&Request) -> (Act, Duration) + Send + Sync>;
#[derive(Clone)]
pub struct Provider(Arc<ProviderState>);
struct ProviderState {
    script: Mutex<VecDeque<Act>>,
    repeat: Option<Act>,
    /// Chooses the answer and its delay from the request.
    choose: Option<Choose>,
    seen: Mutex<Vec<Request>>,
    open: AtomicUsize,
    hooks: Hooks,
}
impl Provider {
    pub fn new(script: Vec<Act>, hooks: Hooks) -> Self {
        Self(Arc::new(ProviderState {
            script: Mutex::new(script.into()),
            repeat: None,
            choose: None,
            seen: Mutex::default(),
            open: AtomicUsize::new(0),
            hooks,
        }))
    }
    pub fn choosing(choose: Choose) -> Self {
        Self(Arc::new(ProviderState {
            script: Mutex::default(),
            repeat: None,
            choose: Some(choose),
            seen: Mutex::default(),
            open: AtomicUsize::new(0),
            hooks: Hooks::default(),
        }))
    }
    pub fn seen(&self) -> Vec<Request> {
        self.0.seen.lock().unwrap().clone()
    }
    pub fn hooks(&self) -> Hooks {
        self.0.hooks.clone()
    }
    /// Bodies that nobody closed.
    pub fn open(&self) -> usize {
        self.0.open.load(SeqCst)
    }
}

fn unanswered(sent: Sent, text: &str) -> GatewayError {
    let proof = if sent == Sent::No { Proof::Unsent } else { Proof::Unknown };
    GatewayError { sent, proof, ..GatewayError::transport(text) }
}

impl ProviderClient for Provider {
    fn send<'a>(
        &'a self,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(async move {
            let state = &self.0;
            let mut headers: Vec<_> =
                out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
            let key = target.key.expose();
            headers.push(match out.auth {
                AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
                AuthStyle::XApiKey => ("x-api-key".into(), key.into()),
                AuthStyle::GoogApiKey => ("x-goog-api-key".into(), key.into()),
                AuthStyle::XiApiKey => ("xi-api-key".into(), key.into()),
                AuthStyle::ApiKey => ("api-key".into(), key.into()),
                AuthStyle::DeepgramToken => ("authorization".into(), format!("Token {key}")),
            });
            let request = Request { url: out.url.clone(), headers, body: out.body.to_bytes() };
            for left in (0..cx.max_connects).rev() {
                state.seen.lock().unwrap().push(request.clone());
                let act = if let Some(choose) = &state.choose {
                    let (act, delay) = choose(&request);
                    if !matches!(act, Act::Fail(ref kind) if kind.starts_with("connect")) {
                        cx.mark_sent();
                    }
                    tokio::time::sleep(delay).await;
                    act
                } else {
                    let next = state.script.lock().unwrap().pop_front();
                    next.or_else(|| state.repeat.clone()).expect("an unscripted send")
                };
                state.hooks.at(Point::Connect).await;
                match act {
                    Act::Fail(kind) if kind.starts_with("connect") => {
                        let text = match &*kind {
                            "connect" => "ConnectError: Connection refused",
                            _ => "ConnectTimeout: Connect timed out",
                        };
                        if left == 0 {
                            return Err(unanswered(cx.sent(), text));
                        }
                    }
                    Act::Fail(kind) => {
                        if state.choose.is_none() {
                            cx.mark_sent();
                        }
                        state.hooks.at(Point::Write).await;
                        return Err(unanswered(
                            Sent::Maybe,
                            match &*kind {
                                "write" => "WriteError: Broken pipe",
                                "read" => "ReadError: Connection reset",
                                _ => "ReadTimeout: Read timed out",
                            },
                        ));
                    }
                    Act::Answer { status, headers, chunks, last } => {
                        if state.choose.is_none() {
                            cx.mark_sent();
                        }
                        state.hooks.at(Point::Write).await;
                        let (provider, name) = match target.family.0 {
                            "anthropic" => ("anthropic", "request-id"),
                            _ => ("openai", "x-request-id"),
                        };
                        let id = headers.iter().find(|(n, _)| n == name);
                        cx.evidence.observe(provider, id.map(|(_, v)| &**v));
                        cx.note_reply(&headers, cx.secrets.iter().map(Secret::expose));
                        if !(200..300).contains(&status) {
                            if gw_http_client::too_busy(target.family, status, &chunks.concat()) {
                                cx.mark_busy();
                            }
                            return Err(gw_http_client::provider_error(
                                status,
                                &headers,
                                &chunks.concat(),
                                cx.secrets.iter().map(Secret::expose),
                            ));
                        }
                        state.open.fetch_add(1, SeqCst);
                        let head = ReplyHead { status, headers };
                        let body = Body_ {
                            state: state.clone(),
                            chunks: chunks.into(),
                            last,
                            first: true,
                            closed: false,
                        };
                        return Ok(ProviderReply { head, body: Box::new(body) });
                    }
                }
            }
            unreachable!()
        })
    }
}

struct Body_ {
    state: Arc<ProviderState>,
    chunks: VecDeque<Bytes>,
    last: Last,
    first: bool,
    closed: bool,
}
impl Body_ {
    fn end(&mut self) {
        if !std::mem::replace(&mut self.closed, true) {
            self.state.open.fetch_sub(1, SeqCst);
        }
    }
}
impl Drop for Body_ {
    fn drop(&mut self) {
        self.end();
    }
}
impl ProviderBody for Body_ {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, GatewayError>> {
        Box::pin(async move {
            let point = match (self.first, self.chunks.is_empty()) {
                (_, true) => Point::EndOfBody,
                (true, _) => Point::FirstChunk,
                (false, _) => Point::MidBody,
            };
            self.state.hooks.at(point).await;
            self.first = false;
            if let Some(chunk) = self.chunks.pop_front() {
                return Ok(Some(chunk));
            }
            match self.last {
                Last::Clean => Ok(None),
                Last::Cut => Err(GatewayError::reply_rejected(
                    "RemoteProtocolError: peer closed connection without sending complete message body",
                )),
                Last::Idle => {
                    Err(GatewayError::reply_rejected("ReadTimeout: Provider stream idle timeout"))
                }
                Last::Hang => {
                    self.state.hooks.leave();
                    std::future::pending().await
                }
            }
        })
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.end() })
    }
}

/// What the client received.
#[derive(Clone, Default, Debug)]
pub struct Got {
    pub status: Option<u16>,
    pub headers: Vec<(String, String)>,
    pub writes: Vec<Bytes>,
    /// The response ended properly.
    pub whole: bool,
}
impl Got {
    pub fn body(&self) -> Vec<u8> {
        self.writes.concat()
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body()).into_owned()
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| &**v)
    }
}

/// A client that leaves after `patience` writes. The start counts as one.
pub struct Writer {
    pub got: Arc<Mutex<Got>>,
    pub hooks: Hooks,
    pub patience: usize,
    /// The server ends the connection, not the client.
    pub cut: bool,
    /// Checked when the proper end arrives, for the order of settlement and answer.
    pub at_end: Option<Box<dyn Fn() + Send>>,
}
impl Writer {
    pub fn new(hooks: Hooks) -> Self {
        Self { got: Arc::default(), hooks, patience: usize::MAX, cut: false, at_end: None }
    }
    fn take(&mut self) -> Result<(), Gone> {
        self.patience = self.patience.checked_sub(1).ok_or(Gone)?;
        if self.hooks.has_left() {
            return Err(Gone);
        }
        Ok(())
    }
}
impl ResponseWriter for Writer {
    fn buffered(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move {
            if let Some(check) = &self.at_end {
                check();
            }
            self.hooks.at(Point::Start).await;
            self.take()?;
            *self.got.lock().unwrap() =
                Got { status: Some(status), headers, writes: vec![body], whole: true };
            Ok(())
        })
    }
    fn start(
        &mut self,
        status: u16,
        headers: Vec<(String, String)>,
    ) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move {
            self.hooks.at(Point::Start).await;
            self.take()?;
            let mut got = self.got.lock().unwrap();
            (got.status, got.headers) = (Some(status), headers);
            Ok(())
        })
    }
    fn chunk<'a>(&'a mut self, data: &'a [u8]) -> BoxFuture<'a, Result<(), Gone>> {
        Box::pin(async move {
            self.hooks.at(Point::Chunk).await;
            self.take()?;
            self.got.lock().unwrap().writes.push(Bytes::copy_from_slice(data));
            Ok(())
        })
    }
    fn end(&mut self) -> BoxFuture<'_, Result<(), Gone>> {
        Box::pin(async move {
            if let Some(check) = &self.at_end {
                check();
            }
            self.take()?;
            self.got.lock().unwrap().whole = true;
            Ok(())
        })
    }
    fn gone(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if self.patience > 0 {
                self.hooks.left().await;
            }
        })
    }
    fn cut(&self) -> bool {
        self.cut
    }
}

/// Slots and claims that only count.
#[derive(Clone)]
pub struct Counted {
    pub hooks: Hooks,
    pub slots: Arc<AtomicUsize>,
    pub claims: Arc<AtomicUsize>,
    pub ends: Arc<Mutex<Vec<ClaimEnd>>>,
}
impl Counted {
    pub fn new(hooks: Hooks) -> Self {
        Self { hooks, slots: Arc::default(), claims: Arc::default(), ends: Arc::default() }
    }
}
impl SlotStore for Counted {
    fn acquire<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>> {
        Box::pin(async move {
            self.hooks.at(Point::Slot).await;
            self.slots.fetch_add(1, SeqCst);
            Ok(Some(SlotTicket("t".into())))
        })
    }
    fn release(&self, _: SlotTicket) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            self.hooks.at(Point::Release).await;
            self.slots.fetch_sub(1, SeqCst);
        })
    }
}
impl ReplayStore for Counted {
    fn claim<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
        Box::pin(async move {
            self.hooks.at(Point::Claim).await;
            self.claims.fetch_add(1, SeqCst);
            let claim = Claim { key: [0; 64], owner: [0; 32], fingerprint: [0; 32] };
            Ok(ClaimAnswer::Claimed(claim))
        })
    }
    fn end(&self, _: Claim, end: ClaimEnd) -> BoxFuture<'_, Result<(), StoreError>> {
        Box::pin(async move {
            self.claims.fetch_sub(1, SeqCst);
            self.ends.lock().unwrap().push(end);
            Ok(())
        })
    }
}

pub fn registry() -> Arc<Registry> {
    let mut all = Registry::new();
    assert!(gw_prov_openai::register(&mut all));
    assert!(gw_prov_messages::register(&mut all));
    assert!(gw_prov_responses::register(&mut all));
    assert!(gw_prov_units::register(&mut all, gw_prov_units::Metering::On));
    assert!(gw_prov_cloud::register(&mut all));
    let clock = Arc::new(SystemClock::new());
    let claude = gw_prov_claude_chat::AnthropicChat::new(clock);
    assert!(all.insert(Family("anthropic"), Operation::Chat, Box::new(claude)));
    let gemini = gw_prov_gemini::Chat::new(gw_prov_gemini::Host::Developer);
    assert!(all.insert(Family("gemini"), Operation::Chat, Box::new(gemini)));
    Arc::new(all)
}

pub fn settings() -> Settings {
    Settings {
        max_attempts: 1,
        stream_idle: None,
        cost_header: None,
        max_reply: 1 << 28,
        clock: Arc::new(SystemClock::new()),
        retry_delay: gw_http_client::retry_delay,
        log: Arc::new(|_| {}),
        read_on: ReadOn::default(),
        on_settled: None,
    }
}

/// The golden corpus prices: 3 per input token, 15 per output token, 2 and 7 for units.
pub fn prices(models: &[(&str, &str)]) -> Arc<dyn Price> {
    let mut book =
        PriceBook { text: HashMap::new(), embeddings: HashMap::new(), speech: HashMap::new() };
    for (family, model) in models {
        let key = ((*family).to_owned(), (*model).to_owned());
        let rates = TextRates {
            input_per_token: 3,
            output_per_token: 15,
            reserve_max_output: false,
            longest: None,
            window: 1 << 21,
        };
        book.text.insert(key.clone(), TextPrice::Flat(rates));
        book.embeddings.insert(key.clone(), EmbeddingPrice { per_token: 2, strict: false });
        book.speech.insert(key, SpeechPrice(7));
    }
    Arc::new(book)
}

pub fn parts(client: &Provider) -> Parts {
    Parts {
        registry: registry(),
        client: Arc::new(client.clone()),
        minutes: None,
        budget: None,
        slots: None,
        replay: None,
    }
}

pub fn target(family: &'static str, model: &str) -> Target {
    Target {
        family: Family(family),
        model: model.into(),
        key: Secret::new("synthetic-provider-key"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

pub fn caller(client: &str) -> Caller {
    Caller {
        client: Some(client.into()),
        team: None,
        models: Arc::default(),
        operations: None,
        expires_at: None,
        digest: [0; 32],
    }
}

/// Every hold ended once and nothing is left open.
pub async fn settled(attempts: &Attempts, provider: &Provider, stores: Option<&Counted>) {
    for _ in 0..10_000 {
        if attempts.running() == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(attempts.running(), 0, "tasks still run");
    let counts = attempts.counts();
    assert_eq!(
        counts.held,
        counts.exact + counts.pending + counts.failed + counts.late,
        "{counts:?}"
    );
    assert_eq!(provider.open(), 0, "a provider connection leaked");
    if let Some(stores) = stores {
        assert_eq!(stores.slots.load(SeqCst), 0, "a slot leaked");
        assert_eq!(stores.claims.load(SeqCst), 0, "a claim leaked");
    }
}
