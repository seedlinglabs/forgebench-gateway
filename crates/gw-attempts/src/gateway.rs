//! One client request from its claim to its last byte.

use crate::admission::{Admitter, Budget, Counts, OnSettled};
use crate::cuts::Cuts;
use crate::guards::{OpenClaim, Rest, Sends, Slot};
use crate::hints::ClientHints;
use crate::live::{Live, Pumped};
use crate::partial::{Partial, ReadOn, Readers, may_reason};
use crate::proof::{
    complete_if_billed, counted_tokens, outcome_of_abandoned, outcome_of_error,
    proof_of_broken_contract, replica_failed,
};
use crate::reply::{Keep, Page, Raw, Shape, cost_header, unpriced};
use crate::tasks::{Log, Tasks};
use crate::watch::Watched;
use bytes::Bytes;
use gw_policy_rules::{DeploymentGroup, Lease, PoolRefusal};
use gw_store_local::{RateHeaders, rate_tokens};
use gw_types::{
    ApiRequest, AttemptCx, Body, BoxFuture, Caller, ClaimAnswer, ClaimEnd, Clock, Dialect,
    ErrorKind, GatewayError, MinuteStore, Operation, Outbound, Outcome, Prepared, Proof,
    ProviderBody, ProviderClient, ProviderReply, Registry, ReplayStore, ReplyHead, ResponseWriter,
    Sent, SlotStore, State, StoreError, StoredReply, Target, Translator,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{Instant, sleep, timeout_at};

/// Longest connection attempt, from `transport.CONNECT_TIMEOUT_S`.
const CONNECT_LIMIT: f64 = 5.0;

/// Settings that every request shares.
#[derive(Clone)]
pub struct Settings {
    /// `FORGEBENCH_GATEWAY_MAX_ATTEMPTS`, 1 to 3. Connections, not sends.
    pub max_attempts: u8,
    /// `FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S`.
    pub stream_idle: Option<Duration>,
    /// Ledger units per dollar, if the policy turns `x-litellm-response-cost` on.
    pub cost_header: Option<u64>,
    /// Longest buffered reply that is accepted.
    pub max_reply: usize,
    /// Wall time, for `Retry-After` dates.
    pub clock: Arc<dyn Clock>,
    /// Turns a provider's `Retry-After` into seconds. `gw_http_client::retry_delay`.
    pub retry_delay: fn(&str, f64) -> Option<u64>,
    /// Where lines for the operator go.
    pub log: Log,
    /// Who is read to the end after the client left.
    pub read_on: ReadOn,
    /// Told about every settlement.
    pub on_settled: Option<OnSettled>,
}

/// The stores and the client. Leave out what the policy doesn't configure.
pub struct Parts {
    /// Translators.
    pub registry: Arc<Registry>,
    /// Sends requests.
    pub client: Arc<dyn ProviderClient>,
    /// Minute limits.
    pub minutes: Option<Arc<dyn MinuteStore>>,
    /// Spending limits.
    pub budget: Option<Budget>,
    /// Concurrency limits.
    pub slots: Option<Arc<dyn SlotStore>>,
    /// Idempotency.
    pub replay: Option<Arc<dyn ReplayStore>>,
}

/// Where a request may go.
#[derive(Clone)]
pub enum Route {
    /// One target, with ordered replicas for Azure.
    Direct(Arc<Target>),
    /// One of several deployments.
    Pool {
        /// Every target of the alias.
        targets: Arc<[Target]>,
        /// The group this caller may use.
        group: Arc<DeploymentGroup>,
    },
}

/// Decides whether a stored reply may still be shown under today's tool policy.
pub type Recheck = Arc<dyn Fn(&Bytes) -> bool + Send + Sync>;

/// A request with an `Idempotency-Key`.
#[derive(Clone)]
pub struct Idempotency {
    /// The header's value. Empty if it was sent more than once, which the store refuses.
    pub key: String,
    /// From [`fingerprint`](crate::fingerprint).
    pub fingerprint: String,
    /// `None` if the fingerprint already covers the tool policy.
    pub recheck: Option<Recheck>,
}

/// What a cache says about one request.
pub enum LocalAnswer {
    /// Give this JSON body to the client.
    Hit {
        /// In the client's base format.
        body: Bytes,
        /// Tokens that count against the minute limit.
        delivered: u64,
    },
    /// Send. The same cache then gets [`LocalReplies::done`], and a 200 says `miss`.
    Miss,
    /// Send. This request isn't cached after all, so its reply has no cache headers.
    Bypass,
}

/// The request as the provider would get it. An adapter can rename or drop fields, so a cache
/// has to look at this one too.
#[derive(Clone, Copy)]
pub struct Upstream<'a> {
    /// The translated body.
    pub body: &'a Bytes,
    /// The provider's name for the model.
    pub model: &'a str,
}

/// A settled reply that a cache may keep.
#[derive(Clone, Copy)]
pub struct Filled<'a> {
    /// The provider's status and headers. They can forbid reuse.
    pub head: &'a ReplyHead,
    /// The provider's own body, for example to see which model answered.
    pub raw: &'a Bytes,
    /// The body the client gets.
    pub body: &'a Bytes,
    /// The provider's name for the model that was asked.
    pub model: &'a str,
}

/// A chat or embedding cache, already bound to this request's key.
pub trait LocalReplies: Send + Sync {
    /// Look up, and wait for another request's fill if the policy says so. Called once, after
    /// admission, because a hit is still subject to every limit. If it fails, or nobody waits
    /// any more, the call costs nothing and counts no tokens.
    fn acquire<'a>(
        &'a self,
        upstream: Upstream<'a>,
        deadline: Instant,
    ) -> BoxFuture<'a, Result<LocalAnswer, GatewayError>>;
    /// The provider's reply, only after it was settled, or `None` if there is nothing to store.
    /// Called once after every [`LocalAnswer::Miss`].
    fn done(&self, reply: Option<Filled<'_>>);
}

/// One checked and authorised request.
pub struct Job {
    /// Who asks.
    pub caller: Caller,
    /// What the translator gets. Its operation is Chat for converted requests.
    pub request: ApiRequest,
    /// Where it may go.
    pub route: Route,
    /// The client's error format.
    pub dialect: Dialect,
    /// The client's own limits.
    pub hints: ClientHints,
    /// Tool checks and conversions.
    pub shape: Arc<dyn Shape>,
    /// Set if the client sent a key and a store is configured.
    pub idempotency: Option<Idempotency>,
    /// Set if this reply may come from a cache.
    pub cache: Option<Arc<dyn LocalReplies>>,
    /// The whole input for `max_input_tokens`, if the translator leaves it out of its `Call`.
    pub full_input: Option<u64>,
    /// Headers for every answer, such as the request ID.
    pub headers: Vec<(String, String)>,
}

/// How a request ended, for logs and metrics.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Served {
    /// The status the client got.
    pub status: u16,
    /// The client got the whole answer.
    pub delivered: bool,
}

/// Runs requests.
///
/// Each one runs on a task of its own until its answer is ready. A client that leaves early
/// doesn't stop a buffered call, as in Python: cancelling one that may be billed only creates a
/// hold that somebody has to reconcile. A stream stops, see [`ReadOn`].
#[derive(Clone)]
pub struct Attempts(Arc<Core>);

pub(crate) struct Core {
    pub settings: Settings,
    parts: Parts,
    admitter: Admitter,
    pub tasks: Tasks,
    pub readers: Readers,
}

pub(crate) enum Finished {
    Page(Page),
    Live(Box<Live>),
}

/// Who found an error. It decides whether a replica is to blame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Source {
    Local,
    Client,
    Reader,
}

struct Failure {
    error: GatewayError,
    source: Source,
    shortened: bool,
}

impl Failure {
    fn local(error: GatewayError) -> Self {
        Self { error, source: Source::Local, shortened: false }
    }
}

/// One send that is ready to be admitted.
struct Send_<'a> {
    translator: &'a dyn Translator,
    target: &'a Target,
    prepared: Prepared,
    timeout: Duration,
    idle: Duration,
    single: bool,
    shortened: bool,
}

/// What a send gave back. A stream still holds its money.
enum Answer {
    Page(Page),
    Live(Box<Live>),
}

impl Attempts {
    /// How long a shutdown waits for late settlements.
    pub const DRAIN: Duration = Duration::from_secs(5);

    /// Call this inside the runtime.
    pub fn new(settings: Settings, mut parts: Parts) -> Self {
        let tasks = Tasks::new();
        let (minutes, budget) = (parts.minutes.take(), parts.budget.take());
        let admitter = Admitter::new(
            minutes,
            budget,
            tasks.clone(),
            settings.log.clone(),
            settings.on_settled.clone(),
        );
        Self(Arc::new(Core { settings, parts, admitter, tasks, readers: Readers::default() }))
    }

    /// For packages that do their own sending, such as stored responses.
    pub fn admitter(&self) -> &Admitter {
        &self.0.admitter
    }

    /// Holds so far and how they ended.
    pub fn counts(&self) -> Counts {
        self.0.admitter.counts()
    }

    /// Answer one request. Dropping this future at any point leaks nothing: the slot, the
    /// claim, the replica and the hold are all given back or settled in the background.
    pub async fn serve(&self, job: Job, out: &mut dyn ResponseWriter) -> Served {
        let headers = job.headers.clone();
        let (shape, dialect, core) = (job.shape.clone(), job.dialect, self.0.clone());
        let (stream, left) = (job.request.stream, Left::default());
        let work = {
            let left = left.clone();
            async move {
                let mut rates = RateHeaders::default();
                let finished = core.run(job, &mut rates, &left).await;
                (finished, rates)
            }
        };
        // A result that nobody takes is dropped by the task, and a stream then closes itself.
        let mut run = std::pin::pin!(self.0.tasks.run(work));
        let early = tokio::select! {
            biased;
            done = &mut run => Some(done),
            () = out.gone(), if stream => None,
        };
        let done = match early {
            Some(done) => done,
            None => {
                if !out.cut() {
                    left.tell();
                }
                run.await
            }
        };
        let (finished, rates) = done.unwrap_or_else(|| {
            let error = GatewayError::local(ErrorKind::Transport, 500, "Internal gateway error");
            (Finished::Page(Page::error(error, &*shape, dialect, false)), RateHeaders::default())
        });
        let with = |status: u16, mime: String, own: Vec<(String, String)>| {
            let mut all = vec![("content-type".to_owned(), mime)];
            all.extend(own);
            all.extend(rates.render(status).into_iter().map(|(n, v)| (n.to_owned(), v)));
            all.extend(headers);
            all
        };
        match finished {
            Finished::Page(page) => {
                let head = with(page.status, page.mime, page.headers);
                let sent = out.buffered(page.status, head, page.body).await;
                Served { status: page.status, delivered: sent.is_ok() }
            }
            Finished::Live(live) => {
                let mime = "text/event-stream; charset=utf-8".to_owned();
                let pumped = live.pump(with(200, mime, Vec::new()), out).await;
                Served { status: 200, delivered: pumped == Pumped::Whole }
            }
        }
    }

    /// Stop. Requests get `grace` to end by themselves. Then waiting for providers stops, what is
    /// known is settled, and late settlements get `limit`,
    /// for which [`Attempts::DRAIN`] is the approved value. What is left is named in the log with its spend. False if there was any.
    ///
    /// Stop accepting connections first, and close the budget store afterwards.
    pub async fn shutdown(&self, grace: Duration, limit: Duration) -> bool {
        let tasks = &self.0.tasks;
        tasks.quiet(grace).await;
        tasks.stop();
        if tasks.idle(limit).await {
            return true;
        }
        tasks.end();
        // Only for the lines in the log.
        tasks.idle(Duration::from_millis(100)).await;
        false
    }

    /// Requests, streams and settlements that still run.
    pub fn running(&self) -> usize {
        self.0.tasks.running()
    }
}

impl Core {
    async fn run(self: Arc<Self>, job: Job, rates: &mut RateHeaders, left: &Left) -> Finished {
        let sends = Sends::default();
        let claim = match self.claim(&job, &sends).await {
            Ok(claim) => claim,
            Err(page) => return Finished::Page(page),
        };
        let mut rest = Rest { claim, ..Rest::default() };
        let answer = self.dispatch(&job, &sends, rates, &mut rest, left).await;
        match answer {
            Answer::Live(mut live) => {
                live.keep(rest);
                Finished::Live(live)
            }
            Answer::Page(page) => {
                let end = match page.keep {
                    Keep::Replay => Some(ClaimEnd::Complete(StoredReply {
                        status: page.status,
                        mime: page.mime.clone(),
                        body: page.body.clone(),
                    })),
                    Keep::Finished => Some(ClaimEnd::CompleteWithoutReply),
                    Keep::Failed => None,
                };
                rest.release(&self.tasks, end).await;
                Finished::Page(page)
            }
        }
    }

    async fn claim(&self, job: &Job, sends: &Sends) -> Result<Option<OpenClaim>, Page> {
        let (Some(wanted), Some(store)) = (&job.idempotency, &self.parts.replay) else {
            return Ok(None);
        };
        let scope = match &job.caller.client {
            Some(client) => format!("client:{client}"),
            None => "single".to_owned(),
        };
        let unavailable =
            || Page::claim_refused(503, "idempotency_unavailable", "Replay storage unavailable");
        let answer = store.claim(&scope, &wanted.key, &wanted.fingerprint).await;
        match answer.map_err(|_| unavailable())? {
            ClaimAnswer::Claimed(claim) => Ok(Some(OpenClaim::new(
                store.clone(),
                claim,
                sends.clone(),
                self.tasks.clone(),
                self.settings.log.clone(),
            ))),
            ClaimAnswer::Replay(reply) => {
                if wanted.recheck.as_ref().is_some_and(|allowed| !allowed(&reply.body)) {
                    let error = GatewayError {
                        code: Some(gw_types::TOOL_RESPONSE_BLOCKED.to_owned()),
                        ..GatewayError::reply_rejected("Tool response not permitted")
                    };
                    return Err(Page::error(error, &*job.shape, job.dialect, true));
                }
                Err(Page::replayed(reply))
            }
            refused @ ClaimAnswer::Refused { .. } => {
                Err(Page::unclaimed(&refused).unwrap_or_else(unavailable))
            }
        }
    }

    async fn dispatch(
        self: &Arc<Self>,
        job: &Job,
        sends: &Sends,
        rates: &mut RateHeaders,
        rest: &mut Rest,
        left: &Left,
    ) -> Answer {
        let refuse = |error| Answer::Page(Page::error(error, &*job.shape, job.dialect, false));
        // Python sends these only against an exact price.
        let family = match &job.route {
            Route::Direct(target) => Some(target.family),
            Route::Pool { targets, .. } => targets.first().map(|target| target.family),
        };
        let priced_only = match job.request.op {
            Operation::Compact => true,
            Operation::Responses => family.is_some_and(|family| family.0 == "azure"),
            _ => false,
        };
        if priced_only && !self.admitter.priced() {
            return refuse(unpriced());
        }
        match self.slot(&job.caller).await {
            Ok(slot) => rest.slot = slot,
            Err(error) => return refuse(error),
        }
        let result = self.attempts(job, (sends, left), rates, &mut rest.lease).await;
        result.unwrap_or_else(refuse)
    }

    async fn slot(&self, caller: &Caller) -> Result<Option<Slot>, GatewayError> {
        let Some(store) = &self.parts.slots else { return Ok(None) };
        let missing =
            || GatewayError::local(ErrorKind::Limit, 403, "Gateway concurrency limit unavailable");
        let client = caller.client.as_deref().ok_or_else(missing)?;
        match store.acquire(client).await {
            Ok(Some(ticket)) => Ok(Some(Slot::new(store.clone(), ticket, self.tasks.clone()))),
            Ok(None) => {
                let text = "Gateway concurrency limit exceeded";
                Err(GatewayError::limit("rate_limit_exceeded", text))
            }
            Err(StoreError::Missing) => Err(missing()),
            Err(_) => {
                let text = "Gateway concurrency unavailable";
                Err(GatewayError::local(ErrorKind::Unavailable, 503, text))
            }
        }
    }

    /// Send once, or twice if the first replica of a pool refuses with a 429 that it didn't
    /// meter. Every send is admitted by itself, so no hold ever covers two.
    async fn attempts(
        self: &Arc<Self>,
        job: &Job,
        shared: (&Sends, &Left),
        rates: &mut RateHeaders,
        lease: &mut Option<Lease>,
    ) -> Result<Answer, GatewayError> {
        let sends = shared.0;
        let (targets, group) = match &job.route {
            Route::Direct(target) => {
                let prepared = self.prepare(job, target)?;
                let single = job.hints.no_retries || target.family.0 == "anthropic_compatible";
                let send = self.plan(job, target, prepared, single, job.hints.timeout)?;
                return self.send(job, send, shared, rates, lease).await.map_err(|f| f.error);
            }
            Route::Pool { targets, group } => (targets, group),
        };
        let retryable = matches!(job.request.op, Operation::Chat | Operation::Messages);
        let retry = group.retry_on_429 && retryable && !job.hints.no_retries;
        let single =
            job.hints.no_retries || retry || group.tag.is_some() || group.pool.single_attempt();

        // All members share a provider and a model. What the first one refuses, all refuse, and
        // then neither a place in the pool nor a limit is used up.
        let first = member(targets, group, 0)?;
        let prepared = self.prepare(job, first)?;
        let tokens = group.pool.tpm_limited().then(|| rate_tokens(&prepared.call));
        let input = group
            .pool
            .input_limited()
            .then_some(())
            .and(prepared.call.full_input.or(job.full_input));
        let taken = group.pool.acquire(tokens, input, None).map_err(pool_refusal)?;
        let index = taken.index();
        *lease = Some(taken);
        let target = member(targets, group, index)?;
        let prepared = if index == 0 { prepared } else { self.prepare(job, target)? };
        let send = self.plan(job, target, prepared, single, job.hints.timeout)?;
        let deadline = Instant::now() + send.timeout;
        let failure = match self.send(job, send, shared, rates, lease).await {
            Ok(answer) => return Ok(answer),
            Err(failure) => failure,
        };
        let left = deadline.saturating_duration_since(Instant::now());
        // The members of a pool share one provider, so its advice against another try covers them.
        let refused = !failure.error.unmetered_429 || failure.error.no_retry;
        if !retry || refused || left.is_zero() {
            self.blame(lease, &failure);
            return Err(failure.error);
        }
        // Leave the first replica only once another one is taken. The client's slot stays.
        let Ok(other) = group.pool.acquire(tokens, input, Some(index)) else {
            self.blame(lease, &failure);
            return Err(failure.error);
        };
        self.blame(lease, &failure);
        let index = other.index();
        *lease = Some(other);
        let rejected = failure.error;
        let target = member(targets, group, index)?;
        let prepared = self.prepare(job, target)?;
        let send = self.plan(job, target, prepared, true, Some(left.as_secs_f64()))?;
        let before = sends.admitted();
        let result = self.send(job, send, shared, rates, lease).await;
        let reached = sends.any_since(before);
        result.map_err(|failure| {
            self.blame(lease, &failure);
            // The retry never reached a provider, for example because a limit is spent.
            if reached { failure.error } else { rejected }
        })
    }

    /// Cool the replica if this failure was its own.
    fn blame(&self, lease: &mut Option<Lease>, failure: &Failure) {
        let client = failure.source == Source::Client;
        if failure.source == Source::Local
            || !replica_failed(&failure.error, client, failure.shortened)
        {
            return;
        }
        if let Some(lease) = lease.take() {
            let now = self.settings.clock.wall();
            let after = failure.error.retry_after.as_deref();
            lease.failed(after.and_then(|text| (self.settings.retry_delay)(text, now)));
        }
    }

    fn translator(&self, job: &Job, target: &Target) -> Result<&dyn Translator, GatewayError> {
        let found = self.parts.registry.get(target.family, job.request.op);
        found.ok_or_else(|| GatewayError::unsupported("Unsupported operation for this model"))
    }

    fn prepare(&self, job: &Job, target: &Target) -> Result<Prepared, GatewayError> {
        self.translator(job, target)?.prepare(&job.request, target)
    }

    fn plan<'a>(
        &'a self,
        job: &Job,
        target: &'a Target,
        prepared: Prepared,
        single: bool,
        asked: Option<f64>,
    ) -> Result<Send_<'a>, GatewayError> {
        let own = target.timeout.as_secs_f64();
        let shorter = asked.filter(|asked| *asked < own);
        let timeout = shorter.and_then(|s| Duration::try_from_secs_f64(s).ok());
        Ok(Send_ {
            translator: self.translator(job, target)?,
            target,
            prepared,
            timeout: timeout.unwrap_or(target.timeout),
            // Without a setting, each read may take as long as the target allows a whole call.
            idle: self.settings.stream_idle.unwrap_or(target.timeout),
            single,
            shortened: shorter.is_some_and(|s| s < own.min(CONNECT_LIMIT)),
        })
    }

    /// Admit, send and settle.
    ///
    /// **The one place for the advice on a paid answer.** Once the provider has answered with
    /// success it has done the work. Whatever keeps the answer from the client after that, in any
    /// operation and format, the client must not send again.
    async fn send(
        self: &Arc<Self>,
        job: &Job,
        send: Send_<'_>,
        shared: (&Sends, &Left),
        rates: &mut RateHeaders,
        lease: &mut Option<Lease>,
    ) -> Result<Answer, Failure> {
        let mut answered = false;
        let before = shared.0.admitted();
        let result = self.send_once(job, send, shared, rates, lease, &mut answered).await;
        result.map_err(|mut failure| {
            failure.error.no_retry |= answered;
            if answered {
                failure.error.upstream_id = shared.0.upstream_id(before).map(Into::into);
            }
            failure
        })
    }

    /// `answered` is set once a success has arrived. Whatever happens in here, `held` ends
    /// exactly once.
    async fn send_once(
        self: &Arc<Self>,
        job: &Job,
        send: Send_<'_>,
        (sends, left): (&Sends, &Left),
        rates: &mut RateHeaders,
        lease: &mut Option<Lease>,
        answered: &mut bool,
    ) -> Result<Answer, Failure> {
        let Send_ { translator, target, prepared, timeout, idle, single, shortened } = send;
        let Prepared { out, call, reply: reader } = prepared;
        let admitted = self.admitter.admit(&job.caller, &call, rates).await;
        let mut held = admitted.map_err(Failure::local)?;

        let started = Instant::now();
        let deadline = started + timeout;
        let mut cx = AttemptCx::new(deadline);
        let mut fill = Fill(None);
        if let Some(cache) = &job.cache {
            // A miss may have waited for another request, inside the same time limit.
            let body = out.body.to_bytes();
            let upstream = Upstream { body: &body, model: &call.upstream_model };
            let replayed = |state, status, delivered| Outcome {
                state,
                status,
                proof: Proof::LocalReplay { delivered },
            };
            match self.or_stop(cache.acquire(upstream, deadline)).await {
                Ok(LocalAnswer::Bypass) => {}
                Ok(LocalAnswer::Miss) => fill = Fill(Some(&**cache)),
                Ok(LocalAnswer::Hit { body, delivered }) => {
                    let outcome = replayed(State::Complete, Some(200), delivered);
                    held.finish(outcome).await.map_err(Failure::local)?;
                    let mut page = Page::success(200, "application/json", body);
                    page.cached("hit");
                    return Ok(Answer::Page(page));
                }
                Err(error) => {
                    let outcome = replayed(State::Failed, error.status, 0);
                    held.finish(outcome).await.map_err(Failure::local)?;
                    return Err(Failure::local(error));
                }
            }
        }
        cx.stream_idle = call.stream.then_some(idle);
        cx.max_connects = if single { 1 } else { self.settings.max_attempts.clamp(1, 3) };
        cx.allow_recover = !single;
        cx.secrets = translator.secrets(target);
        let id = job.headers.iter().find(|(name, _)| name == "x-request-id");
        cx.request = id.map(|(_, id)| id.clone());
        let replicas = usize::from(cx.max_connects).min(1 + target.replicas.len()) - 1;
        if !target.replicas.is_empty() {
            cx.max_connects = 1;
        }
        let cx = Arc::new(cx);
        held.attach(cx.clone());
        sends.add(cx.clone());

        let stops = call.stream && !self.settings.read_on.wants(&call);
        let sent = tokio::select! {
            biased;
            () = left.told(), if stops => None,
            sent = self.transmit(job, translator, out, target, replicas, &cx) => Some(sent),
        };
        let Some(sent) = sent else {
            // Dropping the send closed its connection. The provider has the input, if anything.
            if cx.sent() == Sent::No {
                drop(held.finish(outcome_of_abandoned(Some(&cx))).await);
            } else {
                let partial = Partial::new(&call, may_reason(&job.request.text, &call));
                drop(partial.settle(held, &call).await);
            }
            return Err(Failure::local(GatewayError::transport("The client left")));
        };
        let (reply, sent) = match sent {
            Ok(accepted) => accepted,
            Err(error) => {
                let outcome = outcome_of_error(&call, &cx, &error);
                held.finish(outcome).await.map_err(Failure::local)?;
                return Err(Failure { error, source: Source::Client, shortened });
            }
        };
        *answered = true;
        let family = target.family;
        if call.stream {
            // Errors of an open body are fixed texts of the client, so the request isn't kept.
            drop(sent);
            let tools = declares_tools(&job.request);
            let (stage, watch) = Watched::new(reader.stream(&reply.head), &call, tools);
            let stage = job.shape.stream(Box::new(stage));
            let live = Live::new(
                self.clone(),
                held,
                reply.body,
                stage,
                watch,
                (Cuts::new(&call), Partial::new(&call, may_reason(&job.request.text, &call))),
                lease.take(),
            );
            let opened = live.open(deadline, started, left).await;
            return opened.map(|live| Answer::Live(Box::new(live))).map_err(|broken| {
                *lease = broken.lease;
                let source = if broken.settled {
                    Source::Local
                } else if broken.by_client {
                    Source::Client
                } else {
                    Source::Reader
                };
                Failure { error: broken.error, source, shortened }
            });
        }
        let ProviderReply { head, body } = reply;
        let read = self.read(body, &cx).await;
        let read = read.map_err(|error| (clean(translator, error, &sent), Source::Client));
        let done = read.and_then(|raw| {
            let reply = reader.buffered(&head, raw.clone());
            match reply {
                Ok(reply) => Ok((raw, reply)),
                Err(error) => {
                    let proof = proof_of_broken_contract(&call, &error, &raw);
                    Err((GatewayError { proof, ..error }, Source::Reader))
                }
            }
        });
        let (raw, reply) = match done {
            Ok(done) => done,
            Err((error, source)) => {
                let mut outcome = outcome_of_error(&call, &cx, &error);
                if source == Source::Reader {
                    outcome = complete_if_billed(outcome, &error, head.status);
                } else if error.kind == ErrorKind::ReplyRejected {
                    outcome.status = None; // The body was lost. Its 502 is ours.
                }
                held.finish(outcome).await.map_err(Failure::local)?;
                return Err(Failure { error, source, shortened });
            }
        };
        let elapsed = started.elapsed();
        // From here on the money is settled. Nothing below may send again.
        let unproven = matches!(reply.outcome.proof, Proof::Unknown);
        let counted = (unproven && self.admitter.counts_minutes())
            .then(|| counted_tokens(&call, &reply.body))
            .flatten();
        let settled = held.finish_counted(reply.outcome, counted).await.map_err(Failure::local)?;
        let shown = match job.shape.buffered(reply.body.clone()) {
            Ok(body) => body,
            Err(mut error) => {
                error.no_retry = true;
                error.upstream_id = cx.upstream_id().map(Into::into);
                return Ok(Answer::Page(Page::error(error, &*job.shape, job.dialect, true)));
            }
        };
        if let Some(lease) = lease
            && lease.wants_latency()
        {
            lease.observe(elapsed.as_secs_f64());
        }
        let mut page = Page::success(reply.status, reply.mime, shown);
        if fill.0.is_some() && reply.status == 200 {
            page.cached("miss");
        }
        if let Some(units) = self.settings.cost_header {
            let wire = Raw { family, body: &raw };
            if let Some(cost) = cost_header(&call, &settled, sends.admitted(), &wire, units) {
                page.headers.push(("x-litellm-response-cost".to_owned(), cost));
            }
        }
        let model = &*call.upstream_model;
        fill.done(Filled { head: &head, raw: &raw, body: &reply.body, model });
        Ok(Answer::Page(page))
    }

    /// Get a 2xx head. Another Azure replica is tried only while it is proven that nothing was
    /// sent, and a second body only after the one refusal that a translator knows how to answer.
    async fn transmit(
        &self,
        job: &Job,
        translator: &dyn Translator,
        out: Outbound,
        target: &Target,
        replicas: usize,
        cx: &AttemptCx,
    ) -> Result<(ProviderReply, Body), GatewayError> {
        let mut others = target.replicas.iter().take(replicas);
        let (mut target, mut next, mut tried) = (target, out, 0_u32);
        let mut recovered = false;
        loop {
            // Nobody would wait for the answer, and the provider may charge for it.
            if self.tasks.stopping() {
                return Err(stopping());
            }
            // Bodies are shared, so a copy costs nothing.
            let sent = next.clone();
            let result = self.or_stop(self.parts.client.send(next, target, cx)).await;
            let error = match result {
                Ok(reply) => return Ok((reply, sent.body)),
                Err(error) => error,
            };
            let mut error = error;
            if error.kind == ErrorKind::Provider {
                // Before the translator hides what quotes the request.
                error.upstream_id = cx.upstream_id().map(Into::into);
            }
            let error = clean(translator, error, &sent.body);
            if error.kind == ErrorKind::Provider
                && cx.allow_recover
                && !recovered
                && let Some(body) = translator.recover(&error, &sent.body.to_bytes())
            {
                recovered = true;
                next = Outbound { body: Body::Owned(body), ..sent };
                continue;
            }
            let unsent = error.sent == Sent::No && cx.sent() == Sent::No;
            // Python stays where it is when its own pool is full.
            if !unsent || error.message.starts_with("PoolTimeout") {
                return Err(error);
            }
            let Some(other) = others.next() else { return Err(error) };
            tried += 1;
            if timeout_at(cx.deadline, sleep(Duration::from_millis(50) * tried)).await.is_err() {
                return Err(error);
            }
            next = translator.prepare(&job.request, other)?.out;
            target = other;
        }
    }

    async fn read(
        &self,
        mut body: Box<dyn ProviderBody>,
        cx: &AttemptCx,
    ) -> Result<Bytes, GatewayError> {
        let mut first = Bytes::new();
        let mut all = Vec::new();
        loop {
            let next = timeout_at(cx.deadline, self.or_stop(body.next()));
            let Some(chunk) = next.await.unwrap_or_else(|_| Err(late()))? else { break };
            if first.is_empty() && all.is_empty() {
                first = chunk; // Most replies come in one piece and need no copy.
                continue;
            }
            if all.is_empty() {
                all = Vec::with_capacity(first.len() + chunk.len());
                all.extend_from_slice(&first);
            }
            all.extend_from_slice(&chunk);
            if all.len() > self.settings.max_reply {
                body.close().await;
                return Err(GatewayError::reply_rejected("Upstream response is too large"));
            }
        }
        body.close().await;
        Ok(if all.is_empty() { first } else { all.into() })
    }

    /// Wait for something outside the gateway, unless it is being stopped.
    pub async fn or_stop<T>(
        &self,
        wait: impl Future<Output = Result<T, GatewayError>>,
    ) -> Result<T, GatewayError> {
        tokio::select! {
            biased;
            result = wait => result,
            () = self.tasks.stopped() => Err(stopping()),
        }
    }
}

/// Tells a stream that isn't open yet that its client has left.
#[derive(Clone, Default)]
pub(crate) struct Left(Arc<(AtomicBool, Notify)>);

impl Left {
    fn tell(&self) {
        self.0.0.store(true, SeqCst);
        self.0.1.notify_one();
    }

    /// Resolves once the client has left. For one waiter.
    pub async fn told(&self) {
        while !self.0.0.load(SeqCst) {
            self.0.1.notified().await;
        }
    }
}

/// Every error that was made outside the translator passes here before anyone sees it.
fn clean(translator: &dyn Translator, error: GatewayError, sent: &Body) -> GatewayError {
    // Only a provider's own text can quote the request.
    match error.kind {
        ErrorKind::Provider => translator.withhold(error, &sent.to_bytes()),
        _ => translator.withhold(error, &[]),
    }
}

/// Tells a cache how its miss ended, whatever happens.
struct Fill<'a>(Option<&'a dyn LocalReplies>);
impl Fill<'_> {
    fn done(&mut self, reply: Filled<'_>) {
        if let Some(cache) = self.0.take() {
            cache.done(Some(reply));
        }
    }
}
impl Drop for Fill<'_> {
    fn drop(&mut self) {
        if let Some(cache) = self.0.take() {
            cache.done(None);
        }
    }
}

fn declares_tools(request: &ApiRequest) -> bool {
    ["tools", "functions"].iter().filter_map(|name| request.text.member_value(name)).any(|value| {
        gw_wire::contract::declares_tools(&gw_types::Value::Object(vec![(
            "tools".to_owned(),
            value,
        )]))
    })
}

fn member<'a>(
    targets: &'a [Target],
    group: &DeploymentGroup,
    index: usize,
) -> Result<&'a Target, GatewayError> {
    let found = group.members.get(index).and_then(|position| targets.get(*position));
    found.ok_or_else(|| {
        GatewayError::local(ErrorKind::Unavailable, 503, "Model deployment unavailable")
    })
}

fn pool_refusal(refusal: PoolRefusal) -> GatewayError {
    GatewayError {
        code: Some(refusal.code().to_owned()),
        retry_after: refusal.retry_after().map(|seconds| seconds.to_string()),
        ..GatewayError::local(ErrorKind::Limit, refusal.status(), refusal.message())
    }
}

/// The deadline passed after the provider had accepted the request.
pub(crate) fn late() -> GatewayError {
    GatewayError::reply_rejected("TimeoutError")
}

fn stopping() -> GatewayError {
    GatewayError { sent: Sent::No, ..GatewayError::transport("Gateway is stopping") }
}
