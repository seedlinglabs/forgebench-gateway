//! Stored responses, files and batches: opening them, their routes, polling, and the operator's
//! commands. The rules live in `gw-stored-responses` and `gw-batches`. Here they get their caller,
//! slot and body.

use crate::app::{Shared, Stop, bad_body, dialect, say};
use crate::auth::Accept;
use crate::managed_http::ManagedHttp;
use bytes::BytesMut;
use gw_attempts::Log;
use gw_batches::{
    Action, BatchStore, Batches, Endpoint, Limits, Rates, ReadBody, Request, RouteSettings,
    Settings, Stores,
};
use gw_http_client::Client;
use gw_http_server::{BodyError, Exchange};
use gw_policy_config::{BatchKind, Config, Route, messages};
use gw_store_sqlite::{SqliteBudget, SqliteKeys};
use gw_stored_responses::{
    Duty, OpenError, Parts, RESOURCE, Reply as StoredReply, StoredResponses,
};
use gw_types::{
    BoxFuture, Caller, Cap, ConfigError, GatewayError, HttpRequest, MinuteStore, PyStyle, Rendered,
    SlotStore, SlotTicket, StoreError, Target, Value, py_dumps,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout, timeout_at};

/// An upload has this long, and then a second more for each [`PACE`] bytes that have arrived. 4 MiB
/// may take almost five minutes, but nobody keeps a place by sending a byte now and then.
const START: Duration = Duration::from_secs(30);
const PACE: f64 = 16_384.0;
/// The same for an answer that waits for its reader, whose memory others need.
const LAST: Duration = Duration::from_secs(60);
const READING: f64 = 65_536.0;

/// What this process serves itself.
#[derive(Clone, Default)]
pub(crate) struct Objects {
    pub stored: Option<StoredResponses>,
    pub batches: Option<Batches>,
}

/// The stores that objects share with ordinary calls.
pub(crate) struct Shares {
    pub path: std::path::PathBuf,
    pub ledger_id: String,
    pub budget: Arc<SqliteBudget>,
    pub keys: Arc<SqliteKeys>,
    pub caps: HashMap<String, Arc<[Cap]>>,
    pub minutes: Option<Arc<dyn MinuteStore>>,
    pub slots: Option<Arc<dyn SlotStore>>,
}

/// The provider's address may only change in tests and lab builds.
#[derive(Clone)]
pub struct Providers {
    /// Sends for stored responses.
    pub stored: Arc<dyn gw_stored_responses::StoredClient>,
    /// Sends for files and batches.
    pub batches: Arc<dyn gw_batches::Http>,
}

impl Providers {
    /// The real provider.
    pub fn new(client: &Arc<Client>) -> Self {
        Self {
            stored: Arc::new(ManagedHttp::stored(client.clone())),
            batches: Arc::new(ManagedHttp::batches(client.clone())),
        }
    }
}

fn single<'a>(config: &'a Config, alias: &str) -> Option<&'a Target> {
    match config.routes.get(alias)? {
        Route::Single(target) => Some(target),
        Route::Pool(_) => None,
    }
}

impl Objects {
    /// Open what the policy asks for. Blocks for a moment.
    pub fn open(
        config: &Config,
        shares: &Shares,
        providers: &Providers,
        log: &Log,
    ) -> Result<Self, ConfigError> {
        let mut objects = Self::default();
        if config.managed.stored.is_some() {
            objects.stored = Some(open_stored(config, shares, providers, log)?);
        }
        if config.managed.batches.is_some() {
            objects.batches = Some(open_batches(config, shares, providers, log)?);
        }
        Ok(objects)
    }

    /// Poll the batches that run at the provider.
    pub fn start(&self) {
        if let Some(batches) = self.batches.clone() {
            tokio::spawn(async move { batches.poll().await });
        }
    }

    /// No more polls, then wait for what is at work. Call it before the budget closes. False if
    /// something still ran at the end. Its money stays held.
    pub async fn stop(&self, limit: Duration) -> bool {
        if let Some(batches) = &self.batches {
            batches.stop();
        }
        let idle = async {
            if let Some(stored) = &self.stored {
                stored.idle().await;
            }
            if let Some(batches) = &self.batches {
                batches.idle().await;
            }
        };
        timeout(limit, idle).await.is_ok()
    }
}

/// Why the encrypted tables of a ledger can't be opened. `key` is the setting with their key.
pub(crate) fn foreign(key: &str) -> String {
    format!("{} Also check that {key} is the key it was first used with.", messages::RESOURCES)
}

fn open_stored(
    config: &Config,
    shares: &Shares,
    providers: &Providers,
    log: &Log,
) -> Result<StoredResponses, ConfigError> {
    let missing = || ConfigError("Expected managed stored response aliases".to_owned());
    let (stored, budget) =
        (config.managed.stored.clone(), config.budget.as_ref().ok_or_else(missing)?);
    let stored = stored.ok_or_else(missing)?;
    let targets = stored.routes.keys().filter_map(|alias| {
        let target = single(config, alias)?;
        Some((alias.clone(), target.clone()))
    });
    let parts = Parts {
        targets: targets.collect(),
        config: stored,
        budget: shares.budget.clone(),
        caps: shares.caps.clone(),
        membership: budget.membership.clone(),
        keys: shares.keys.clone(),
        access: Arc::new(config.access.clone()),
        tool_aliases: config.tools.allowed.keys().cloned().collect(),
        minutes: shares.minutes.clone(),
        slots: shares.slots.clone(),
        client: providers.stored.clone(),
        log: log.clone(),
    };
    StoredResponses::open(&shares.path, &shares.ledger_id, parts).map_err(|error| match error {
        OpenError::Ledger => ConfigError(foreign("FORGEBENCH_STORED_RESPONSES_KEY")),
        OpenError::Config => ConfigError(error.to_string()),
    })
}

fn open_batches(
    config: &Config,
    shares: &Shares,
    providers: &Providers,
    log: &Log,
) -> Result<Batches, ConfigError> {
    let missing =
        || ConfigError("Managed batches require a supported single direct OpenAI target".into());
    let (batches, budget) = (config.managed.batches.as_ref(), config.budget.as_ref());
    let (batches, budget) = (batches.ok_or_else(missing)?, budget.ok_or_else(missing)?);
    let routes = batches.routes.iter().map(|(alias, route)| {
        let endpoint = match route.kind {
            BatchKind::Chat => Endpoint::Chat,
            BatchKind::Embeddings => Endpoint::Embeddings,
        };
        Some(RouteSettings {
            alias: alias.clone(),
            target: single(config, alias).filter(|target| target.model == route.model)?.clone(),
            endpoint,
            rates: Rates::new(route.input, route.output)?,
            strict: route.strict,
        })
    });
    let routes = routes.collect::<Option<Vec<_>>>().ok_or_else(missing)?;
    let whole = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
    let (access, tools) = (config.access.clone(), config.tools.allowed.clone());
    let settings = Settings {
        routes,
        limits: Limits {
            max_file_bytes: whole(batches.max_file_bytes),
            max_lines: whole(batches.max_lines),
        },
        poll_seconds: batches.poll_seconds,
        caps: shares.caps.clone(),
        teams: budget.membership.clone().into_iter().collect(),
        // A batch can't enforce tool rules.
        allowed: Arc::new(move |caller, alias, endpoint| {
            access.member_refusal(caller, endpoint.path()).is_none()
                && !tools.contains_key(alias)
                && access.model_allowed(caller, alias)
        }),
        storage_key: batches.key.clone(),
        log: log.clone(),
    };
    let store = BatchStore::open(&shares.path, &shares.ledger_id, batches.key.expose())
        .map_err(|_| ConfigError(foreign("FORGEBENCH_BATCH_STORAGE_KEY")))?;
    let stores = Stores {
        store: Arc::new(store),
        keys: shares.keys.clone(),
        budget: shares.budget.clone(),
        minutes: shares.minutes.clone(),
        http: providers.batches.clone(),
    };
    Batches::new(settings, stores).ok_or_else(missing)
}

/// `ledger batches`: run one command of `gw_batches::reconcile` with the configuration of this
/// environment. `None` for every failure, as Python says no more either. Nothing is polled.
pub fn reconcile_batches(command: &str, input: &[u8], env: gw_cli::Env<'_>) -> Option<String> {
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().ok()?;
    let done = runtime.block_on(async {
        let config = gw_policy_config::load(&|name| env(name)).ok()?;
        let log: Log = Arc::new(|line| eprintln!("{line}"));
        let batches = crate::build::batches(&config, &log)?;
        let answer = gw_batches::reconcile::run(&batches, command, input).await.ok();
        batches.idle().await;
        answer
    });
    runtime.shutdown_timeout(Duration::from_secs(1));
    py_dumps(&done?, PyStyle::Default).ok()
}

/// One client's place under `client_concurrency` and `team_concurrency`. Returned in the
/// background if its request is dropped.
struct Slot(Arc<dyn SlotStore>, Option<SlotTicket>);
impl Slot {
    async fn release(mut self) {
        if let Some(ticket) = self.1.take() {
            self.0.release(ticket).await;
        }
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        let runtime = tokio::runtime::Handle::try_current();
        if let (Some(ticket), Ok(runtime)) = (self.1.take(), runtime) {
            let store = self.0.clone();
            runtime.spawn(async move { store.release(ticket).await });
        }
    }
}

/// A body that has to arrive at a reasonable pace.
struct Paced<'a> {
    out: &'a mut dyn Exchange,
    gone: bool,
}

impl ReadBody for Paced<'_> {
    fn read_body(&mut self, limit: u64) -> BoxFuture<'_, Result<bytes::Bytes, u16>> {
        Box::pin(async move {
            if self.out.body_length().is_some_and(|length| length > limit) {
                return Err(413);
            }
            let (start, mut body) = (Instant::now(), BytesMut::new());
            loop {
                let due = start + START + Duration::from_secs_f64(body.len() as f64 / PACE);
                match timeout_at(due, self.out.next_body()).await {
                    Err(_) => return Err(408),
                    Ok(Ok(None)) => return Ok(body.freeze()),
                    Ok(Ok(Some(piece))) if (body.len() + piece.len()) as u64 > limit => {
                        return Err(413);
                    }
                    Ok(Ok(Some(piece))) => body.extend_from_slice(&piece),
                    Ok(Err(error)) => {
                        self.gone = error == BodyError::Gone;
                        return Err(error.refusal().map_or(400, |(status, _)| status));
                    }
                }
            }
        })
    }
}

pub(crate) fn page(reply: StoredReply) -> Stop {
    let StoredReply { status, headers, body } = reply;
    Stop::Say(Rendered { status, headers, body })
}

/// The ID in the path of one stored response. `input_tokens` and `compact` are operations.
fn response_id(route: &str) -> Option<&str> {
    let id = route.strip_prefix("/v1/responses/")?;
    let is_id = !id.is_empty() && !id.contains('/') && id != "input_tokens" && id != "compact";
    is_id.then_some(id)
}

/// Like `quote` with the characters that Starlette leaves alone in a location.
fn quoted(url: &str) -> String {
    let kept = |b: u8| b.is_ascii_alphanumeric() || b"-._~:/%#?=@[]!$&'()*+,;".contains(&b);
    let mut out = String::with_capacity(url.len());
    for byte in url.bytes() {
        if kept(byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl Shared {
    /// A route of stored responses, files or batches. `None` if the path is something else.
    pub(crate) async fn object(
        &self,
        req: &mut HttpRequest,
        route: &str,
        out: &mut dyn Exchange,
    ) -> Option<Result<(), Stop>> {
        let is = |start: &str| route == start || route.starts_with(&format!("{start}/"));
        let (batches, stored) = (is("/v1/files") || is("/v1/batches"), is("/v1/responses"));
        if !batches && !stored {
            return None;
        }
        let managed = &self.config.managed;
        let elsewhere = if batches {
            managed.shared_batches.is_some()
                || managed.batches.is_some() && self.objects.batches.is_none()
        } else {
            managed.stored.is_some() && self.objects.stored.is_none()
        };
        if elsewhere {
            return Some(Err(Stop::Python("managed_objects")));
        }
        if let Some(batches) = &self.objects.batches
            && let Some(action) = Action::read(&req.method, route)
        {
            return Some(match action {
                Some(action) => self.batch(batches, action, req, out).await,
                // Starlette names the first method that was registered.
                None if route.ends_with("/cancel") => {
                    self.wrong_method("POST", dialect(req, route))
                }
                None => self.wrong_method("GET", dialect(req, route)),
            });
        }
        if let (Some(objects), Some(id)) = (&self.objects.stored, response_id(route)) {
            if !matches!(&*req.method, "GET" | "DELETE") {
                return Some(self.wrong_method("DELETE", dialect(req, route)));
            }
            let id = id.to_owned();
            return Some(self.response(objects, id, req, out).await);
        }
        Some(Err(self.no_object(req, route)))
    }

    /// An unknown path near these routes. With one last slash too many, it is a redirect.
    fn no_object(&self, req: &HttpRequest, route: &str) -> Stop {
        if self.owner.attached() {
            return Stop::Python("route");
        }
        let short = route.trim_end_matches('/');
        let known = short == "/v1/responses"
            || self.objects.batches.is_some() && Action::read("GET", short).is_some()
            || self.objects.stored.is_some() && response_id(short).is_some()
            || matches!(short, "/v1/responses/input_tokens" | "/v1/responses/compact");
        if short == route || !known {
            return Stop::Refuse(GatewayError::not_found("Not Found"));
        }
        let host = req.header_values("host").next().map(|host| String::from_utf8_lossy(host));
        let query = req.query.as_ref().map_or(String::new(), |query| format!("?{query}"));
        let at = quoted(&format!("http://{}{short}{query}", host.unwrap_or_default()));
        Stop::Say(Rendered {
            status: 307,
            headers: vec![("location", at)],
            body: bytes::Bytes::new(),
        })
    }

    async fn response(
        &self,
        stored: &StoredResponses,
        id: String,
        req: &mut HttpRequest,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        let caller = self.authenticate(req, Accept::Usual, RESOURCE).await?;
        if self.config.access.lacks_team(&caller) {
            let text = "Gateway team membership unavailable";
            return Err(GatewayError::permission(text).into());
        }
        // Any body is refused, so its first piece is enough.
        while let Some(piece) = out.next_body().await.map_err(bad_body)? {
            if !piece.is_empty() {
                req.body = piece;
                break;
            }
        }
        Err(page(stored.resource(req.clone(), caller, id).await))
    }

    /// What `POST /v1/responses` does beside the stateless call. Nothing if it is one.
    pub(crate) async fn create_stored(
        &self,
        req: &HttpRequest,
        caller: &Caller,
        body: &Value,
    ) -> Result<(), Stop> {
        let Some(stored) = &self.objects.stored else { return Ok(()) };
        match stored.duty(body) {
            Duty::Pass => Ok(()),
            Duty::Refuse(reply) => Err(page(reply)),
            Duty::Serve => {
                Err(page(stored.create(req.clone(), caller.clone(), body.clone()).await))
            }
        }
    }

    async fn batch(
        &self,
        batches: &Batches,
        action: Action,
        req: &mut HttpRequest,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        let caller = self.authenticate(req, Accept::Usual, action.operation()).await?;
        let slot = match &self.slots {
            None => Ok(None),
            Some(slots) => {
                match slots.acquire(caller.client.as_deref().unwrap_or_default()).await {
                    Ok(Some(ticket)) => Ok(Some(Slot(slots.clone(), Some(ticket)))),
                    Ok(None) => Err(429),
                    Err(StoreError::Missing) => Err(403),
                    Err(_) => Err(503),
                }
            }
        };
        let reply = match slot {
            Err(status) => gw_batches::Reply::error(&gw_batches::Error::Refused(status, None)),
            Ok(slot) => {
                let request =
                    Request { action, query: req.query.clone(), headers: req.headers.clone() };
                let mut body = Paced { out: &mut *out, gone: false };
                let reply = batches.serve(request, &caller, &mut body).await;
                let gone = body.gone;
                if let Some(slot) = slot {
                    slot.release().await;
                }
                if gone {
                    return Err(Stop::Gone);
                }
                reply
            }
        };
        let page = Rendered {
            status: reply.status,
            headers: reply.headers.clone(),
            body: reply.body.clone(),
        };
        // `reply` counts the memory. If the reader is too slow, the server closes the connection.
        let limit = LAST + Duration::from_secs_f64(reply.body.len() as f64 / READING);
        let _ = timeout(limit, say(out, page)).await;
        drop(reply);
        Ok(())
    }
}
