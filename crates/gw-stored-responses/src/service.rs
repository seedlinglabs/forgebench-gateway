//! Who may do what with a stored response, and what it costs. Ports `standalone_stored.py`.
//!
//! The order of a create never changes, and each step leaves the ledger so that the money of an
//! interrupted call can be found:
//!
//! | Step | Row | Hold | After a crash here |
//! | --- | --- | --- | --- |
//! | Reserve | `pending` | Held | Nothing was sent. Reconcile at zero |
//! | Claim | `dispatched` | Held | It may have been sent. Reconcile with the provider's record |
//! | Send | `dispatched` | Held | The same |
//! | Settle | `active` | Charged | Done. The client never learned the handle, and the row expires |

use crate::contract::{self, Wire};
use crate::headers;
use crate::history::{self, Replay};
use crate::json::{encode, fingerprint, text};
use crate::reply::{self, Accepted, Usage};
use crate::store::{Fault, Pending, Record, ResponseStore};
use crate::upstream::{Failed, StoredClient, Upstream};
use bytes::Bytes;
use gw_policy_config::{AccessPolicy, StoredConfig, StoredRoute};
use gw_store_local::RateHeaders;
use gw_store_sqlite::fernet::Fernet;
use gw_store_sqlite::{OperationWrite, SqliteBudget, SqliteKeys};
use gw_types::{
    BudgetStore, Caller, Cap, GatewayError, Hold, HttpRequest, MinuteAnswer, MinuteReceipt,
    MinuteStore, Secret, Shortage, SlotStore, SlotTicket, StoreError, Target, Units, Value, Waits,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

/// Creates.
pub const CREATE: &str = "/v1/responses";
/// Reads and deletes.
pub const RESOURCE: &str = "/v1/responses/{response_id}";

/// Receives lines for the operator. They hold attempt IDs, never clients, handles or text.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// What stored responses need from the rest of the gateway.
pub struct Parts {
    /// The aliases and the ledger key.
    pub config: StoredConfig,
    /// The provider account of each of these aliases.
    pub targets: HashMap<String, Target>,
    /// The policy's own object. Two for one file would compete for its lock.
    pub budget: Arc<SqliteBudget>,
    /// Caps by client, as for ordinary calls.
    pub caps: HashMap<String, Arc<[Cap]>>,
    /// Client to team, also if teams only share a budget. A response stays with this pair.
    pub membership: BTreeMap<String, String>,
    /// The registry that authenticates clients.
    pub keys: Arc<SqliteKeys>,
    /// Grants of the policy.
    pub access: Arc<AccessPolicy>,
    /// Aliases with tool permissions. Stored objects can't enforce those.
    pub tool_aliases: BTreeSet<String>,
    /// Minute limits, if any.
    pub minutes: Option<Arc<dyn MinuteStore>>,
    /// Concurrency limits, if any.
    pub slots: Option<Arc<dyn SlotStore>>,
    /// Sends to the provider.
    pub client: Arc<dyn StoredClient>,
    /// For the operator.
    pub log: Log,
}

/// Why the service can't start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenError {
    /// The key isn't a Fernet key, or an alias has no OpenAI target.
    Config,
    /// The ledger is missing, is another one, or was used with another key.
    Ledger,
}
impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Config => "Invalid stored response configuration",
            Self::Ledger => "Unable to open managed resource tables. Check the budget database.",
        })
    }
}
impl std::error::Error for OpenError {}

/// A complete answer.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Reply {
    /// Status.
    pub status: u16,
    /// Lowercase names.
    pub headers: Vec<(&'static str, String)>,
    /// JSON.
    pub body: Bytes,
}

/// What a `POST /v1/responses` is.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Duty {
    /// Pass it to [`StoredResponses::create`]. It must never reach idempotent replay.
    Serve,
    /// It continues a response without storing the next one. Answer this.
    Refuse(Reply),
    /// An ordinary stateless call.
    Pass,
}

struct Route {
    target: Target,
    config: StoredRoute,
    /// A record stops working if any of this changes.
    binding: String,
}

impl Route {
    /// The most it can cost.
    fn estimate(&self, wire: &Wire) -> Option<Units> {
        let input = self.config.input.max(self.config.cached_input);
        input.checked_mul(wire.prompt)?.checked_add(self.config.output.checked_mul(wire.output)?)
    }

    fn charge(&self, usage: &Usage) -> Option<Units> {
        let fresh = usage.prompt.checked_sub(usage.cached)?;
        let input = self.config.input.checked_mul(fresh)?;
        let cached = self.config.cached_input.checked_mul(usage.cached)?;
        input.checked_add(cached)?.checked_add(self.config.output.checked_mul(usage.completion)?)
    }
}

/// How a call ends without a reply.
#[derive(Clone, PartialEq, Eq, Debug)]
enum Stop {
    /// The object isn't there for this caller, or its grant is gone.
    Gone,
    Status(u16),
    /// A minute limit.
    Later(Option<u64>),
    /// The budget has no room now, or never has.
    Budget(Box<GatewayError>),
}
impl From<Fault> for Stop {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Gone => Self::Gone,
            Fault::Broken => Self::Status(503),
        }
    }
}
type Step<T> = Result<T, Stop>;

/// One request, owned, so that it outlives its connection.
struct Ask {
    request: HttpRequest,
    caller: Caller,
}

impl Ask {
    fn client(&self) -> &str {
        self.caller.client.as_deref().unwrap_or_default()
    }
}

/// The turn that a create continues.
#[derive(PartialEq, Eq)]
struct Parent {
    record: Record,
    replay: Replay,
}

/// One admitted create.
struct Admitted<'a> {
    route: &'a Route,
    hold: Hold,
    op: Pending,
    receipt: Option<MinuteReceipt>,
}

struct Inner {
    routes: HashMap<String, Route>,
    store: ResponseStore,
    credential: [u8; 32],
    parts: Parts,
    running: watch::Sender<usize>,
    waits: Waits,
}

/// Stored responses of one gateway. Cheap to clone.
///
/// Each request runs on a task of its own. A client that leaves doesn't stop it, because a
/// cancelled send would leave a hold that somebody has to reconcile.
#[derive(Clone)]
pub struct StoredResponses(Arc<Inner>);

fn respond(status: u16, body: &Value) -> Reply {
    // A checked reply can always be written.
    let body = encode(body).unwrap_or_default();
    let headers = vec![
        ("content-type", "application/json".into()),
        ("cache-control", "no-store".into()),
        ("x-should-retry", "false".into()),
    ];
    Reply { status, headers, body: body.into() }
}

fn failure(status: u16) -> Reply {
    let code = match status {
        400 => "stored_response_unsupported",
        403 => "permission_denied",
        404 => "response_not_found",
        409 => "stored_response_retry_refused",
        429 => "rate_limit_exceeded",
        _ => "stored_response_unavailable",
    };
    let error = Value::Object(vec![
        ("code".into(), code.into()),
        ("message".into(), "Stored response unavailable.".into()),
    ]);
    respond(status, &Value::Object(vec![("error".into(), error)]))
}

/// Unlike the other refusals this one says what to do.
fn no_room(why: &GatewayError) -> Reply {
    let error = Value::Object(vec![
        ("code".into(), why.code.as_deref().unwrap_or_default().into()),
        ("message".into(), (&*why.message).into()),
    ]);
    let mut reply = respond(429, &Value::Object(vec![("error".into(), error)]));
    if !why.no_retry {
        reply.headers.retain(|(name, _)| *name != "x-should-retry");
    }
    reply.headers.extend(why.retry_after.clone().map(|seconds| ("retry-after", seconds)));
    reply
}

/// The digest under which a client would have to present the ledger key.
fn credential(key: &str) -> [u8; 32] {
    Sha256::digest(key).into()
}

impl StoredResponses {
    /// Open or create the tables beside the ledger. Blocks its thread for a moment.
    ///
    /// # Errors
    /// If the key doesn't belong to this ledger. Nothing is changed then.
    pub fn open(ledger: &Path, ledger_id: &str, mut parts: Parts) -> Result<Self, OpenError> {
        let key = parts.config.key.expose();
        let cipher = Fernet::new(key).ok_or(OpenError::Config)?;
        let credential = credential(key);
        let mut routes = HashMap::new();
        for (alias, config) in std::mem::take(&mut parts.config.routes) {
            let target = parts.targets.remove(&alias).ok_or(OpenError::Config)?;
            if target.family.0 != "openai" || target.model != config.model {
                return Err(OpenError::Config);
            }
            let binding = fingerprint(&["openai", &alias, &target.model, target.key.expose()]);
            routes.insert(alias, Route { target, config, binding });
        }
        let store =
            ResponseStore::open(ledger, ledger_id, cipher).map_err(|_| OpenError::Ledger)?;
        let running = watch::channel(0).0;
        Ok(Self(Arc::new(Inner {
            routes,
            store,
            credential,
            parts,
            running,
            waits: Waits::default(),
        })))
    }

    /// What `open` would find, without changing anything. A ledger without the tables is fine.
    ///
    /// # Errors
    /// As for [`open`](Self::open).
    pub fn check(ledger: &Path, ledger_id: &str, key: &Secret) -> Result<(), OpenError> {
        let cipher = Fernet::new(key.expose()).ok_or(OpenError::Config)?;
        ResponseStore::check(ledger, ledger_id, cipher).map_err(|_| OpenError::Ledger)
    }

    /// Never accept this credential from a client, on any route.
    pub fn credential_digest(&self) -> [u8; 32] {
        self.0.credential
    }

    /// Whether an authenticated and permitted create belongs here.
    pub fn duty(&self, body: &Value) -> Duty {
        if body.get("store").is_some_and(|store| store.as_bool() != Some(false)) {
            return Duty::Serve;
        }
        let stored = text(body, "model").is_some_and(|alias| self.0.routes.contains_key(alias));
        if stored && body.get("previous_response_id").is_some() {
            return Duty::Refuse(failure(400));
        }
        Duty::Pass
    }

    /// Create a response. `body` is the strict JSON of `request`, whose caller was authenticated
    /// and may use this route and model.
    pub async fn create(&self, request: HttpRequest, caller: Caller, body: Value) -> Reply {
        let inner = self.0.clone();
        self.run(async move {
            let ask = Ask { request, caller };
            let mut rates = RateHeaders::default();
            let result = inner.slotted(&ask, inner.create(&ask, &body, &mut rates)).await;
            finish(result, &rates)
        })
        .await
    }

    /// Read a response, or delete it if the method is DELETE. `handle` is the decoded last part
    /// of the path. The caller was authenticated and has a team if the policy asks for one.
    pub async fn resource(&self, request: HttpRequest, caller: Caller, handle: String) -> Reply {
        let inner = self.0.clone();
        self.run(async move {
            let ask = Ask { request, caller };
            let mut rates = RateHeaders::default();
            let result = inner.slotted(&ask, inner.access(&ask, &handle, &mut rates)).await;
            finish(result, &rates)
        })
        .await
    }

    async fn run(&self, work: impl Future<Output = Reply> + Send + 'static) -> Reply {
        self.0.running.send_modify(|n| *n += 1);
        let running = Running(self.0.clone());
        let task = tokio::spawn(async move {
            let _running = running;
            work.await
        });
        task.await.unwrap_or_else(|_| failure(503))
    }

    /// Wait until no request is running. Call it before the budget is closed.
    pub async fn idle(&self) {
        // The sender lives as long as `self`.
        let _ = self.0.running.subscribe().wait_for(|n| *n == 0).await;
    }
}

struct Running(Arc<Inner>);
impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.send_modify(|n| *n -= 1);
    }
}

fn finish(result: Step<Reply>, rates: &RateHeaders) -> Reply {
    let mut reply = match result {
        Ok(reply) => reply,
        Err(Stop::Gone) => failure(404),
        Err(Stop::Status(status)) => failure(status),
        Err(Stop::Later(seconds)) => {
            let mut reply = failure(429);
            reply.headers.extend(seconds.map(|seconds| ("retry-after", seconds.to_string())));
            reply
        }
        Err(Stop::Budget(why)) => no_room(&why),
    };
    reply.headers.extend(rates.render(reply.status));
    reply
}

/// A concurrency slot. If its request panics, it is returned in the background.
struct Slot {
    store: Arc<dyn SlotStore>,
    ticket: Option<SlotTicket>,
}
impl Slot {
    async fn release(mut self) {
        if let Some(ticket) = self.ticket.take() {
            self.store.release(ticket).await;
        }
    }
}
impl Drop for Slot {
    fn drop(&mut self) {
        if let (Some(ticket), Ok(runtime)) =
            (self.ticket.take(), tokio::runtime::Handle::try_current())
        {
            let store = self.store.clone();
            runtime.spawn(async move { store.release(ticket).await });
        }
    }
}

impl Inner {
    async fn slotted(&self, ask: &Ask, work: impl Future<Output = Step<Reply>>) -> Step<Reply> {
        let Some(store) = &self.parts.slots else { return work.await };
        let ticket = match store.acquire(ask.client()).await {
            Ok(Some(ticket)) => ticket,
            Ok(None) => return Err(Stop::Status(429)),
            Err(StoreError::Missing) => return Err(Stop::Status(403)),
            Err(_) => return Err(Stop::Status(503)),
        };
        let slot = Slot { store: store.clone(), ticket: Some(ticket) };
        let result = work.await;
        slot.release().await;
        result
    }

    /// The fingerprint of the caller's key generation, client and team, read now. A rotated,
    /// blocked, changed or expired key has none.
    async fn owner(&self, caller: &Caller) -> Result<String, Fault> {
        if caller.digest == self.credential {
            return Err(Fault::Gone);
        }
        let info =
            self.parts.keys.lookup_active(&caller.digest).await.map_err(|_| Fault::Broken)?;
        let info = info.ok_or(Fault::Gone)?;
        let access = &info.access;
        let same_operations = match (&access.operations, &caller.operations) {
            (None, None) => true,
            (Some(now), Some(then)) => {
                now.len() == then.len() && now.iter().all(|p| then.contains(p))
            }
            _ => false,
        };
        if Some(&*access.client_id) != caller.client.as_deref()
            || access.expires_at != caller.expires_at
            || access.models.len() != caller.models.len()
            || !access.models.iter().all(|alias| caller.models.contains(alias))
            || !same_operations
        {
            return Err(Fault::Gone);
        }
        let team = self.parts.membership.get(&access.client_id).map_or("", String::as_str);
        let digest = crate::json::hex(&caller.digest);
        Ok(fingerprint(&[&info.key_id, &digest, &access.client_id, team]))
    }

    fn route(&self, caller: &Caller, alias: &str) -> Result<&Route, Fault> {
        let allowed = !self.parts.tool_aliases.contains(alias)
            && self.parts.access.model_allowed(caller, alias);
        self.routes.get(alias).filter(|_| allowed).ok_or(Fault::Gone)
    }

    /// Text is kept and repeated only for callers who may both create and read.
    fn may_continue(&self, caller: &Caller, alias: &str) -> bool {
        self.route(caller, alias).is_ok_and(|route| route.config.retain_text)
            && caller.models.contains(alias)
            && [CREATE, RESOURCE].iter().all(|path| {
                caller.operations.as_ref().is_none_or(|granted| granted.contains(*path))
                    && self.parts.access.member_refusal(caller, path).is_none()
            })
    }

    /// The caller's record. `owner` pins the identity that an earlier step saw.
    async fn read(
        &self,
        caller: &Caller,
        handle: &str,
        owner: Option<&str>,
    ) -> Result<(Record, &Route), Fault> {
        let owner = match owner {
            Some(owner) => owner.to_owned(),
            None => self.owner(caller).await?,
        };
        let record = self.store.lookup(handle, &owner).await?;
        let route = self.route(caller, &record.alias)?;
        // The key can have changed while the record was read.
        if route.binding != record.pending.binding || self.owner(caller).await? != owner {
            return Err(Fault::Gone);
        }
        Ok((record, route))
    }

    /// Whether no part of the text would have to be hidden. Text that would is neither kept nor
    /// repeated.
    fn shareable(ask: &Ask, route: &Route, words: &str) -> bool {
        let Some(bearer) = headers::bearer(&ask.request) else { return false };
        contract::is_safe(words, &[route.target.key.expose(), &bearer])
            && !contract::holds_ledger_key(words)
    }

    fn shareable_output(ask: &Ask, route: &Route, reply: &Value) -> bool {
        let items = reply.get("output").and_then(Value::as_array).unwrap_or_default();
        let messages = items.iter().filter(|item| text(item, "type") == Some("message"));
        let words: String = messages.map(contract::message_text).collect();
        Self::shareable(ask, route, &words)
    }

    /// The turn that `body` continues, with every grant checked again. `reply` is the new
    /// answer, once there is one.
    async fn parent(
        &self,
        ask: &Ask,
        body: &Value,
        reply: Option<&Value>,
    ) -> Result<(Parent, &Route), Fault> {
        let caller = &ask.caller;
        let handle = history::parent_handle(body).ok_or(Fault::Gone)?;
        let alias = text(body, "model").ok_or(Fault::Gone)?;
        if !self.may_continue(caller, alias) {
            return Err(Fault::Gone);
        }
        // Whatever goes wrong, the client learns only that there is nothing to continue.
        let (record, route) = self.read(caller, handle, None).await.map_err(|_| Fault::Gone)?;
        if record.alias != alias || record.projection.is_some() {
            return Err(Fault::Gone);
        }
        let replay = history::expand(body, &route.target.model, record.history.as_deref())
            .ok_or(Fault::Gone)?;
        let messages = replay.messages(reply).ok_or(Fault::Gone)?;
        let safe = messages
            .iter()
            .all(|message| Self::shareable(ask, route, &contract::message_text(message)));
        let again = self.read(caller, handle, None).await.map_err(|_| Fault::Gone)?;
        if !safe || again.0 != record || !self.may_continue(caller, alias) {
            return Err(Fault::Gone);
        }
        Ok((Parent { record, replay }, route))
    }

    /// Fail unless the turn is still exactly the same.
    async fn same_parent(
        &self,
        ask: &Ask,
        body: &Value,
        parent: Option<&Parent>,
        reply: Option<&Value>,
    ) -> Step<()> {
        let Some(parent) = parent else { return Ok(()) };
        if self.parent(ask, body, reply).await?.0 == *parent { Ok(()) } else { Err(Stop::Gone) }
    }

    /// Hold a minute, then the money, then charge the minute.
    async fn admit(
        &self,
        client: &str,
        alias: &str,
        tokens: u64,
        money: Option<(&Hold, &Pending)>,
        rates: &mut RateHeaders,
    ) -> Step<Option<MinuteReceipt>> {
        let Some(minutes) = &self.parts.minutes else {
            if let Some((hold, op)) = money {
                self.reserve(hold, op).await?;
            }
            return Ok(None);
        };
        let answer = minutes.hold(client, alias, tokens).await.map_err(|error| match error {
            StoreError::Missing => Stop::Status(403),
            _ => Stop::Status(503),
        })?;
        rates.record(&answer, tokens);
        let receipt = match answer {
            MinuteAnswer::Refused { retry_after, .. } => return Err(Stop::Later(retry_after)),
            MinuteAnswer::Held { receipt: None, windows } => {
                let bounded = |w: &gw_types::Window| w.bounds.rpm.or(w.bounds.tpm).is_some();
                if windows.is_empty() || windows.iter().any(bounded) {
                    return Err(Stop::Status(503));
                }
                None
            }
            MinuteAnswer::Held { receipt, .. } => receipt,
        };
        if let Some((hold, op)) = money
            && let Err(stop) = self.reserve(hold, op).await
        {
            if let Some(receipt) = &receipt {
                // It ends within a minute by itself.
                let _ = minutes.release(receipt).await;
            }
            return Err(stop);
        }
        if let Some(receipt) = &receipt
            && minutes.commit(receipt).await.is_err()
        {
            if let Some((hold, op)) = money {
                self.release(hold, op).await?;
            }
            return Err(Stop::Status(503));
        }
        Ok(receipt)
    }

    async fn reserve(&self, hold: &Hold, op: &Pending) -> Step<()> {
        let (create, abort) = (self.store.create(op), self.store.abort(op));
        match self.parts.budget.reserve_operation(hold, create, abort).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(Stop::Gone),
            Err(StoreError::Exceeded(Shortage::Spent)) => Err(Stop::Status(429)),
            Err(StoreError::Exceeded(why)) => {
                let (show, wait) = (|n| format!("{n} units"), self.waits.next(&hold.caps));
                let limit = Some("max_output_tokens");
                Err(Stop::Budget(Box::new(why.refusal(hold.estimate, show, limit, wait))))
            }
            Err(StoreError::Unavailable) => {
                self.note("Reservation is uncertain. Nothing was sent", op);
                Err(Stop::Status(503))
            }
            Err(_) => Err(Stop::Status(503)),
        }
    }

    /// Give the money back. Only for a call that was certainly not sent.
    async fn release(&self, hold: &Hold, op: &Pending) -> Step<()> {
        self.settle_as(hold, op, Units::ZERO, self.store.abort(op)).await
    }

    async fn settle_as(
        &self,
        hold: &Hold,
        op: &Pending,
        actual: Units,
        finish: OperationWrite,
    ) -> Step<()> {
        match self.parts.budget.settle_operation(hold, actual, finish).await {
            Ok(true) => Ok(()),
            Ok(false) => Err(Stop::Gone),
            Err(_) => {
                self.note(&format!("Settlement of {actual} failed. Reconcile it"), op);
                Err(Stop::Status(503))
            }
        }
    }

    fn note(&self, what: &str, op: &Pending) {
        (self.parts.log)(&format!("{what}. Stored response attempt {}", op.attempt));
    }

    /// Charge verified usage and finish the row in one transaction.
    async fn settle(&self, call: &Admitted<'_>, usage: &Usage, finish: OperationWrite) -> Step<()> {
        let Some(charge) = call.route.charge(usage) else {
            self.note("The charge is too large to record. Reconcile it", &call.op);
            return Err(Stop::Status(503));
        };
        self.settle_as(&call.hold, &call.op, charge, finish).await?;
        if let (Some(minutes), Some(receipt)) = (&self.parts.minutes, &call.receipt) {
            let tokens = usage.prompt.saturating_add(usage.completion);
            minutes.settle(receipt, tokens).await.map_err(|_| Stop::Status(503))?;
        }
        Ok(())
    }

    async fn access(&self, ask: &Ask, handle: &str, rates: &mut RateHeaders) -> Step<Reply> {
        if !headers::acceptable(&ask.request, false) || !ask.request.body.is_empty() {
            return Err(Stop::Status(400));
        }
        let caller = &ask.caller;
        let (record, route) = self.read(caller, handle, None).await?;
        let receipt = self.admit(ask.client(), &record.alias, 0, None, rates).await?;
        if let (Some(minutes), Some(receipt)) = (&self.parts.minutes, &receipt) {
            minutes.settle(receipt, 0).await.map_err(|_| Stop::Status(503))?;
        }
        let owner = record.pending.owner.as_str();
        let unchanged = async || match self.read(caller, handle, Some(owner)).await {
            Ok((now, _)) if now == record => Ok(()),
            Ok(_) => Err(Stop::Gone),
            Err(fault) => Err(Stop::from(fault)),
        };
        unchanged().await?;
        let upstream = self.upstream(route, &route.config.snapshots);
        let missing = |failed: &Failed| failed.status == Some(404);
        if ask.request.method == "DELETE" {
            // The client can't use it any more, whatever the provider says.
            self.store.revoke(&record).await?;
            let body = upstream
                .delete(&record.upstream_id, handle)
                .await
                .map_err(|failed| Stop::Status(if missing(&failed) { 404 } else { 502 }))?;
            if self.owner(caller).await? != owner {
                return Err(Stop::Gone);
            }
            return Ok(respond(200, &body));
        }
        let projection = record.projection.as_deref();
        let accepted = match upstream.read(&record.upstream_id, handle, projection).await {
            Ok(accepted) => accepted,
            Err(failed) if missing(&failed) => {
                if self.store.revoke(&record).await == Err(Fault::Broken) {
                    return Err(Stop::Status(503));
                }
                return Err(Stop::Gone);
            }
            Err(_) => return Err(Stop::Status(502)),
        };
        if route.config.retain_text && !Self::shareable_output(ask, route, &accepted.body) {
            return Err(Stop::Gone);
        }
        unchanged().await?;
        let mut body = accepted.body;
        body.set("model", record.alias.as_str().into());
        Ok(respond(200, &body))
    }

    fn upstream<'a>(&'a self, route: &'a Route, snapshots: &'a [String]) -> Upstream<'a> {
        Upstream { client: &*self.parts.client, target: &route.target, snapshots }
    }

    async fn create(&self, ask: &Ask, body: &Value, rates: &mut RateHeaders) -> Step<Reply> {
        let refused = Stop::Status(if headers::is_retry(&ask.request) { 409 } else { 400 });
        if !headers::acceptable(&ask.request, true) {
            return Err(refused);
        }
        let alias = text(body, "model").unwrap_or_default();
        // Elsewhere the field is one of the unknown ones.
        let child = body.get("previous_response_id").is_some()
            && self.routes.get(alias).is_some_and(|route| route.config.retain_text);
        let (parent, route, wire) = if child {
            let (parent, route) = self.parent(ask, body, None).await?;
            let ceiling = parent.replay.prompt_ceiling();
            let mut wire = self.prepare(route, &parent.replay.body()).ok_or(refused.clone())?;
            wire.prompt = wire.prompt.max(ceiling.ok_or(refused)?);
            (Some(parent), route, wire)
        } else {
            let route = self.route(&ask.caller, alias).map_err(|_| Stop::Status(400))?;
            let wire = self.prepare(route, body).ok_or(refused.clone())?;
            let safe =
                |message: &Value| Self::shareable(ask, route, &contract::message_text(message));
            if route.config.retain_text && !contract::messages(&wire.body).iter().all(safe) {
                return Err(refused);
            }
            (None, route, wire)
        };
        self.dispatch(ask, body, parent.as_ref(), route, &wire, rates).await.map_err(|stop| {
            // Without a parent nothing was named that could be missing.
            if stop == Stop::Gone && !child { Stop::Status(403) } else { stop }
        })
    }

    fn prepare(&self, route: &Route, body: &Value) -> Option<Wire> {
        contract::prepare(body, &route.target.model, route.target.key.expose())
    }

    /// From an accepted request to its published handle.
    async fn dispatch(
        &self,
        ask: &Ask,
        body: &Value,
        parent: Option<&Parent>,
        route: &Route,
        wire: &Wire,
        rates: &mut RateHeaders,
    ) -> Step<Reply> {
        let caller = &ask.caller;
        let alias = text(body, "model").unwrap_or_default();
        // A follow-up can't be continued itself. A caller who may only create gets no transcript.
        let capture = parent.is_none() && self.may_continue(caller, alias);
        let snapshots = if parent.is_some() { &[][..] } else { &route.config.snapshots };
        let owner = self.owner(caller).await?;
        if parent.is_some_and(|parent| parent.record.pending.owner != owner) {
            return Err(Stop::Gone);
        }
        let caps = self.parts.caps.get(ask.client()).ok_or(Stop::Status(403))?;
        let estimate = route.estimate(wire).ok_or(Stop::Status(503))?;
        let hold = Hold { attempt: self.parts.budget.new_attempt(), estimate, caps: caps.clone() };
        let op = Pending::new(hold.attempt.0.clone(), owner.clone(), route.binding.clone())
            .ok_or(Stop::Status(503))?;
        let tokens = wire.prompt.saturating_add(wire.output);
        let receipt = self.admit(ask.client(), alias, tokens, Some((&hold, &op)), rates).await?;
        let call = Admitted { route, hold, op, receipt };

        // The last moment at which nothing was sent.
        if let Err(stop) = self.claim(ask, body, parent, &call).await {
            self.release(&call.hold, &call.op).await?;
            return Err(stop);
        }
        let accepted = match self.upstream(route, snapshots).create(wire, capture).await {
            Ok(accepted) => accepted,
            Err(failed) => {
                self.failed(&call, &failed).await?;
                return Err(Stop::Status(502));
            }
        };
        if let Err(stop) = self.publishable(ask, body, parent, &call, &accepted).await {
            // Paid, but not to be shown.
            self.settle(&call, &accepted.usage, self.store.abort(&call.op)).await?;
            return Err(stop);
        }
        let record = Record {
            pending: call.op.clone(),
            alias: alias.into(),
            upstream_id: accepted.upstream_id.clone(),
            projection: accepted.projection.clone(),
            history: accepted.history.clone(),
        };
        let published = self.publish(ask, body, parent, &call, &accepted, &record).await;
        if published.is_err() {
            // The row may be there. Its handle was never shown, so remove it. The charge stays.
            let _ = self.store.revoke(&record).await;
        }
        published
    }

    async fn claim(
        &self,
        ask: &Ask,
        body: &Value,
        parent: Option<&Parent>,
        call: &Admitted<'_>,
    ) -> Step<()> {
        self.store.claim(&call.op).await?;
        if self.owner(&ask.caller).await? != call.op.owner {
            return Err(Stop::Gone);
        }
        self.same_parent(ask, body, parent, None).await
    }

    /// Settle a send without a usable reply, as far as its cost is known.
    async fn failed(&self, call: &Admitted<'_>, failed: &Failed) -> Step<()> {
        if failed.unsent {
            return self.release(&call.hold, &call.op).await;
        }
        if let Some(why) = &failed.busy {
            // Nothing was made and nothing is billed. The minute keeps the request, not its tokens.
            self.note(&format!("Released {}. {why}", call.hold.estimate), &call.op);
            self.release(&call.hold, &call.op).await?;
            if let (Some(minutes), Some(receipt)) = (&self.parts.minutes, &call.receipt) {
                let _ = minutes.settle(receipt, 0).await; // Else it ends with its minute.
            }
            return Ok(());
        }
        if let Some(usage) = &failed.usage {
            return self.settle(call, usage, self.store.abort(&call.op)).await;
        }
        // The provider may have made and charged a response. Hold and row stay.
        if let Some((provider, id)) = &failed.request_id {
            self.parts.budget.note_request(&call.hold, provider, id).await;
        }
        self.note("The cost of a send is unknown. Reconcile it", &call.op);
        Ok(())
    }

    /// Whether this caller may still have the reply, and whether it may be kept.
    async fn publishable(
        &self,
        ask: &Ask,
        body: &Value,
        parent: Option<&Parent>,
        call: &Admitted<'_>,
        accepted: &Accepted,
    ) -> Step<()> {
        if let Some(parent) = parent {
            if accepted.upstream_id == parent.record.upstream_id {
                return Err(Stop::Gone);
            }
            return self.same_parent(ask, body, Some(parent), Some(&accepted.body)).await;
        }
        if !call.route.config.retain_text {
            return Ok(());
        }
        let alias = text(body, "model").unwrap_or_default();
        if !Self::shareable_output(ask, call.route, &accepted.body)
            || (accepted.history.is_some()
                && (self.owner(&ask.caller).await? != call.op.owner
                    || !self.may_continue(&ask.caller, alias)))
        {
            return Err(Stop::Gone);
        }
        Ok(())
    }

    /// Charge and activate together, then show the handle if the caller can still use it.
    async fn publish(
        &self,
        ask: &Ask,
        body: &Value,
        parent: Option<&Parent>,
        call: &Admitted<'_>,
        accepted: &Accepted,
        record: &Record,
    ) -> Step<Reply> {
        self.settle(call, &accepted.usage, self.store.activate(record)).await?;
        let (now, _) = self.read(&ask.caller, &call.op.handle, Some(&call.op.owner)).await?;
        if now != *record {
            return Err(Stop::Gone);
        }
        self.same_parent(ask, body, parent, Some(&accepted.body)).await?;
        let mut public = reply::with_id(&accepted.body, &call.op.handle);
        public.set("model", record.alias.as_str().into());
        Ok(respond(200, &public))
    }
}
