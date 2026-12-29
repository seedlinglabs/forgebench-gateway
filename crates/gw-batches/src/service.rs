//! The routes. Ported from `Serving` in `standalone_batches.py`.
//!
//! The order of the steps is the point of this file. A client key is looked up again right before
//! anything is sent and right before anything is shown, so a revoked key gets nothing that began
//! before. What leaves for the provider is written to the database first.
//!
//! Work that begins after the body was read runs on a task of its own. A client that goes away
//! can't stop it half way.

use crate::Rates;
use crate::batches::evidence::{Submission, public as public_job};
use crate::batches::exchange::{Failure, Step, blocking, exchange, result};
use crate::batches::pricing::freeze;
use crate::batches::{Job, Phase};
use crate::error::{Error, INVALID, Result, evidence, valid};
use crate::files::input::{Endpoint, Limits, Totals, public, readback, upload};
use crate::files::{File, upstream};
use crate::http::{Http, attempt};
use crate::request::{Action, Reply, Request};
use crate::room::{Kind, Rooms};
use crate::store::BatchStore;
use crate::text::{fingerprint, hex, object};
use bytes::Bytes;
use gw_store_local::RateHeaders;
use gw_store_sqlite::{OperationWrite, SqliteBudget, SqliteKeys, digest as key_digest};
use gw_types::{
    BoxFuture, BudgetStore, Caller, Cap, Hold, MinuteAnswer, MinuteReceipt, MinuteStore, Secret,
    Sent, Shortage, StoreError, Target, Units, Value, Waits,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::watch;

/// Whether this caller may use the alias at this endpoint: grants of key and team, and no tool
/// rules on the alias, because a batch can't enforce them.
pub type Allowed = Arc<dyn Fn(&Caller, &str, Endpoint) -> bool + Send + Sync>;
/// Receives one line for each event that an operator should know. No line holds an ID of the
/// provider, a client's name or content.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// One alias that may run in batches.
#[derive(Clone, Debug)]
pub struct RouteSettings {
    /// The public model name.
    pub alias: String,
    /// One direct OpenAI target.
    pub target: Target,
    /// What its batches do.
    pub endpoint: Endpoint,
    /// Fixed for each batch when it is submitted.
    pub rates: Rates,
    /// Hold one input token for each byte instead of an estimate.
    pub strict: bool,
}

/// Everything from the configuration.
pub struct Settings {
    /// The aliases in `managed_batches`.
    pub routes: Vec<RouteSettings>,
    /// At most 4 MiB and 1,000 lines.
    pub limits: Limits,
    /// Seconds between polls of one job. 0 leaves polling to another process.
    pub poll_seconds: u32,
    /// Spending limits by client. A client without any gets a 403.
    pub caps: HashMap<String, Arc<[Cap]>>,
    /// Team by client.
    pub teams: HashMap<String, String>,
    /// See [`Allowed`].
    pub allowed: Allowed,
    /// `FORGEBENCH_BATCH_STORAGE_KEY`. It is never valid as a client key.
    pub storage_key: Secret,
    /// See [`Log`].
    pub log: Log,
}

/// What the service works with.
pub struct Stores {
    /// Files and batches.
    pub store: Arc<BatchStore>,
    /// The registry that the caller was found in.
    pub keys: Arc<SqliteKeys>,
    /// The ledger in the same file as `store`.
    pub budget: Arc<SqliteBudget>,
    /// Limits per minute.
    pub minutes: Option<Arc<dyn MinuteStore>>,
    /// The provider client.
    pub http: Arc<dyn Http>,
}

/// The request's body, still on the socket.
pub trait ReadBody: Send {
    /// The whole body. The error is a status: 413 beyond `limit`, 400 or 408.
    fn read_body(&mut self, limit: u64) -> BoxFuture<'_, std::result::Result<Bytes, u16>>;
}

pub(crate) struct Route {
    pub alias: String,
    pub target: Target,
    pub endpoint: Endpoint,
    pub rates: Rates,
    strict: bool,
    /// Names this combination in the database. A job is never sent on with another key or model,
    /// even if the alias now means something else.
    pub binding: String,
}

const SMALL_BODY: u64 = 65536;

struct Inner {
    settings: Settings,
    stores: Stores,
    routes: HashMap<String, Arc<Route>>,
    by_binding: HashMap<String, Arc<Route>>,
    rooms: Rooms,
    /// Requests, refunds and polls that still run.
    running: watch::Sender<usize>,
    stopping: watch::Sender<bool>,
    waits: Waits,
}

/// Counts one piece of work until it ends, however it ends.
struct Running(Arc<Inner>);
impl Running {
    fn new(inner: &Arc<Inner>) -> Self {
        inner.running.send_modify(|n| *n += 1);
        Self(inner.clone())
    }
}
impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.send_modify(|n| *n -= 1);
    }
}

/// Who asks, and the minute windows that the request was checked against.
struct Asker {
    caller: Caller,
    rates: Arc<Mutex<RateHeaders>>,
}
impl std::ops::Deref for Asker {
    type Target = Caller;
    fn deref(&self) -> &Caller {
        &self.caller
    }
}

/// A submission whose answer isn't known yet. If this is dropped before that changes, whether by
/// an error, a panic or the end of the process, the operator learns which attempt to look for.
struct Unconfirmed<'a> {
    log: &'a Log,
    attempt: &'a str,
    /// The status that the client gets, once there is one.
    status: Option<u16>,
    open: bool,
}
impl Drop for Unconfirmed<'_> {
    fn drop(&mut self) {
        if !self.open {
            return;
        }
        let status =
            self.status.map_or("no answer".to_owned(), |status| format!("status {status}"));
        (self.log)(&format!(
            "A batch submission was not confirmed ({status}). It may be running at the provider, so \
             its money stays held. Find it with ledger batches. Attempt {}",
            self.attempt
        ));
    }
}

/// Files and batches for the clients of one gateway. Cheap to clone.
#[derive(Clone)]
pub struct Batches(Arc<Inner>);

impl Batches {
    /// `None` if a route is not a plain OpenAI target or has prices that don't fit its endpoint.
    pub fn new(settings: Settings, stores: Stores) -> Option<Self> {
        let mut routes = HashMap::new();
        for route in &settings.routes {
            let RouteSettings { alias, target, endpoint, rates, strict } = route.clone();
            if target.family.0 != "openai" || !target.replicas.is_empty() || !rates.fits(endpoint) {
                return None;
            }
            let parts = ["openai", &alias, &target.model, endpoint.path(), target.key.expose()];
            let binding = fingerprint(&parts);
            let route =
                Arc::new(Route { alias: alias.clone(), target, endpoint, rates, strict, binding });
            if routes.insert(alias, route).is_some() {
                return None;
            }
        }
        let by_binding = routes.values().map(|r| (r.binding.clone(), r.clone())).collect();
        let longest = settings.routes.iter().map(|route| route.target.timeout).max();
        let rooms = Rooms::new(settings.caps.keys(), longest.unwrap_or_default());
        Some(Self(Arc::new(Inner {
            waits: Waits::default(),
            settings,
            stores,
            routes,
            by_binding,
            rooms,
            running: watch::channel(0).0,
            stopping: watch::channel(false).0,
        })))
    }

    /// Stop polling after the job at hand. Requests that are already here go on.
    pub fn stop(&self) {
        self.0.stopping.send_replace(true);
    }

    /// Wait until no request, refund or poll is at work. Close the budget after it.
    pub async fn idle(&self) {
        // The sender lives as long as `self`.
        let _ = self.0.running.subscribe().wait_for(|n| *n == 0).await;
    }

    /// Answer one request. The caller has checked the key, its grant for
    /// [`Action::operation`], and the client's concurrency limit.
    pub async fn serve(&self, request: Request, caller: &Caller, body: &mut dyn ReadBody) -> Reply {
        let rates = Arc::new(Mutex::new(RateHeaders::default()));
        let asker = Asker { caller: caller.clone(), rates: rates.clone() };
        let reply = self.receive(request, asker, body).await;
        let mut reply = reply.unwrap_or_else(|error| Reply::error(&error));
        let rates = rates.lock().unwrap_or_else(PoisonError::into_inner).render(reply.status);
        reply.headers.extend(rates);
        reply
    }

    async fn receive(
        &self,
        request: Request,
        caller: Asker,
        body: &mut dyn ReadBody,
    ) -> Result<Reply> {
        request.validate()?;
        let room = caller.client.as_deref().and_then(|client| self.0.rooms.of(client));
        let room = room.ok_or(Error::Refused(403, None))?.clone();
        let upload = request.action == Action::Upload;
        let place = if upload { Some(room.enter(Kind::Upload).await?) } else { None };
        let owner = self.0.owner(&caller).await?;
        let limit = match request.action {
            Action::Upload => {
                valid(request.mime() == "multipart/form-data")?;
                self.0.settings.limits.max_file_bytes as u64 + SMALL_BODY
            }
            Action::Create => {
                valid(request.mime() == "application/json")?;
                SMALL_BODY
            }
            _ => SMALL_BODY,
        };
        let refused = |status| Error::Refused(status, None);
        let data = body.read_body(limit).await.map_err(refused)?;
        let (inner, running) = (self.0.clone(), Running::new(&self.0));
        let work = async move {
            let (_running, _place) = (running, place);
            let _slot = room.enter(Kind::Work).await?;
            inner.dispatch(request, &caller, &owner, data).await
        };
        tokio::spawn(work).await.unwrap_or(Err(Error::Failed))
    }

    /// Ask the provider about the one job whose turn it is, and settle it if it ended. False if
    /// no job was due. This goes on after the client's key expired: the money is still held.
    pub async fn poll_once(&self) -> Result<bool> {
        let (store, interval) = (self.0.stores.store.clone(), self.0.settings.poll_seconds);
        if interval == 0 {
            return Ok(false);
        }
        let Some(job) = blocking(move || store.due(interval)).await? else { return Ok(false) };
        match self.refresh(job).await {
            // Another process, or the client itself, was faster.
            Ok(_) | Err(Error::Conflict) => {}
            Err(_) => (self.0.settings.log)("Batch poll unavailable, retaining the charge hold"),
        }
        Ok(true)
    }

    /// Poll until [`stop`](Self::stop), or until this future is dropped, which is safe at any
    /// time. Every process may run it.
    pub async fn poll(&self) {
        let interval = Duration::from_secs(self.0.settings.poll_seconds.into());
        let mut stopping = self.0.stopping.subscribe();
        while !interval.is_zero()
            && tokio::time::timeout(interval, stopping.wait_for(|stop| *stop)).await.is_err()
        {
            for _ in 0..32 {
                let _running = Running::new(&self.0);
                if *self.0.stopping.borrow() {
                    return;
                }
                match self.poll_once().await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(_) => {
                        let log = &self.0.settings.log;
                        log("Batch queue unavailable, pausing until the next sweep");
                        break;
                    }
                }
            }
        }
    }

    async fn refresh(&self, job: Job) -> Result<Job> {
        self.ask(job, Step::Refresh).await
    }

    pub(crate) async fn ask(&self, job: Job, step: Step<'_>) -> Result<Job> {
        // Never the new target of an alias that was changed meanwhile.
        let route = self.0.by_binding.get(&job.route).ok_or(Error::Unavailable)?;
        let Stores { store, http, .. } = &self.0.stores;
        exchange(store, &**http, route, job, step, None).await.map_err(|failure| failure.error)
    }

    pub(crate) fn store(&self) -> &Arc<BatchStore> {
        &self.0.stores.store
    }

    /// After this long no POST of a claimed submission can still be on its way.
    pub(crate) fn quiet_seconds(&self) -> u32 {
        let longest = self.0.routes.values().map(|route| route.target.timeout.as_secs()).max();
        u32::try_from(longest.unwrap_or(0).saturating_mul(2)).unwrap_or(u32::MAX).max(600)
    }

    /// Find out how a deletion ended whose answer was lost. True if the file is gone. If the
    /// provider still has it, its owner sees it again.
    pub(crate) async fn finish_delete(&self, file: File) -> Result<bool> {
        let route = self.0.by_binding.get(&file.route).ok_or(Error::Unavailable)?;
        let http = &*self.0.stores.http;
        let known = upstream::describe(http, &route.target, &file.upstream, file.purpose()).await;
        let gone = match known {
            Ok(_) => false,
            Err(Error::Provider(404)) => true,
            Err(error) => return Err(error),
        };
        let store = self.store().clone();
        blocking(move || if gone { store.confirm_delete(&file) } else { store.undo_delete(&file) })
            .await?;
        Ok(gone)
    }
}

impl Inner {
    /// The owner of what this key makes. It names the key itself, so another key of the same
    /// client sees nothing. The key is looked up now: blocked, expired or changed ones fail.
    async fn owner(&self, caller: &Caller) -> Result<String> {
        if caller.digest == key_digest(self.settings.storage_key.expose()) {
            return Err(Error::Unavailable);
        }
        let info = self.stores.keys.lookup_active(&caller.digest).await?;
        let info = info.ok_or(Error::Unavailable)?;
        let names = |set: &HashSet<String>, known: &std::collections::BTreeSet<String>| {
            set.len() == known.len() && known.iter().all(|name| set.contains(name))
        };
        let operations = match (&caller.operations, &info.access.operations) {
            (None, None) => true,
            (Some(set), Some(known)) => names(set, known),
            _ => false,
        };
        let same = caller.client.as_deref() == Some(&*info.access.client_id)
            && caller.expires_at == info.access.expires_at
            && names(&caller.models, &info.access.models)
            && operations;
        if !same {
            return Err(Error::Unavailable);
        }
        let team = self.settings.teams.get(&info.access.client_id).map_or("", |team| &**team);
        let parts = [&*info.key_id, &hex(&caller.digest), &info.access.client_id, team];
        Ok(fingerprint(&parts))
    }

    async fn still(&self, caller: &Caller, owner: &str) -> Result<()> {
        if self.owner(caller).await? == owner { Ok(()) } else { Err(Error::Unavailable) }
    }

    fn room(&self, caller: &Caller) -> Result<&crate::room::Room> {
        let client = caller.client.as_deref().unwrap_or_default();
        self.rooms.of(client).ok_or(Error::Refused(403, None))
    }

    fn may(&self, caller: &Caller, route: &Route) -> bool {
        (self.settings.allowed)(caller, &route.alias, route.endpoint)
    }

    fn visible(&self, caller: &Caller) -> Vec<String> {
        let routes = self.routes.values().filter(|route| self.may(caller, route));
        let mut visible: Vec<String> = routes.map(|route| route.binding.clone()).collect();
        visible.sort_unstable();
        visible
    }

    /// The model at the provider and the endpoint of an alias.
    fn model(&self, alias: &str) -> Option<(&str, Endpoint, bool)> {
        self.routes.get(alias).map(|route| (&*route.target.model, route.endpoint, route.strict))
    }

    async fn hold_minute(
        &self,
        caller: &Asker,
        alias: &str,
        tokens: u64,
    ) -> Result<Option<MinuteReceipt>> {
        let Some(minutes) = &self.stores.minutes else { return Ok(None) };
        let client = caller.client.as_deref().unwrap_or_default();
        let answer = minutes.hold(client, alias, tokens).await;
        if let Ok(answer) = &answer {
            let mut rates = caller.rates.lock().unwrap_or_else(PoisonError::into_inner);
            rates.record(answer, tokens);
        }
        match answer {
            Ok(MinuteAnswer::Held { receipt: None, windows })
                if windows.is_empty()
                    || windows.iter().any(|w| w.bounds.rpm.is_some() || w.bounds.tpm.is_some()) =>
            {
                Err(Error::Failed)
            }
            Ok(MinuteAnswer::Held { receipt, .. }) => Ok(receipt),
            Ok(MinuteAnswer::Refused { retry_after, .. }) => {
                Err(Error::Refused(429, retry_after.map(|seconds| seconds.to_string())))
            }
            Err(StoreError::Missing) => Err(Error::Refused(403, None)),
            Err(_) => Err(Error::Failed),
        }
    }

    async fn commit_minute(&self, receipt: Option<&MinuteReceipt>) -> Result<()> {
        match (&self.stores.minutes, receipt) {
            (Some(minutes), Some(receipt)) => {
                minutes.commit(receipt).await.map_err(|_| Error::Failed)
            }
            _ => Ok(()),
        }
    }

    /// Count a request that costs nothing.
    async fn count(&self, caller: &Asker, alias: &str) -> Result<()> {
        let receipt = self.hold_minute(caller, alias, 0).await?;
        self.commit_minute(receipt.as_ref()).await
    }

    async fn stored<T: Send + 'static>(
        &self,
        work: impl FnOnce(&BatchStore) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let store = self.stores.store.clone();
        blocking(move || work(&store)).await
    }

    async fn dispatch(
        self: Arc<Self>,
        request: Request,
        caller: &Asker,
        owner: &str,
        data: Bytes,
    ) -> Result<Reply> {
        match &request.action {
            Action::Upload => return self.upload(&request, caller, owner, data).await,
            Action::Create => return self.submit(caller, owner, data).await,
            _ => valid(data.is_empty())?,
        }
        match &request.action {
            Action::ListFiles | Action::ListBatches => self.list(&request, caller, owner).await,
            Action::Batch(id) => self.job(caller, owner, id, false).await,
            Action::Cancel(id) => self.job(caller, owner, id, true).await,
            Action::File(id) | Action::Content(id) | Action::Delete(id) => {
                self.file(&request.action, caller, owner, id).await
            }
            Action::Upload | Action::Create => Err(Error::Failed),
        }
    }

    async fn list(&self, request: &Request, caller: &Asker, owner: &str) -> Result<Reply> {
        let (page, purpose) = request.page()?;
        self.count(caller, "").await?;
        let (routes, name) = (self.visible(caller), owner.to_owned());
        let files = request.action == Action::ListFiles;
        let (data, more) = self
            .stored(move |store| {
                if files {
                    store.files(&name, &routes, &page, purpose, |file| file.metadata())
                } else {
                    store.jobs(&name, &routes, &page, |job| public_job(&job))
                }
            })
            .await?;
        self.still(caller, owner).await?;
        let id = |item: Option<&Value>| {
            item.and_then(|item| item.get("id")).cloned().unwrap_or(Value::Null)
        };
        let (first, last) = (id(data.first()), id(data.last()));
        Reply::json(&object([
            ("object", "list".into()),
            ("data", data.into()),
            ("has_more", more.into()),
            ("first_id", first),
            ("last_id", last),
        ]))
    }

    // --- files -------------------------------------------------------------------------------

    async fn upload(
        self: &Arc<Self>,
        request: &Request,
        caller: &Asker,
        owner: &str,
        data: Bytes,
    ) -> Result<Reply> {
        let mime = request.header("content-type").unwrap_or_default().to_vec();
        let (inner, limits) = (self.clone(), self.settings.limits);
        let (made, size) = blocking(move || {
            let parts = gw_wire::multipart::Limits { files: 1, fields: 1 };
            let form = gw_wire::multipart::parse(&mime, &data, parts).map_err(|_| INVALID)?;
            let file = form.files.first().filter(|file| file.name == "file").ok_or(INVALID)?;
            let batch = |(name, value): &(String, String)| name == "purpose" && value == "batch";
            valid(form.fields.first().is_some_and(batch))?;
            let made = upload(&file.data, &|alias| inner.model(alias), limits)?;
            let size = public(&made.wire, &made.binding, limits.max_file_bytes)?.len();
            Ok((made, size))
        })
        .await?;
        let alias = made.binding.get("model").and_then(Value::as_str).ok_or(Error::Failed)?;
        let route = self.routes.get(alias).ok_or(Error::Failed)?;
        if !self.may(caller, route) {
            return Err(Error::Refused(403, None));
        }
        self.count(caller, &route.alias).await?;
        self.still(caller, owner).await?;
        let cx = attempt(&route.target);
        let sent = upstream::upload(&*self.stores.http, &route.target, &cx, &made.wire).await;
        let (remote, created) = sent?;
        let file = File {
            handle: String::new(),
            owner: owner.to_owned(),
            route: route.binding.clone(),
            upstream: remote,
            created,
            size: size as u64,
            wire_size: made.wire.len() as u64,
            contract: made.binding,
        };
        let file = self.stored(move |store| store.add_file(file)).await?;
        self.still(caller, owner).await?;
        Reply::json(&file.metadata())
    }

    /// A file that this caller may see now.
    async fn find(&self, caller: &Asker, owner: &str, handle: &str) -> Result<(File, Arc<Route>)> {
        let (name, id) = (owner.to_owned(), handle.to_owned());
        let file = self.stored(move |store| store.file(&name, &id)).await?;
        let route = file.alias().and_then(|alias| self.routes.get(alias));
        let route = route.filter(|route| route.binding == file.route && self.may(caller, route));
        let route = route.ok_or(Error::Unavailable)?.clone();
        self.still(caller, owner).await?;
        Ok((file, route))
    }

    async fn same(&self, caller: &Asker, owner: &str, file: &File) -> Result<()> {
        let (again, _) = self.find(caller, owner, &file.handle).await?;
        if again == *file { Ok(()) } else { Err(Error::Unavailable) }
    }

    /// The provider's copy of an input, checked against the upload.
    async fn read_input(
        self: &Arc<Self>,
        file: &Arc<File>,
        route: &Route,
    ) -> Result<(Bytes, Totals)> {
        let limits = self.settings.limits;
        let http = &*self.stores.http;
        let id = &file.upstream;
        let wire =
            upstream::content(http, &route.target, id, file.wire_size, limits.max_file_bytes);
        let (wire, inner, file) = (wire.await?, self.clone(), file.clone());
        blocking(move || {
            let totals = readback(&wire, &file.contract, &|alias| inner.model(alias), limits)?;
            Ok((wire, totals))
        })
        .await
    }

    async fn file(
        self: &Arc<Self>,
        action: &Action,
        caller: &Asker,
        owner: &str,
        handle: &str,
    ) -> Result<Reply> {
        let (file, route) = self.find(caller, owner, handle).await?;
        self.count(caller, &route.alias).await?;
        self.same(caller, owner, &file).await?;
        let http = &*self.stores.http;
        let file = Arc::new(file);
        let reply = match action {
            Action::Delete(_) => {
                self.delete(&file, &route, caller, owner).await?;
                return Reply::json(&object([
                    ("id", handle.into()),
                    ("object", "file".into()),
                    ("deleted", true.into()),
                ]));
            }
            Action::Content(_) => {
                let size = usize::try_from(file.size).map_err(|_| Error::Failed)?;
                // Taken before the download, so that slow readers can't fill the memory.
                let most = file.size.max(file.wire_size);
                let kib = u32::try_from(most / 1024 + 1).map_err(|_| Error::Failed)?;
                let memory = self.room(caller)?.hold(kib)?;
                let data = if file.is_result() {
                    result(http, &route, file.clone()).await?
                } else {
                    let (wire, _) = self.read_input(&file, &route).await?;
                    let (own, limit) = (file.clone(), self.settings.limits.max_file_bytes);
                    blocking(move || public(&wire, &own.contract, limit)).await?
                };
                evidence(data.len() == size)?;
                let mut reply = Reply::new(200, "application/jsonl", data.into());
                reply.memory = Some(memory);
                reply
            }
            _ => {
                let known =
                    upstream::describe(http, &route.target, &file.upstream, file.purpose()).await?;
                evidence(known == (file.created, file.wire_size))?;
                Reply::json(&file.metadata())?
            }
        };
        self.same(caller, owner, &file).await?;
        Ok(reply)
    }

    async fn delete(
        &self,
        file: &Arc<File>,
        route: &Route,
        caller: &Asker,
        owner: &str,
    ) -> Result<()> {
        let own = file.clone();
        self.stored(move |store| store.claim_delete(&own)).await?;
        let own = file.clone();
        let undo = || self.stored(move |store| store.undo_delete(&own));
        if let Err(error) = self.still(caller, owner).await {
            undo().await?;
            return Err(error);
        }
        let cx = attempt(&route.target);
        let sent = upstream::delete(&*self.stores.http, &route.target, &cx, &file.upstream).await;
        if let Err(error) = sent {
            if cx.sent() == Sent::No {
                undo().await?;
            }
            return Err(error);
        }
        let own = file.clone();
        self.stored(move |store| store.confirm_delete(&own)).await?;
        self.still(caller, owner).await
    }

    // --- batches -----------------------------------------------------------------------------

    async fn submit(self: &Arc<Self>, caller: &Asker, owner: &str, raw: Bytes) -> Result<Reply> {
        let asked = Submission::read(raw)?;
        let (file, route) = self.find(caller, owner, &asked.file).await?;
        valid(!file.is_result() && asked.endpoint == route.endpoint.path())?;
        // Files of the first version can still be read. Their rows have no names of their own,
        // so another upload's result could pass for theirs.
        if file.contract.get("client_ids").is_none() {
            return Err(Error::Conflict);
        }
        let file = Arc::new(file);
        let own = file.clone();
        self.stored(move |store| store.check_unused(&own)).await?;
        let (_, totals) = self.read_input(&file, &route).await?;
        let quote = freeze(&file.contract, totals, &route.target.model, route.rates)?;
        let attempt = self.stores.budget.new_attempt();
        let job = Arc::new(Job::pending(&file, quote, asked.metadata, attempt));
        let client = caller.client.as_deref().unwrap_or_default();
        let caps = self.settings.caps.get(client).ok_or(Error::Refused(403, None))?;
        let hold = job.hold(caps.clone())?;

        let tokens = totals.prompt.saturating_add(totals.completion);
        let receipt = self.admit(caller, &route, &job, &hold, tokens).await?;
        if let Err(error) = self.still(caller, owner).await {
            self.refund(&job.attempt, &hold).await;
            return Err(error);
        }
        let own = job.clone();
        let claimed = match self.stored(move |store| store.dispatch(&own)).await {
            Ok(claimed) => Arc::new(claimed),
            Err(error) => {
                self.refund(&job.attempt, &hold).await;
                return Err(error);
            }
        };
        if let Err(error) = self.still(caller, owner).await {
            self.refund(&claimed.attempt, &hold).await;
            return Err(error);
        }
        let Stores { store, http, .. } = &self.stores;
        let mut unconfirmed = Unconfirmed {
            log: &self.settings.log,
            attempt: &claimed.attempt,
            status: None,
            open: true,
        };
        let room = Some(self.room(caller)?);
        let job = (*claimed).clone();
        let sent = exchange(store, &**http, &route, job, Step::Create, room).await;
        let known = match &sent {
            Ok(_) => true,
            Err(failure) => failure.unsent || failure.observed || failure.busy.is_some(),
        };
        unconfirmed.status = sent.as_ref().err().map(|failure| failure.error.status());
        unconfirmed.open = !known;
        drop(unconfirmed);
        let job = match sent {
            Ok(job) => job,
            Err(Failure { error, unsent, busy, .. }) => {
                if let Some(why) = &busy {
                    // In case the provider bills it all the same.
                    let (amount, attempt) = (hold.estimate, &claimed.attempt);
                    (self.settings.log)(&format!("Released {amount} of batch {attempt}. {why}"));
                }
                if unsent || busy.is_some() {
                    self.refund(&claimed.attempt, &hold).await;
                }
                if let (Some(_), Some(minutes), Some(receipt)) =
                    (&busy, &self.stores.minutes, &receipt)
                {
                    // The minute keeps the request, not its tokens.
                    let _ = minutes.settle(receipt, 0).await;
                }
                return Err(error);
            }
        };
        self.still(caller, owner).await?;
        Reply::json(&public_job(&job)?)
    }

    /// Hold the minute, then the money together with the pending job, then commit the minute.
    async fn admit(
        self: &Arc<Self>,
        caller: &Asker,
        route: &Route,
        job: &Arc<Job>,
        hold: &Hold,
        tokens: u64,
    ) -> Result<Option<MinuteReceipt>> {
        let receipt = self.hold_minute(caller, &route.alias, tokens).await?;
        let held = self.reserve(job, hold).await;
        if let Err(error) = held {
            if let (Some(minutes), Some(receipt)) = (&self.stores.minutes, &receipt) {
                // Otherwise it ends by itself within a minute.
                let _ = minutes.release(receipt).await;
            }
            return Err(error);
        }
        if let Err(error) = self.commit_minute(receipt.as_ref()).await {
            self.refund(&job.attempt, hold).await;
            return Err(error);
        }
        Ok(receipt)
    }

    async fn reserve(self: &Arc<Self>, job: &Arc<Job>, hold: &Hold) -> Result<()> {
        // The ledger only learns that the job could not be written. This is why.
        let reason = Arc::new(Mutex::new(None));
        let (store, own, cell) = (self.stores.store.clone(), job.clone(), reason.clone());
        let create: OperationWrite = Box::new(move |db| {
            let result = store.create(db, &own);
            let done = result.is_ok();
            *cell.lock().unwrap_or_else(PoisonError::into_inner) = result.err();
            Ok(done)
        });
        let held = self.stores.budget.reserve_operation(hold, create, self.abort_write(job)).await;
        let reason = reason.lock().unwrap_or_else(PoisonError::into_inner).take();
        match (held, reason) {
            (Ok(true), _) => Ok(()),
            (Ok(false), _) => Err(Error::Conflict),
            (Err(StoreError::Conflict), Some(reason)) => Err(reason),
            (Err(StoreError::Unavailable), _) => {
                // The hold may exist. Nothing was sent, so it can go.
                self.refund(&job.attempt, hold).await;
                Err(Error::Failed)
            }
            (Err(StoreError::Exceeded(why)), _) if why != Shortage::Spent => {
                let (show, wait) = (|n| format!("{n} units"), self.waits.next(&hold.caps));
                Err(Error::Budget(Box::new(why.refusal(hold.estimate, show, None, wait))))
            }
            (Err(error), _) => Err(error.into()),
        }
    }

    fn abort_write(&self, job: &Arc<Job>) -> OperationWrite {
        let (store, job) = (self.stores.store.clone(), job.clone());
        Box::new(move |db| Ok(store.abort(db, &job).is_ok()))
    }

    /// Return the money of a job that certainly was not sent, and forget the job, however far it
    /// got in the database. The client waits for a moment at most. On a busy disk it goes on alone.
    async fn refund(self: &Arc<Self>, attempt: &str, hold: &Hold) {
        let (inner, attempt, hold) = (self.clone(), attempt.to_owned(), hold.clone());
        let running = Running::new(self);
        let work = tokio::spawn(async move {
            let _running = running;
            inner.try_refund(&attempt, &hold).await;
        });
        let _ = tokio::time::timeout(Duration::from_secs(2), work).await;
    }

    async fn try_refund(&self, attempt: &str, hold: &Hold) {
        for _ in 0..20 {
            let id = attempt.to_owned();
            match self.stored(move |store| store.attempt(&id)).await {
                // Job and hold are written together, so there is no hold either.
                Err(Error::Unavailable) => return,
                Ok(job) if matches!(job.phase, Phase::Pending | Phase::Dispatched) => {
                    let write = self.abort_write(&Arc::new(job));
                    if self.stores.budget.settle_operation(hold, Units(0), write).await.is_ok() {
                        return;
                    }
                }
                Ok(_) => break,
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        (self.settings.log)("A batch that was not sent still holds money. Reconcile it.");
    }

    async fn job(&self, caller: &Asker, owner: &str, handle: &str, cancel: bool) -> Result<Reply> {
        let (name, id) = (owner.to_owned(), handle.to_owned());
        let mut job = self.stored(move |store| store.job(&name, &id)).await?;
        let route = job.alias().and_then(|alias| self.routes.get(alias));
        let route = route.filter(|route| route.binding == job.route && self.may(caller, route));
        let route = route.ok_or(Error::Unavailable)?.clone();
        self.count(caller, &route.alias).await?;
        self.still(caller, owner).await?;
        if cancel {
            let own = job.clone();
            job = self.stored(move |store| store.claim_cancel(&own)).await?;
            if let Err(error) = self.still(caller, owner).await {
                self.stored(move |store| store.undo_cancel(&job)).await?;
                return Err(error);
            }
        }
        let Stores { store, http, .. } = &self.stores;
        let step = if cancel { Step::Cancel } else { Step::Refresh };
        let room = Some(self.room(caller)?);
        let asked = exchange(store, &**http, &route, job.clone(), step, room).await;
        let job = match asked {
            Ok(job) => job,
            Err(Failure { error, unsent, .. }) => {
                if unsent && cancel {
                    self.stored(move |store| store.undo_cancel(&job)).await?;
                }
                return Err(error);
            }
        };
        self.still(caller, owner).await?;
        Reply::json(&public_job(&job)?)
    }
}
