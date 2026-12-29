//! The request pipeline. **Its order is a contract**: it decides which of two errors a client sees
//! and what is charged. Its steps have numbers. The last ones, from
//! admission to the answer, belong to [`gw_attempts`].

use crate::auth::{Accept, Keys, granted};
use crate::caches::{Caches, Free};
use crate::checks::{self, Sent};
use crate::failures::Noted;
use crate::managed::Objects;
use crate::memory::{Memory, Room};
use crate::owner::{Needs, Ownership};
use crate::searches;
use crate::shape::{Bridged, Layers, check_reply};
use crate::translators::CONVERTED;
use crate::watched::Watched;
use bytes::{Bytes, BytesMut};
use gw_attempts::{Attempts, ClientHints, Idempotency, Job, Recheck, Route, fingerprint};
use gw_bridges::google::{self, Method};
use gw_discovery::{Discovery, Metrics, MetricsAccess};
use gw_http_server::{BodyError, Bridge, Exchange, Service};
use gw_policy_config::{Config, KeySource};
use gw_policy_rules::{DeploymentGroup, requires_single_deployment};
use gw_prov_openai::HideUsage;
use gw_store_valkey_money as money;
use gw_types::{
    ApiRequest, BoxFuture, BudgetStore, Caller, Clock, Dialect, ErrorKind, GatewayError,
    HttpRequest, JsonText, MinuteStore, Operation, Owner, Rendered, SlotStore, Target, Upload,
    Value, render,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

/// The gateway behind the HTTP server.
#[derive(Clone)]
pub struct App(pub(crate) Arc<Shared>);

pub(crate) struct Shared {
    pub attempts: Attempts,
    pub discovery: Discovery,
    pub keys: Keys,
    pub bridge: Option<Bridge>,
    pub owner: Ownership,
    pub caches: Caches,
    pub objects: Objects,
    pub slots: Option<Arc<dyn SlotStore>>,
    pub minutes: Option<Arc<dyn MinuteStore>>,
    pub ledger: Option<Arc<dyn BudgetStore>>,
    pub valkey: Option<Arc<money::Client>>,
    /// An idempotency store is configured.
    pub replays: bool,
    pub pools: HashMap<String, Vec<Arc<DeploymentGroup>>>,
    pub targets: HashMap<String, Arc<[Target]>>,
    pub counter: Option<Arc<gw_size::TokenCounter>>,
    pub metrics: Option<(Arc<Metrics>, MetricsAccess)>,
    pub clock: Arc<dyn Clock>,
    pub max_body: u64,
    /// What all bodies together may take.
    pub memory: Arc<Memory>,
    /// Clients can't name their own identity in a body.
    pub limited_clients: bool,
    pub max_upload: usize,
    /// Lines for the operator.
    pub log: gw_attempts::Log,
    pub config: Config,
}

/// What a request ends with before anything was sent for it.
pub(crate) enum Stop {
    /// Refuse, in the client's format.
    Refuse(GatewayError),
    /// A finished response.
    Say(Rendered),
    /// Python serves it.
    Python(&'static str),
    /// The client left.
    Gone,
}

impl From<GatewayError> for Stop {
    fn from(error: GatewayError) -> Self {
        Self::Refuse(error)
    }
}

impl From<gw_discovery::Refusal> for Stop {
    fn from(refusal: gw_discovery::Refusal) -> Self {
        if refusal.headers.is_empty() {
            return Self::Refuse(refusal.error);
        }
        Self::Say(refusal.render(Dialect::OpenAi))
    }
}

pub(crate) fn bad_body(error: BodyError) -> Stop {
    match error.refusal() {
        Some((status, text)) => Stop::Refuse(GatewayError::local(ErrorKind::Request, status, text)),
        None => Stop::Gone,
    }
}

/// The whole body, with `room` for it. Refused before it is read if there is none.
pub(crate) async fn body(
    room: &Arc<Room>,
    limit: u64,
    out: &mut dyn Exchange,
) -> Result<Result<Bytes, BodyError>, GatewayError> {
    if let Some(length) = out.body_length() {
        if length <= limit {
            room.hold(length, 0)?;
        }
        return Ok(out.read_body(limit).await.map(|body| room.keep(body)));
    }
    // Nobody knows how long this gets.
    let mut whole = BytesMut::new();
    loop {
        let piece = match out.next_body().await {
            Ok(Some(piece)) => piece,
            Ok(None) => return Ok(Ok(room.keep(whole.freeze()))),
            Err(error) => return Ok(Err(error)),
        };
        let length = whole.len() + piece.len();
        if length as u64 > limit {
            return Ok(Err(BodyError::TooLarge));
        }
        if length > whole.capacity() {
            let size = (length.max(32 << 10) as u64 * 2).min(limit);
            room.hold(size, 0)?;
            whole.reserve(usize::try_from(size).unwrap_or(length) - whole.len());
        }
        whole.extend_from_slice(&piece);
    }
}

pub(crate) fn no_model() -> GatewayError {
    GatewayError {
        code: Some("model_not_found".to_owned()),
        param: Some("model"),
        ..GatewayError::not_found("Model is not configured")
    }
}

/// The path of each operation, which is also its name in grants.
pub(crate) const PATHS: [(&str, Operation); 15] = [
    ("/v1/chat/completions", Operation::Chat),
    ("/v1/messages", Operation::Messages),
    ("/v1/responses", Operation::Responses),
    ("/v1/embeddings", Operation::Embeddings),
    ("/v1/messages/count_tokens", Operation::CountTokens),
    ("/v1/responses/input_tokens", Operation::InputTokens),
    ("/v1/responses/compact", Operation::Compact),
    ("/v1/rerank", Operation::Rerank),
    ("/v1/moderations", Operation::Moderations),
    ("/v1/ocr", Operation::Ocr),
    ("/v1/audio/speech", Operation::Speech),
    ("/v1/audio/transcriptions", Operation::Transcriptions),
    ("/v1/audio/translations", Operation::Translations),
    ("/v1/images/generations", Operation::ImageGenerations),
    ("/v1/images/edits", Operation::ImageEdits),
];

const CHAT: &str = "/v1/chat/completions";

pub(crate) fn operation(path: &str) -> Option<(&'static str, Operation)> {
    PATHS.iter().find(|(known, _)| *known == path).copied()
}

/// Our name for a route that calls a model or an object. `None` for lists and unknown paths, which
/// anybody can ask for without end.
fn call_name(req: &HttpRequest, route: &str) -> Option<&'static str> {
    if let Some((path, _)) = operation(route) {
        return Some(path);
    }
    match google::route(&req.method, route) {
        Some(google::Route::Call(method, _)) => Some(method.grant()),
        Some(_) => None,
        None => crate::answers::object(route),
    }
}

pub(crate) fn has_query(req: &HttpRequest) -> bool {
    req.query.as_deref().is_some_and(|query| !query.is_empty())
}

/// The format of refusals. Python looks at the path and at one header.
pub(crate) fn dialect(req: &HttpRequest, route: &str) -> Dialect {
    if google::route(&req.method, route).is_some() {
        return Dialect::Google;
    }
    let messages = matches!(route, "/v1/messages" | "/v1/messages/count_tokens");
    if messages || req.header_values("anthropic-version").next().is_some() {
        return Dialect::Anthropic;
    }
    Dialect::OpenAi
}

pub(crate) async fn say(out: &mut dyn Exchange, page: Rendered) {
    let mut headers: Vec<(String, String)> =
        page.headers.into_iter().map(|(name, value)| (name.to_owned(), value)).collect();
    if page.status != 307 && !headers.iter().any(|(name, _)| name == "content-type") {
        headers.push(("content-type".to_owned(), "application/json".to_owned()));
    }
    let _ = out.buffered(page.status, headers, page.body).await;
}

impl Service for App {
    fn call<'a>(&'a self, req: HttpRequest, exchange: &'a mut dyn Exchange) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let route = exchange.route().to_owned();
            let call = call_name(&req, &route);
            let watch = self.0.metrics.as_ref().and_then(|(m, _)| m.watch(&req.method, &route));
            let mut noted = Noted::new(exchange);
            match watch {
                Some(watch) => {
                    let mut watched = Watched::new(&mut noted, watch);
                    self.0.answer(req, &route, &mut watched).await;
                }
                None => self.0.answer(req, &route, &mut noted).await,
            }
            if let Some(line) = call.and_then(|call| noted.line(call)) {
                (self.0.log)(&line);
            }
        })
    }
}

impl App {
    /// Requests, streams and settlements that still run.
    pub fn running(&self) -> usize {
        self.0.attempts.running()
    }

    /// Holds so far and how they ended.
    pub fn counts(&self) -> gw_attempts::Counts {
        self.0.attempts.counts()
    }

    /// Requests that went to Python, by reason.
    pub fn bridged(&self) -> Vec<(&'static str, u64)> {
        self.0.owner.counts()
    }

    /// Whether every request goes to Python, so that this process is no use without it.
    pub(crate) fn needs_python(&self) -> bool {
        self.0.owner.attached() && self.0.owner.whole().is_some()
    }

    /// Begin the work that no request asks for. Call it once, inside the runtime.
    pub fn start(&self) {
        self.0.objects.start();
    }

    /// Settle what is open and close the stores. The server must have stopped before.
    /// False if something still ran at the end. Its hold then stays pending.
    pub async fn shutdown(&self, grace: Duration, limit: Duration) -> bool {
        // Objects first, because their settlements need the ledger too.
        let (objects, attempts) = tokio::join!(
            self.0.objects.stop(grace + limit),
            self.0.attempts.shutdown(grace, limit)
        );
        let idle = objects && attempts;
        if let Some(ledger) = &self.0.ledger {
            ledger.close(limit).await;
        }
        if let Some(valkey) = &self.0.valkey {
            valkey.close();
        }
        idle
    }
}

/// Everything known about one inference request once its body is read.
struct Asked<'a> {
    req: &'a HttpRequest,
    caller: Caller,
    /// The route as grants name it.
    path: &'static str,
    /// What the client called. `None` on a Google route.
    op: Option<Operation>,
    google: Option<(Method, String)>,
    unversioned: bool,
}

impl Shared {
    async fn answer(&self, mut req: HttpRequest, route: &str, out: &mut dyn Exchange) {
        let mut stop = match self.route(&mut req, route, out).await {
            Ok(()) => return,
            Err(stop) => stop,
        };
        if matches!(stop, Stop::Python(_))
            && let Err(refused) = self.known_here(&mut req, route, out).await
        {
            stop = refused;
        }
        match stop {
            Stop::Refuse(error) => {
                let mut page = render(&error, dialect(&req, route));
                if error.message == "Model is not configured"
                    && req.method == "GET"
                    && route == "/v1/model/info"
                {
                    page.headers.push(("cache-control", "private, no-store".to_owned()));
                }
                say(out, page).await;
            }
            Stop::Say(page) => say(out, page).await,
            Stop::Python(reason) => self.forward(&req, reason, out).await,
            Stop::Gone => {}
        }
    }

    /// Python has a registry of its own, and nobody who confirms a revocation has asked it. So with
    /// external keys, a request that no route has checked needs a key of this process too, before
    /// its body and after it. Python still decides what the key may do.
    async fn known_here(
        &self,
        req: &mut HttpRequest,
        route: &str,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        let external = matches!(self.config.auth.source, KeySource::External);
        // Routes read a body only after they have checked the key, and check it again then.
        // Python's metrics have a token of their own.
        if !external || self.bridge.is_none() || !req.body.is_empty() || route == "/metrics" {
            return Ok(());
        }
        let google = route.starts_with("/v1beta/");
        let accept = if google { Accept::Google } else { Accept::Usual };
        let caller = self.keys.caller(req, accept, &*self.clock).await?;
        if out.body_length() == Some(0) {
            return Ok(());
        }
        let room = self.memory.open(caller.client.as_deref());
        req.body = body(&room, self.max_body, out).await?.map_err(bad_body)?;
        if self.keys.caller(req, accept, &*self.clock).await? != caller {
            return Err(GatewayError::permission("Gateway grant changed during upload").into());
        }
        Ok(())
    }

    async fn forward(&self, req: &HttpRequest, reason: &str, out: &mut dyn Exchange) {
        match &self.bridge {
            Some(bridge) => {
                self.owner.count(reason);
                bridge.forward(req, out).await;
            }
            None => {
                let text = "This gateway build does not serve this operation";
                let error = GatewayError::local(ErrorKind::Unavailable, 503, text);
                let page = render(&error, dialect(req, out.route()));
                say(out, page).await;
            }
        }
    }

    /// Step 1: match the route.
    async fn route(
        &self,
        req: &mut HttpRequest,
        route: &str,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        // Quotes, token counts and lists too: they use up minutes and slots, and a counter in memory
        // belongs to one process.
        if let Some(reason) = self.owner.whole() {
            return Err(Stop::Python(reason));
        }
        if let Some((path, op)) = operation(route) {
            if req.method != "POST" {
                return self.wrong_method("POST", dialect(req, route));
            }
            let unversioned = route.starts_with("/v1/") && !req.path.starts_with("/v1/");
            let caller = self.authenticate(req, Accept::Usual, path).await?;
            return self.invoke(req, caller, path, Some(op), None, unversioned, out).await;
        }
        if let Some(found) = google::route(&req.method, route) {
            return match found {
                google::Route::Call(method, alias) => {
                    let caller = self.google_caller(req, method.grant()).await?;
                    let google = Some((method, alias));
                    self.invoke(req, caller, method.grant(), None, google, false, out).await
                }
                google::Route::List => {
                    let caller = self.google_caller(req, "/v1beta/models").await?;
                    self.google_models(&caller, req, None)
                }
                google::Route::Get(alias) => {
                    let caller = self.google_caller(req, "/v1beta/models/{model:path}").await?;
                    self.google_models(&caller, req, Some(&alias))
                }
            };
        }
        match self.object(req, route, out).await {
            Some(done) => done,
            None => self.local(req, route, out).await,
        }
    }

    pub(crate) fn wrong_method(&self, allowed: &str, dialect: Dialect) -> Result<(), Stop> {
        let error = GatewayError::local(ErrorKind::Request, 405, "Method Not Allowed");
        let mut page = render(&error, dialect);
        page.headers.push(("allow", allowed.to_owned()));
        Err(Stop::Say(page))
    }

    /// Step 2: who asks, and whether this route is granted.
    pub(crate) async fn authenticate(
        &self,
        req: &HttpRequest,
        accept: Accept,
        grant: &str,
    ) -> Result<Caller, GatewayError> {
        let caller = self.keys.caller(req, accept, &*self.clock).await?;
        granted(&self.config.access, &caller, grant)?;
        Ok(caller)
    }

    /// A stalled upload can outlive the grant that was checked at the headers.
    pub(crate) async fn still_granted(
        &self,
        req: &HttpRequest,
        accept: Accept,
        grant: &str,
        caller: &Caller,
    ) -> Result<(), GatewayError> {
        if self.keys.recheck() && self.authenticate(req, accept, grant).await? != *caller {
            return Err(GatewayError::permission("Gateway grant changed during upload"));
        }
        Ok(())
    }

    async fn google_caller(&self, req: &HttpRequest, grant: &str) -> Result<Caller, GatewayError> {
        google::credential(req)?;
        self.authenticate(req, Accept::Google, grant).await
    }

    fn google_models(
        &self,
        caller: &Caller,
        req: &HttpRequest,
        alias: Option<&str>,
    ) -> Result<(), Stop> {
        let access = &self.config.access;
        if access.lacks_team(caller) {
            return Err(no_team().into());
        }
        let aliases: Vec<&str> = self
            .config
            .alias_order
            .iter()
            .map(String::as_str)
            .filter(|alias| {
                !self.config.tools.allowed.contains_key(*alias)
                    && access.model_allowed(caller, alias)
                    && self.first(alias).is_some_and(|target| google_supported(alias, target))
            })
            .collect();
        let methods: Vec<Method> = Method::ALL
            .into_iter()
            .filter(|method| access.operation_refusal(caller, method.grant()).is_none())
            .collect();
        let body = match alias {
            Some(alias) => google::get_model(alias, &aliases, &methods)?,
            None => google::list_models(&aliases, &methods, req.query.as_deref())?,
        };
        Err(Stop::Say(Rendered { status: 200, headers: Vec::new(), body: body.into() }))
    }

    pub(crate) fn first(&self, alias: &str) -> Option<&Target> {
        self.targets.get(alias)?.first()
    }

    /// Steps 3 to 15, then the runner.
    #[allow(clippy::too_many_arguments)]
    async fn invoke(
        &self,
        req: &mut HttpRequest,
        caller: Caller,
        path: &'static str,
        op: Option<Operation>,
        google: Option<(Method, String)>,
        unversioned: bool,
        out: &mut dyn Exchange,
    ) -> Result<(), Stop> {
        // 3. A replayed reply would bypass every later check of the team.
        if self.config.access.lacks_team(&caller) {
            return Err(no_team().into());
        }
        // 4.
        if let Some(op) = op {
            checks::responses_headers(op, req)?;
        }
        let stored = op == Some(Operation::Responses) && self.config.managed.stored.is_some();
        if stored && self.objects.stored.is_none() {
            return Err(Stop::Python("managed_objects"));
        }
        // 5.
        let (text, upload) = self.read(req, &caller, op, out).await?;
        if stored && text.value().as_object().is_none() {
            return Err(GatewayError::request("Expected JSON").into());
        }
        // 6.
        let accept = if google.is_some() { Accept::Google } else { Accept::Usual };
        self.still_granted(req, accept, path, &caller).await?;
        let asked = Asked { req, caller, path, op, google, unversioned };
        let job = self.check(asked, text, upload, out).await?;
        // Python won't be asked any more. A long stream must not keep its request in memory.
        req.body = Bytes::new();
        let costs = self.config.budget.as_ref().is_some_and(|budget| budget.response_cost_header);
        if job.cache.is_some() && costs {
            self.attempts.serve(job, &mut Free(out)).await;
        } else {
            self.attempts.serve(job, out).await;
        }
        Ok(())
    }

    /// Read and parse the body. It stays in `req`, in case Python has to serve the request.
    async fn read(
        &self,
        req: &mut HttpRequest,
        caller: &Caller,
        op: Option<Operation>,
        out: &mut dyn Exchange,
    ) -> Result<(JsonText, Option<Upload>), Stop> {
        let kind = || req.header_values("content-type").next().cloned().unwrap_or_default();
        let form = match op {
            Some(Operation::Transcriptions | Operation::Translations) => Some((kind(), true)),
            Some(Operation::ImageEdits) => Some((kind(), false)),
            _ => None,
        };
        let limit = match &form {
            // One byte more, so that the form's own check gives the refusal.
            Some((_, true)) => self.max_body.min(self.max_upload as u64 + 1),
            _ => self.max_body,
        };
        let room = self.memory.open(caller.client.as_deref());
        let body = body(&room, limit, out).await?;
        let empty = || JsonText::client(Bytes::from_static(b"{}"));
        let unreadable = || GatewayError::request("Expected JSON");
        if let Some((kind, audio)) = form {
            let too_large = || GatewayError::local(ErrorKind::Request, 413, "Upload too large");
            let body = body.map_err(|error| match error {
                BodyError::TooLarge => too_large().into(),
                other => bad_body(other),
            })?;
            req.body = body.clone();
            let upload = if audio {
                gw_prov_media::upload::audio(&kind, &body, self.max_upload)?
            } else {
                gw_prov_media::upload::images(&kind, &body)?
            };
            return Ok((empty().map_err(|_| unreadable())?, Some(upload)));
        }
        let body = body.map_err(bad_body)?;
        req.body = body.clone();
        let length = body.len();
        let text = JsonText::client_within(body, room.most_values());
        let text = text.map_err(|error| match error.too_many() {
            // With its tree it could take more than all that this client may use.
            true => bad_body(BodyError::TooLarge),
            false => unreadable().into(),
        })?;
        room.hold(length as u64, text.values())?;
        Ok((text, None))
    }

    async fn check(
        &self,
        asked: Asked<'_>,
        text: JsonText,
        upload: Option<Upload>,
        out: &mut dyn Exchange,
    ) -> Result<Job, Stop> {
        let Asked { req, caller, path, op, google, unversioned } = asked;
        let (access, tools) = (&self.config.access, &self.config.tools);
        let headers = checks::text_headers(req);
        let sent = Sent { headers: &headers, query: has_query(req) };

        // 7. Google requests become Chat.
        let mut request = match &google {
            Some((method, alias)) => {
                google::google_to_chat(*method, alias, req.query.as_deref(), &text)?
            }
            None => {
                let named = match &upload {
                    Some(upload) => gw_prov_media::upload::alias(upload).map(str::to_owned),
                    None => text.member_value("model").and_then(|m| m.as_str().map(str::to_owned)),
                };
                let alias = named.ok_or_else(|| GatewayError::request("Expected a model"))?;
                let kept = |name: &str| {
                    name.eq_ignore_ascii_case("anthropic-version")
                        || name.eq_ignore_ascii_case("anthropic-beta")
                };
                ApiRequest {
                    op: op.unwrap_or(Operation::Chat),
                    alias: alias.into(),
                    stream: text.member_value("stream") == Some(Value::Bool(true)),
                    text,
                    upload,
                    headers: headers.iter().filter(|(name, _)| kept(name)).cloned().collect(),
                }
            }
        };
        let alias = request.alias.clone();

        // 8. Unknown and forbidden look the same.
        let target = self.first(&alias).filter(|_| access.model_allowed(&caller, &alias));
        let target = target.ok_or_else(no_model)?;
        let family = target.family;
        let via_chat = op == Some(Operation::Messages) && tools.messages_via_chat.contains(&*alias);
        let replay = self.replays && sent.has("idempotency-key");
        let needs = Needs { google: google.is_some(), replay };
        let sends_as = if via_chat { Operation::Chat } else { request.op };
        if let Owner::Python { reason } =
            self.owner.decide(&alias, sends_as, via_chat, request.stream, needs)
        {
            return Err(Stop::Python(reason));
        }

        // 9. Messages for a Chat provider.
        let original = request.text.clone();
        let forbidden = tools.no_search.covers(caller.client.as_deref(), &alias);
        let mut removed = false;
        if forbidden && let Some(text) = searches::without(&request.text, family, &target.model)? {
            request.text = text;
            removed = true;
            // Without the client's name, as in every line.
            (self.log)(&format!("Took a forbidden web search out of a request for {alias}"));
        }
        if via_chat {
            granted(access, &caller, CHAT)?;
            gw_prov_messages::require_plain_messages(
                "Messages translation",
                sent.headers,
                sent.query,
            )?;
            request = gw_bridges::messages_to_chat(&request)
                .map_err(|error| Stop::Say(gw_bridges::messages_error(&error)))?;
            request.headers.push((CONVERTED.to_owned(), String::new()));
        }
        out.granted_alias(&alias);

        // 10 and 11.
        let offered = checks::offered(tools, op, &sent, &request, family.0, via_chat)?;
        if google.is_some() && !google_supported(&alias, target) {
            return Err(no_model().into());
        }
        let pool = self.pools.get(&*alias);
        checks::supported(
            op.unwrap_or(Operation::Chat),
            &sent,
            &request.text,
            target,
            pool.is_some(),
            unversioned,
        )?;
        // Creating or continuing a stored response never reaches replay.
        if op == Some(Operation::Responses) && self.objects.stored.is_some() {
            self.create_stored(req, &caller, &request.text.value()).await?;
        }

        // 13. The original decides whether two requests are the same, except for these two fields.
        let mut identity = original;
        if op == Some(Operation::Chat) {
            request.text = checks::without_correlation(request.text)?;
            identity = request.text.clone();
            if let Some(text) = checks::portable(&request.text, family.0)? {
                request.text = text;
            }
        }
        // 14.
        if pool.is_some() && requires_single_deployment(request.op, &request.text.value()) {
            let text = "Provider session state requires a single deployment";
            return Err(GatewayError::request(text).into());
        }
        // 15.
        checks::operator_fields(
            &checks::names(&request),
            access.membership.is_some(),
            self.limited_clients,
        )?;

        let tag = access.routing_tag(&caller, &alias).map(str::to_owned);
        let named = named_choice(&request.text);
        let idempotency = if replay {
            let Some(op) = op.filter(|op| {
                matches!(op, Operation::Chat | Operation::Messages | Operation::Responses)
            }) else {
                let text = "Idempotency-Key requires Chat, Messages or Responses";
                return Err(GatewayError::request(text).into());
            };
            let mut parts = vec![path.into(), identity.value()];
            let versions =
                |name: &str| Value::Array(sent.all(name).into_iter().map(Value::from).collect());
            parts.push(Value::Array(if op == Operation::Messages {
                vec![versions("anthropic-version"), versions("anthropic-beta")]
            } else {
                Vec::new()
            }));
            identify(&mut parts, op, target, via_chat, offered.is_some(), tag.as_deref());
            let keys = sent.all("idempotency-key");
            Some(Idempotency {
                key: if let [key] = *keys { key.to_owned() } else { String::new() },
                fingerprint: fingerprint(parts)?,
                // The fingerprint already separates translated replies without a tool check.
                recheck: offered.clone().filter(|_| !via_chat).map(|names| recheck(op, names)),
            })
        } else {
            None
        };
        if let Some((Method::Count, _)) = &google {
            return Err(self.google_count(&caller, target, &request).await);
        }

        let route = match pool {
            None => Route::Direct(Arc::new(target.clone())),
            Some(groups) => {
                let group = groups.iter().find(|group| group.tag == tag);
                let group = group.ok_or_else(no_model)?.clone();
                let targets = self.targets.get(&*alias).cloned().ok_or_else(no_model)?;
                Route::Pool { targets, group }
            }
        };
        let bridged = match (via_chat, &google) {
            (true, _) => Bridged::Messages,
            (_, Some(_)) => Bridged::Google,
            _ => Bridged::No,
        };
        let hide =
            (op == Some(Operation::Chat) && request.stream).then(|| HideUsage::new(&request.text));
        let messages_route = matches!(op, Some(Operation::Messages | Operation::CountTokens));
        let shape = Layers {
            op: request.op,
            alias: alias.clone(),
            family,
            bridged,
            offered,
            named,
            hide,
            messages_route,
        };
        let cache = op.filter(|_| bridged == Bridged::No).and_then(|op| {
            let route = self.config.routes.get(&*alias);
            self.caches.bind(op, route, &caller, req, tools.allowed.contains_key(&*alias))
        });
        let dialect = match bridged {
            Bridged::Google => Dialect::Google,
            _ => dialect(req, path),
        };
        Ok(Job {
            caller,
            hints: ClientHints::read(&req.headers, request.stream),
            request,
            route,
            dialect,
            shape: Arc::new(shape),
            idempotency,
            cache,
            full_input: None,
            headers: if removed {
                vec![(searches::REMOVED.0.to_owned(), searches::REMOVED.1.to_owned())]
            } else {
                Vec::new()
            },
        })
    }
}

pub(crate) fn no_team() -> GatewayError {
    GatewayError::permission("Gateway concurrency limit unavailable")
}

fn google_supported(alias: &str, target: &Target) -> bool {
    let catalog = gw_policy_config::catalog();
    google::supported(alias, target.family.0, &target.model, |f, m| catalog.is_chat(f, m))
}

/// Whether the request forces one named function.
fn named_choice(text: &JsonText) -> bool {
    let choice = text.member_value("tool_choice");
    choice.as_ref().and_then(|c| c.get("type")).and_then(Value::as_str) == Some("function")
}

/// What else decides the reply to an identical body. Both halves must build the same text, or a
/// repeated call is sent and billed twice.
fn identify(
    parts: &mut Vec<Value>,
    op: Operation,
    target: &Target,
    via_chat: bool,
    restricted: bool,
    tag: Option<&str>,
) {
    let list = |items: Vec<&str>| Value::Array(items.into_iter().map(Value::from).collect());
    if via_chat {
        parts.push(list(vec!["messages_via_chat", &target.model]));
        if restricted {
            parts.push("tools_checked".into());
        }
        if let Some(tag) = tag {
            parts.push(list(vec!["routing_tag", tag]));
        }
    } else if let Some(tag) = tag {
        // Older Chat keys used the same string for this tag and for the tool check.
        if op == Operation::Chat && tag == "tools_checked" {
            parts.push(list(vec!["routing_tag", tag]));
        } else {
            parts.push(tag.into());
        }
    } else if restricted && target.family.0 == "openai_compatible" {
        parts.push(list(vec!["tools_checked"]));
    }
}

/// A stored reply can be older than today's tool policy.
fn recheck(op: Operation, offered: Arc<BTreeSet<String>>) -> Recheck {
    Arc::new(move |reply: &Bytes| {
        check_reply(op, gw_types::Family("openai"), reply.clone(), &offered, false).is_ok()
    })
}
