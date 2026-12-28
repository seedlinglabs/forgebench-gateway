//! One request, from the first byte to the last.

use crate::engine::Engine;
use crate::ready::{Ready, lock};
use bytes::Bytes;
use gw_http_client::{Answer, Client, Refusal, read_all};
use gw_prov_messages::AnthropicMessages;
use gw_prov_openai::OpenAiChat;
use gw_types::{
    AttemptCx, AuthStyle, Body, Destination, ErrorKind, Family, GatewayError, Outbound,
    ProviderBody, ReplyHead, ReplyReader, Secret, Sent, StreamStage, Target, Translator,
};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::AbortHandle;
use tokio::time::{Instant, timeout, timeout_at};

/// The most that waits for a slow reader. Above it, the provider isn't read.
const HELD: usize = 64 * 1024;

/// Whose format a request has.
#[derive(Clone, Copy, Debug)]
pub enum Wire {
    /// Anthropic's `/v1/messages`.
    Messages,
    /// Anthropic's `/v1/messages/count_tokens`.
    CountTokens,
    /// OpenAI Chat at one of the providers that speak it.
    Chat(OpenAiChat, Family),
}

impl Wire {
    /// `messages`, `count_tokens`, or the family of a Chat provider. `None` if it isn't served.
    pub fn new(name: &str) -> Option<Self> {
        match name {
            "messages" => Some(Self::Messages),
            "count_tokens" => Some(Self::CountTokens),
            _ => {
                let family = ["openai", "openrouter", "vultr"].into_iter().find(|f| *f == name)?;
                Some(Self::Chat(OpenAiChat::new(family)?, Family(family)))
            }
        }
    }

    fn reader(self, order: &Order) -> Box<dyn ReplyReader> {
        let alias = order.alias.as_deref();
        match self {
            Self::Messages => AnthropicMessages::MESSAGES.reader(&order.model, alias, order.key()),
            Self::CountTokens => {
                AnthropicMessages::COUNT_TOKENS.reader(&order.model, alias, order.key())
            }
            Self::Chat(chat, _) => chat.reader(alias.unwrap_or(&order.model), order.key()),
        }
    }
}

/// A prepared request and its limits.
pub struct Order {
    /// Format.
    pub wire: Wire,
    /// Absolute.
    pub url: String,
    /// Without the credential.
    pub headers: Vec<(&'static str, String)>,
    /// Encoded.
    pub body: Bytes,
    /// The model in the body.
    pub model: String,
    /// The name for the client, if it differs.
    pub alias: Option<String>,
    /// The provider key.
    pub key: Secret,
    /// Other text to hide in errors.
    pub secrets: Vec<Secret>,
    /// Whether to relay events or to read the whole reply.
    pub stream: bool,
    /// For everything up to the first output, or the whole of a buffered reply.
    pub timeout: Duration,
    /// For each later wait for the provider.
    pub idle: Option<Duration>,
    /// 1 to 3 tries to connect.
    pub connects: u8,
    /// Whether a refused thinking block may lead to a second request.
    pub recover: bool,
}

impl Order {
    fn key(&self) -> Secret {
        self.key.clone()
    }
}

/// Why there is no result, or no more of one.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Failure {
    /// The connection or the clock. `kind` is the name of an httpx exception or `TimeoutError`.
    Transport {
        /// Exception name.
        kind: String,
        /// Its text.
        detail: String,
        /// A 2xx had arrived.
        accepted: bool,
    },
    /// The provider reported an error inside a 2xx.
    Reported {
        /// From the event.
        status: u16,
        /// Masked.
        detail: String,
    },
    /// A 2xx that can't be used.
    Unusable {
        /// Masked.
        detail: String,
    },
}

impl Failure {
    /// What the client says is `Kind: detail`.
    fn transport(error: &GatewayError, accepted: bool) -> Self {
        let (kind, detail) = error.message.split_once(": ").unwrap_or((&error.message, ""));
        Self::Transport { kind: kind.into(), detail: detail.into(), accepted }
    }

    fn deadline(accepted: bool) -> Self {
        Self::Transport { kind: "TimeoutError".into(), detail: String::new(), accepted }
    }

    fn stage(error: GatewayError) -> Self {
        match error.status {
            Some(status) if error.kind == ErrorKind::Provider => {
                Self::Reported { status, detail: error.message }
            }
            _ => Self::Unusable { detail: error.message },
        }
    }
}

/// A status with its headers and, unless it is a stream, its body.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Opened {
    /// Status and headers.
    pub head: ReplyHead,
    /// Decoded. `None` for a stream.
    pub body: Option<Bytes>,
}

/// How the request was answered.
pub enum Outcome {
    /// 2xx.
    Opened(Opened),
    /// Another status. Its text isn't masked.
    Refused(Box<Refusal>),
    /// Nothing usable.
    Failed(Failure),
}

/// What [`Call::read`] found.
#[derive(PartialEq, Eq, Debug)]
pub enum Next {
    /// One or more events.
    Data(Vec<u8>),
    /// Wait for the next notice.
    Wait,
    /// The provider ended the stream.
    End,
    /// It broke.
    Failed(Failure),
}

struct State {
    /// The refusal before a second request.
    earlier: Option<Box<Refusal>>,
    outcome: Option<Outcome>,
    held: Vec<u8>,
    end: Option<Result<(), Failure>>,
    /// The reader wants to be told.
    waiting: bool,
}

struct Shared {
    number: u64,
    ready: Arc<Ready>,
    state: Mutex<State>,
    space: Notify,
    cx: AttemptCx,
}

impl Shared {
    /// Change the state and tell a reader that waits.
    fn update(&self, change: impl FnOnce(&mut State)) {
        let mut state = lock(&self.state);
        change(&mut state);
        let tell = std::mem::take(&mut state.waiting);
        drop(state);
        if tell {
            self.ready.notify(self.number);
        }
    }

    /// Only the first one counts.
    fn answer(&self, outcome: Outcome) {
        self.update(|state| {
            state.outcome.get_or_insert(outcome);
        });
    }
}

/// Tells the reader if the task ends without a word: after a panic, or because the runtime closed.
struct Watch(Arc<Shared>);

impl Drop for Watch {
    fn drop(&mut self) {
        let state = lock(&self.0.state);
        let (answered, ended) = (state.outcome.is_some(), state.end.is_some());
        let whole = matches!(&state.outcome, Some(Outcome::Opened(o)) if o.body.is_some());
        drop(state);
        let lost = |accepted| Failure::Transport {
            kind: "ReadError".into(),
            detail: "The provider call ended early".into(),
            accepted,
        };
        if !answered {
            self.0.answer(Outcome::Failed(lost(false)));
        } else if !ended && !whole {
            self.0.update(|state| state.end = Some(Err(lost(true))));
        }
    }
}

/// A request that is on its way. Dropping it ends it.
pub struct Call {
    shared: Arc<Shared>,
    task: AbortHandle,
    engine: Arc<Engine>,
}

impl Call {
    /// Send it. `ready` gets `number` once there is an outcome, and later whenever a reader that was
    /// told to wait can go on.
    pub fn start(engine: &Arc<Engine>, ready: &Arc<Ready>, number: u64, order: Order) -> Self {
        let cx = AttemptCx {
            // For the client a stream has only the limit of a single read. The others are here,
            // because they end with the first output and not with the first byte.
            stream_idle: order
                .stream
                .then(|| order.idle.map_or(order.timeout, |idle| idle.max(order.timeout))),
            max_connects: order.connects.clamp(1, 3),
            allow_recover: order.recover,
            secrets: order.secrets.clone(),
            ..AttemptCx::new(engine.enter(Instant::now) + order.timeout)
        };
        let state =
            State { earlier: None, outcome: None, held: Vec::new(), end: None, waiting: true };
        let shared = Arc::new(Shared {
            number,
            ready: ready.clone(),
            state: Mutex::new(state),
            space: Notify::new(),
            cx,
        });
        let watch = Watch(shared.clone());
        let client = engine.client();
        let task = engine.spawn(async move {
            if let Some(client) = client {
                run(&client, order, &watch.0).await;
            }
            drop(watch);
        });
        Self { shared, task, engine: engine.clone() }
    }

    /// The number for [`Ready`].
    pub fn number(&self) -> u64 {
        self.shared.number
    }

    /// The outcome, once. With it the refusal that led to a second request.
    pub fn outcome(&self) -> Option<(Outcome, Option<Box<Refusal>>)> {
        let mut state = lock(&self.shared.state);
        let outcome = state.outcome.take()?;
        Some((outcome, state.earlier.take()))
    }

    /// Whether a byte may have reached the provider.
    pub fn sent(&self) -> bool {
        self.shared.cx.sent() == Sent::Maybe
    }

    /// The next part of the stream.
    pub fn read(&self) -> Next {
        let mut state = lock(&self.shared.state);
        if !state.held.is_empty() {
            let data = std::mem::take(&mut state.held);
            drop(state);
            self.shared.space.notify_one();
            return Next::Data(data);
        }
        match &state.end {
            Some(Ok(())) => Next::End,
            Some(Err(failure)) => Next::Failed(failure.clone()),
            None => {
                state.waiting = true;
                Next::Wait
            }
        }
    }

    /// Drop the connection, unless the reply was complete.
    pub fn cancel(&self) {
        if self.engine.ours() {
            self.task.abort();
        }
    }
}

impl Drop for Call {
    fn drop(&mut self) {
        self.cancel();
    }
}

async fn run(client: &Client, mut order: Order, shared: &Shared) {
    let cx = &shared.cx;
    let family = match order.wire {
        Wire::Chat(_, family) => family,
        Wire::Messages | Wire::CountTokens => Family("anthropic"),
    };
    let target = Target {
        family,
        model: order.model.clone(),
        key: order.key(),
        destination: Destination::Fixed,
        timeout: order.timeout,
        replicas: Vec::new(),
    };
    let mut out = Outbound {
        url: std::mem::take(&mut order.url),
        headers: std::mem::take(&mut order.headers),
        auth: match order.wire {
            Wire::Chat(..) => AuthStyle::Bearer,
            Wire::Messages | Wire::CountTokens => AuthStyle::XApiKey,
        },
        body: Body::Owned(std::mem::take(&mut order.body)),
    };
    let mut answer = client.answer(&out, &target, cx).await;
    if let Ok(Answer::Refused(refusal)) = &answer
        && order.wire_recovers()
        && let Body::Owned(sent) = &out.body
        && let Some(body) = AnthropicMessages::MESSAGES.recover(&refusal.error, sent)
    {
        out.body = Body::Owned(body);
        let second = client.answer(&out, &target, cx).await;
        if let Ok(Answer::Refused(first)) = std::mem::replace(&mut answer, second) {
            lock(&shared.state).earlier = Some(first);
        }
    }
    drop(out); // A large prompt isn't needed while the reply arrives.
    let mut reply = match answer {
        Ok(Answer::Reply(reply)) => reply,
        Ok(Answer::Refused(refusal)) => return shared.answer(Outcome::Refused(refusal)),
        Err(error) => {
            let accepted = error.kind == ErrorKind::ReplyRejected;
            return shared.answer(Outcome::Failed(Failure::transport(&error, accepted)));
        }
    };
    if order.stream {
        let stage = order.wire.reader(&order).stream(&reply.head);
        return relay(reply.head, &mut *reply.body, stage, order.idle, shared).await;
    }
    shared.answer(match read_all(&mut *reply.body, usize::MAX).await {
        Ok(body) => Outcome::Opened(Opened { head: reply.head, body: Some(body) }),
        Err(error) => Outcome::Failed(Failure::transport(&error, true)),
    });
}

impl Order {
    fn wire_recovers(&self) -> bool {
        self.recover && matches!(self.wire, Wire::Messages)
    }
}

/// Pass a stream on. It counts as opened with the first output, so an error before that is still a
/// failed call and not a broken stream.
async fn relay(
    head: ReplyHead,
    body: &mut dyn ProviderBody,
    mut stage: Box<dyn StreamStage>,
    idle: Option<Duration>,
    shared: &Shared,
) {
    let mut head = Some(head);
    let mut open = |state: &mut State| {
        if let Some(head) = head.take() {
            state.outcome = Some(Outcome::Opened(Opened { head, body: None }));
        }
    };
    let mut started = false;
    loop {
        // The reader's own slowness never counts against the provider.
        while lock(&shared.state).held.len() >= HELD {
            shared.space.notified().await;
        }
        let next = match idle.filter(|_| started) {
            Some(idle) => timeout(idle, body.next()).await.map_err(|_| Failure::Transport {
                kind: "ReadTimeout".into(),
                detail: "Provider stream idle timeout".into(),
                accepted: true,
            }),
            None if started => Ok(body.next().await),
            None => {
                let next = timeout_at(shared.cx.deadline, body.next()).await;
                next.map_err(|_| Failure::deadline(true))
            }
        };
        let next = next.and_then(|next| next.map_err(|error| Failure::transport(&error, true)));
        let mut out = Vec::new();
        let end = match next {
            Ok(Some(chunk)) => stage.feed(&chunk, &mut out).err().map(|e| Err(Failure::stage(e))),
            Ok(None) => Some(stage.finish(&mut out).map(drop).map_err(Failure::stage)),
            Err(failure) => Some(Err(failure)),
        };
        if out.is_empty() && end.is_none() {
            continue;
        }
        // Python gives up a stream whose first read is bad, so the caller can try another target.
        if let (false, Some(Err(failure))) = (started, &end) {
            return shared.answer(Outcome::Failed(failure.clone()));
        }
        started = true;
        let ended = end.is_some();
        if ended {
            // Before the reader hears of the end, so that it finds the connection closed.
            body.close().await;
        }
        shared.update(|state| {
            open(state);
            if state.held.is_empty() {
                state.held = out;
            } else {
                state.held.append(&mut out);
            }
            state.end = end;
        });
        if ended {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use tokio::time::sleep;

    fn shared(ready: &Arc<Ready>, outcome: Option<Outcome>) -> Arc<Shared> {
        let state = State { earlier: None, outcome, held: Vec::new(), end: None, waiting: true };
        Arc::new(Shared {
            number: 7,
            ready: ready.clone(),
            state: Mutex::new(state),
            space: Notify::new(),
            cx: AttemptCx::new(Instant::now()),
        })
    }

    fn head() -> ReplyHead {
        ReplyHead { status: 200, headers: vec![] }
    }

    fn call(engine: &Arc<Engine>, shared: Arc<Shared>, task: AbortHandle) -> Call {
        Call { shared, task, engine: engine.clone() }
    }

    /// The task ends with a panic, and the reader gets an answer all the same.
    #[test]
    fn a_panic_is_a_failed_call() {
        let engine = Arc::new(Engine::new(None, None).unwrap());
        let ready = Arc::new(Ready::new().unwrap());
        engine.enter(|| {
            for opened in [false, true] {
                let outcome = opened.then(|| Outcome::Opened(Opened { head: head(), body: None }));
                let shared = shared(&ready, outcome);
                let watch = Watch(shared.clone());
                let task = engine.spawn(async move {
                    let _watch = watch;
                    panic!("a bug");
                });
                let call = call(&engine, shared, task);
                while ready.take() != [7] {
                    std::thread::sleep(Duration::from_millis(1));
                }
                let failure = match call.outcome().unwrap().0 {
                    Outcome::Failed(failure) if !opened => failure,
                    Outcome::Opened(_) if opened => match call.read() {
                        Next::Failed(failure) => failure,
                        other => panic!("{other:?}"),
                    },
                    _ => panic!("the wrong outcome"),
                };
                let Failure::Transport { kind, accepted, .. } = failure else { panic!() };
                assert_eq!((&*kind, accepted), ("ReadError", opened));
            }
        });
        // The runtime goes on.
        let (sender, receiver) = std::sync::mpsc::channel();
        engine.spawn(async move { sender.send(1).unwrap() });
        assert_eq!(receiver.recv().unwrap(), 1);
    }

    struct Endless {
        read: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ProviderBody for Endless {
        fn next(&mut self) -> gw_types::BoxFuture<'_, Result<Option<Bytes>, GatewayError>> {
            self.read.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async { Ok(Some(Bytes::from_static(&[b':'; 1024]))) })
        }
        fn close(&mut self) -> gw_types::BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    /// Passes everything on.
    struct Plain;
    impl StreamStage for Plain {
        fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
            out.extend_from_slice(chunk);
            Ok(())
        }
        fn finish(&mut self, _: &mut Vec<u8>) -> Result<gw_types::Outcome, GatewayError> {
            unreachable!()
        }
        fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
    }

    /// The provider is read only as far as the reader follows, and its pause isn't the
    /// provider's.
    #[tokio::test(start_paused = true)]
    async fn a_slow_reader_stops_the_provider() {
        let engine = Arc::new(Engine::new(None, None).unwrap());
        let ready = Arc::new(Ready::new().unwrap());
        let shared = shared(&ready, None);
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (task_shared, mut body) = (shared.clone(), Endless { read: read.clone() });
        let task = tokio::spawn(async move {
            let idle = Some(Duration::from_millis(5));
            relay(head(), &mut body, Box::new(Plain), idle, &task_shared).await;
        });
        let call = call(&engine, shared, task.abort_handle());
        let count = || read.load(std::sync::atomic::Ordering::SeqCst);
        sleep(Duration::from_secs(1)).await;
        assert_eq!(count(), HELD / 1024);
        assert_eq!(call.read(), Next::Data(vec![b':'; HELD]));
        sleep(Duration::from_secs(1)).await;
        assert_eq!(count(), 2 * HELD / 1024);
        drop(call);
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[test]
    fn names_and_texts_of_failures() {
        let get = |text: &str| Failure::transport(&GatewayError::transport(text), false);
        let want = |kind: &str, detail: &str| Failure::Transport {
            kind: kind.into(),
            detail: detail.into(),
            accepted: false,
        };
        assert_eq!(get("ReadError: a: b"), want("ReadError", "a: b"));
        assert_eq!(get("TimeoutError"), want("TimeoutError", ""));
        assert!(Wire::new("gemini").is_none() && Wire::new("openai_compatible").is_none());
    }
}
