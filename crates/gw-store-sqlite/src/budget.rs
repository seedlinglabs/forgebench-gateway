//! The ledger behind `BudgetStore`. One thread owns the connection and commits every
//! waiting call together, each in its own savepoint.

use crate::calendar::{
    CLIENT_NAMESPACE, Labels, Period, TEAM_NAMESPACE, parse_binding, parse_scope, scope_name,
};
use crate::files::{FileId, open, with_suffix};
use crate::ledger::{
    Attempt, LedgerError, ScopeCap, amount, check_ledger, read_balance, read_binding,
    record_request, reserve_group, settle_group,
};
use crate::running::{Maker, Running};
use gw_types::{
    AttemptId, Balance, BoxFuture, BudgetStore, Cap, Hold, SettleFailure, StoreError, Units,
};
use rusqlite::{Connection, ErrorCode};
use std::collections::VecDeque;
use std::fs::{File, TryLockError};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

/// How long a call waits for other processes, as in Python.
const BUSY: Duration = Duration::from_secs(5);
/// How long a write goes on when nobody waits for it any more. Giving up on a refund or a
/// settlement leaves a hold that a person must reconcile.
const ALONE: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_millis(500);
/// A request ID is optional, so it never waits long.
const NOTE_BUSY: Duration = Duration::from_millis(100);
/// SQLite has no queue for its lock. Python's waiters look again only every 100 ms, so a
/// busy process that never let go would starve them. After this long without a break, step
/// back for a quarter of the time. On a slow disk one commit is longer than a turn.
const TURN: Duration = Duration::from_millis(50);
const SHORTEST_BREAK: Duration = Duration::from_millis(5);
const LONGEST_BREAK: Duration = Duration::from_millis(110);
/// Our own waiting starts as patient as Python's. From half time on we look more often:
/// one batch can carry many settlements.
const PATIENT_POLL: Duration = Duration::from_millis(50);
const URGENT_POLL: Duration = Duration::from_millis(5);
/// How often we look whether it is our turn, and for how long. As in `sqlite_writer.py`.
const TURN_POLL: Duration = Duration::from_millis(2);
const TURN_WAIT: Duration = Duration::from_millis(2_500);
const BATCH: usize = 128;
/// New reservations beyond this are refused. Settlements are always queued.
const MAX_WAITING: usize = 8192;

/// Part of a stored response or batch that must change together with the money.
///
/// It runs on the ledger's thread, inside the transaction. Return true after exactly one
/// transition. Never commit, roll back or do other I/O. It runs again if the database was
/// busy, which is safe because the first run was rolled back.
pub type OperationWrite = Box<dyn FnMut(&Connection) -> rusqlite::Result<bool> + Send>;

/// Why a settlement has no result yet. The hold is still there or already settled, never
/// lost, and settling again with the same amount can't charge twice.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettleError {
    /// Other processes kept the ledger locked. Nothing was written. Keep the hold and retry.
    Busy,
    /// The disk or the file failed, perhaps after the write. Keep the hold and retry.
    Unknown,
    /// The ledger's records don't allow this settlement. Repeating it can't help.
    Refused(StoreError),
}
impl SettleError {
    pub fn retryable(self) -> bool {
        !matches!(self, Self::Refused(_))
    }
}
impl From<SettleError> for StoreError {
    fn from(e: SettleError) -> Self {
        match e {
            SettleError::Busy | SettleError::Unknown => Self::Unavailable,
            SettleError::Refused(e) => e,
        }
    }
}

type Answer = Result<bool, SettleError>;

struct Reply {
    result: Answer,
    /// Comes back with a fresh hold, for a caller that has gone.
    abort: Option<OperationWrite>,
}

struct Terms {
    attempt: String,
    estimate: Units,
    caps: Arc<[Cap]>,
}
impl Terms {
    fn of(hold: &Hold) -> Arc<Self> {
        Arc::new(Self {
            attempt: hold.attempt.0.clone(),
            estimate: hold.estimate,
            caps: hold.caps.clone(),
        })
    }
}

enum Action {
    /// The calendar date is fixed when the call starts, not when its turn comes.
    Reserve {
        labels: Labels,
        create: Option<OperationWrite>,
        abort: Option<OperationWrite>,
    },
    Settle {
        actual: Units,
        finish: Option<OperationWrite>,
    },
    Note {
        provider: String,
        id: String,
    },
    /// This gateway won't settle the hold. Nothing is written.
    Leave,
}

struct Write {
    terms: Arc<Terms>,
    action: Action,
    since: Instant,
    reply: Option<oneshot::Sender<Reply>>,
}
impl Write {
    fn refund(terms: Arc<Terms>, finish: Option<OperationWrite>) -> Self {
        let action = Action::Settle { actual: Units(0), finish };
        Self { terms, action, since: Instant::now(), reply: None }
    }
    /// True while another try is worth it after the lock could not be had.
    fn patient(&self) -> bool {
        let watched = self.reply.as_ref().is_some_and(|reply| !reply.is_closed());
        !self.is_note() && self.since.elapsed() < if watched { BUSY } else { ALONE }
    }
    /// A callback gets a transaction of its own, so its mistakes stay its own.
    fn alone(&self) -> bool {
        matches!(
            self.action,
            Action::Reserve { create: Some(_), .. } | Action::Settle { finish: Some(_), .. }
        )
    }
    /// Whether the hold belongs to one running request. A batch can take a day.
    fn runs(&self) -> bool {
        matches!(self.action, Action::Reserve { create: None, .. })
    }
    fn is_note(&self) -> bool {
        matches!(self.action, Action::Note { .. })
    }
}

type Balances = Result<Vec<Balance>, StoreError>;
enum Job {
    Write(Write),
    Read(Vec<ScopeCap>, Instant, oneshot::Sender<Balances>),
    /// True once delayed settlements had their last try.
    Flush(oneshot::Sender<()>, bool),
}

/// Budgets in one local file that every gateway process on this host shares.
///
/// Create one per process and share it. All its calls then queue in order for one writer
/// and never compete with each other for the file.
pub struct SqliteBudget {
    jobs: Sender<Job>,
    waiting: Arc<AtomicUsize>,
    maker: Maker,
}

impl SqliteBudget {
    /// Use the ledger whose identity [`prepare_budget_db`](crate::prepare_budget_db) returned.
    /// The identity is checked again in every transaction. Opens the file on first use.
    pub fn new(path: &Path, ledger_id: &str) -> std::io::Result<Self> {
        let (jobs, queue) = channel();
        let waiting = Arc::new(AtomicUsize::new(0));
        let maker = Maker::new();
        let worker = Worker {
            path: path.to_owned(),
            ledger_id: ledger_id.to_owned(),
            open: None,
            waiting: VecDeque::new(),
            later: Vec::new(),
            retry_at: Instant::now(),
            locked: false,
            running: Running::new(maker),
            depth: waiting.clone(),
        };
        std::thread::Builder::new()
            .name("gw-sqlite-budget".into())
            .spawn(move || worker.run(&queue))?;
        Ok(Self { jobs, waiting, maker })
    }

    fn send(&self, job: Job) -> Result<(), StoreError> {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        // Fails only if the thread died, so nothing was written.
        self.jobs.send(job).map_err(|_| StoreError::Unavailable)
    }

    async fn write(&self, hold: &Hold, action: Action) -> Answer {
        let (reply, answer) = oneshot::channel();
        let terms = Terms::of(hold);
        let reserving = matches!(action, Action::Reserve { .. });
        if reserving && self.waiting.load(Ordering::Relaxed) >= MAX_WAITING {
            return Err(SettleError::Busy);
        }
        self.send(Job::Write(Write {
            terms: terms.clone(),
            action,
            since: Instant::now(),
            reply: Some(reply),
        }))
        .map_err(|_| SettleError::Unknown)?;
        let mut ticket = Ticket { answer, terms: reserving.then_some(terms), jobs: &self.jobs };
        let reply = (&mut ticket.answer).await;
        ticket.terms = None;
        reply.map_or(Err(SettleError::Unknown), |reply| reply.result)
    }

    /// [`BudgetStore::settle`] with an error that says whether to try again. After a retryable
    /// one the provider's answer can go to the client, and the settlement can be repeated in
    /// the background with the same hold and amount.
    pub async fn try_settle(&self, hold: &Hold, actual: Units) -> Result<(), SettleError> {
        self.write(hold, Action::Settle { actual, finish: None }).await.map(drop)
    }

    /// Hold money and create a pending operation in one transaction. If the caller goes away
    /// before it learns of a fresh hold, the refund runs with `abort`.
    pub async fn reserve_operation(
        &self,
        hold: &Hold,
        create: OperationWrite,
        abort: OperationWrite,
    ) -> Result<bool, StoreError> {
        let labels = now();
        let action = Action::Reserve { labels, create: Some(create), abort: Some(abort) };
        Ok(self.write(hold, action).await?)
    }

    /// Settle an operation's hold and finish the operation in one transaction.
    /// False means the same settlement was already recorded and `finish` did not run.
    pub async fn settle_operation(
        &self,
        hold: &Hold,
        actual: Units,
        finish: OperationWrite,
    ) -> Result<bool, SettleError> {
        self.write(hold, Action::Settle { actual, finish: Some(finish) }).await
    }
}

/// Watches over a reservation until its caller has the answer. A caller that leaves
/// earlier can't have sent anything, so a fresh hold goes back.
struct Ticket<'a> {
    answer: oneshot::Receiver<Reply>,
    terms: Option<Arc<Terms>>,
    jobs: &'a Sender<Job>,
}
impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        let Some(terms) = self.terms.take() else { return };
        // After close, either the worker's send fails and it refunds, or the answer is here.
        self.answer.close();
        if let Ok(Reply { result: Ok(true), abort }) = self.answer.try_recv() {
            let _ = self.jobs.send(Job::Write(Write::refund(terms, abort)));
        }
    }
}

impl BudgetStore for SqliteBudget {
    fn new_attempt(&self) -> AttemptId {
        AttemptId(self.maker.attempt())
    }

    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
        let action = Action::Reserve { labels: now(), create: None, abort: None };
        Box::pin(async move { Ok(self.write(hold, action).await?) })
    }

    fn settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move { Ok(self.try_settle(hold, actual).await?) })
    }

    /// Here `Unavailable` can also mean that a cap changed. Repeating the call then can't help.
    fn try_settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), SettleFailure>> {
        Box::pin(async move {
            SqliteBudget::try_settle(self, hold, actual).await.map_err(|error| match error {
                SettleError::Refused(error) => SettleFailure::Refused(error),
                SettleError::Busy | SettleError::Unknown => SettleFailure::Retry,
            })
        })
    }

    fn leave_pending<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        // The worker only forgets a name, so nobody waits for it.
        let sent = self.send(Job::Write(Write {
            terms: Terms::of(hold),
            action: Action::Leave,
            since: Instant::now(),
            reply: None,
        }));
        Box::pin(std::future::ready(sent))
    }

    fn note_request<'a>(
        &'a self,
        hold: &'a Hold,
        provider: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let action = Action::Note { provider: provider.to_owned(), id: id.to_owned() };
            let _ = self.write(hold, action).await;
        })
    }

    fn balances<'a>(
        &'a self,
        caps: &'a [Cap],
    ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>> {
        Box::pin(async move {
            let scopes = scopes_at(caps, &now()).map_err(|e| e.store())?;
            let bounds = caps.iter().flat_map(periods).map(|(period, _)| period.bound());
            let (reply, answer) = oneshot::channel();
            self.send(Job::Read(scopes, Instant::now(), reply))?;
            let balances = answer.await.map_err(|_| StoreError::Unavailable)??;
            Ok(bounds.zip(balances).collect())
        })
    }

    /// Waits for everything queued so far, for at most `limit`. Holds without a settlement
    /// stay pending for reconciliation.
    fn close(&self, limit: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let (reply, done) = oneshot::channel();
            if self.send(Job::Flush(reply, false)).is_ok() {
                let _ = tokio::time::timeout(limit, done).await;
            }
        })
    }
}

fn now() -> Labels {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    Labels::at(i64::try_from(now).unwrap_or(0))
}

fn periods(cap: &Cap) -> impl Iterator<Item = (Period, Units)> {
    [(Period::Day, cap.daily), (Period::Month, cap.monthly)]
        .into_iter()
        .filter_map(|(period, cap)| Some((period, cap?)))
}

/// `client:ID` and `team:ID`, as Valkey names them, become the scopes Python writes to SQLite.
fn scopes_at(caps: &[Cap], labels: &Labels) -> Result<Vec<ScopeCap>, LedgerError> {
    let mut scopes: Vec<ScopeCap> = Vec::new();
    for cap in caps {
        let (namespace, owner) = match cap.scope.split_once(':') {
            Some(("client", owner)) => (CLIENT_NAMESPACE, owner),
            Some(("team", owner)) => (TEAM_NAMESPACE, owner),
            _ => return Err(LedgerError::Invalid("Expected a client or team budget scope")),
        };
        for (period, limit) in periods(cap) {
            let scope = scope_name(namespace, owner, period, labels.get(period));
            if parse_scope(&scope).is_none() || scopes.iter().any(|s| s.scope == scope) {
                return Err(LedgerError::Invalid("Expected distinct budget scopes"));
            }
            scopes.push(ScopeCap { scope, cap: limit });
        }
    }
    if scopes.is_empty() {
        return Err(LedgerError::Invalid("Expected a budget scope"));
    }
    Ok(scopes)
}

/// The dates an attempt was admitted under. A call that ends after midnight still belongs
/// to the day it started. The ledger's own rules then compare every scope and cap.
fn admitted_labels(db: &Connection, attempt: &str) -> Result<Labels, LedgerError> {
    let mut labels = now();
    if let Some((_, binding)) = read_binding(db, attempt)?
        && let Some((scopes, _)) = parse_binding(&binding)
    {
        for parts in scopes.iter().filter_map(|scope| parse_scope(scope)) {
            match parts.period {
                Period::Day => labels.day = parts.label,
                Period::Month => labels.month = parts.label,
            }
        }
    }
    Ok(labels)
}

struct Open {
    db: Connection,
    /// The file when this connection last matched it.
    id: FileId,
}

struct Worker {
    path: PathBuf,
    ledger_id: String,
    open: Option<Open>,
    waiting: VecDeque<Job>,
    /// Settlements that nobody waits for, after a failure that may pass.
    later: Vec<Write>,
    retry_at: Instant,
    /// The last try ended because another process kept the lock.
    locked: bool,
    running: Running,
    depth: Arc<AtomicUsize>,
}

enum Failure {
    /// Another process holds the lock. Nothing was written.
    Busy,
    Other,
}
impl From<rusqlite::Error> for Failure {
    fn from(e: rusqlite::Error) -> Self {
        match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Self::Busy,
            _ => Self::Other,
        }
    }
}
impl From<std::io::Error> for Failure {
    fn from(_: std::io::Error) -> Self {
        Self::Other
    }
}
impl From<LedgerError> for Failure {
    fn from(e: LedgerError) -> Self {
        match e {
            LedgerError::Sqlite(e) => e.into(),
            _ => Self::Other,
        }
    }
}

impl Worker {
    fn run(mut self, queue: &Receiver<Job>) {
        let mut turn = Instant::now();
        loop {
            if !self.later.is_empty() && self.retry_at <= Instant::now() {
                self.waiting.extend(self.later.drain(..).map(Job::Write));
            }
            if self.waiting.is_empty() {
                if let Ok(job) = queue.try_recv() {
                    self.waiting.push_back(job);
                } else if self.later.is_empty() {
                    match queue.recv() {
                        Ok(job) => self.waiting.push_back(job),
                        // Every store and ticket is gone.
                        Err(_) => return,
                    }
                    turn = Instant::now();
                } else {
                    let pause = self.retry_at.saturating_duration_since(Instant::now());
                    match queue.recv_timeout(pause) {
                        Ok(job) => self.waiting.push_back(job),
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => std::thread::sleep(pause),
                    }
                    turn = Instant::now();
                }
            }
            let busy = turn.elapsed();
            if busy > TURN {
                std::thread::sleep((busy / 4).clamp(SHORTEST_BREAK, LONGEST_BREAK));
                turn = Instant::now();
            }
            while self.waiting.len() < BATCH {
                match queue.try_recv() {
                    Ok(job) => self.waiting.push_back(job),
                    Err(_) => break,
                }
            }
            match self.waiting.pop_front() {
                Some(Job::Write(Write { terms, action: Action::Leave, .. })) => {
                    self.depth.fetch_sub(1, Ordering::Relaxed);
                    self.running.ended(&terms.attempt);
                }
                Some(Job::Write(first)) => {
                    let batch = self.batch(first);
                    self.write(batch);
                }
                Some(Job::Read(scopes, _, reply)) => {
                    self.depth.fetch_sub(1, Ordering::Relaxed);
                    let answer = self.read(&scopes).map_err(|failure| {
                        self.locked |= matches!(failure, Failure::Busy);
                        StoreError::Unavailable
                    });
                    let _ = reply.send(answer.and_then(|result| result));
                }
                Some(Job::Flush(reply, false)) if !self.later.is_empty() => {
                    // One more try before the process ends.
                    self.waiting.push_front(Job::Flush(reply, true));
                    for write in self.later.drain(..) {
                        self.waiting.push_front(Job::Write(write));
                    }
                }
                Some(Job::Flush(reply, _)) => {
                    self.depth.fetch_sub(1, Ordering::Relaxed);
                    let _ = reply.send(());
                }
                None => {}
            }
            if std::mem::take(&mut self.locked) {
                self.waiting.extend(queue.try_iter());
                self.expire();
            }
        }
    }

    /// Everyone here sat through the wait that just failed. Whoever has waited long enough
    /// gets the same answer now, instead of another wait for every batch in the queue.
    fn expire(&mut self) {
        for job in std::mem::take(&mut self.waiting) {
            match job {
                Job::Write(write) if !write.patient() => self.answer(write, Err(SettleError::Busy)),
                Job::Read(_, since, reply) if since.elapsed() >= BUSY => {
                    self.depth.fetch_sub(1, Ordering::Relaxed);
                    let _ = reply.send(Err(StoreError::Unavailable));
                }
                job => self.waiting.push_back(job),
            }
        }
    }

    /// The first write and those right behind it that can share its transaction.
    fn batch(&mut self, first: Write) -> Vec<Write> {
        let (alone, note) = (first.alone(), first.is_note());
        let mut batch = vec![first];
        while !alone && batch.len() < BATCH {
            match self.waiting.pop_front() {
                Some(Job::Write(next))
                    if !next.alone()
                        && next.is_note() == note
                        && !matches!(next.action, Action::Leave) =>
                {
                    batch.push(next);
                }
                Some(other) => {
                    self.waiting.push_front(other);
                    break;
                }
                None => break,
            }
        }
        batch
    }

    fn write(&mut self, mut batch: Vec<Write>) {
        // A reservation whose caller has left never starts. Everything else must run.
        batch.retain(|write| {
            let gone = matches!(write.action, Action::Reserve { .. })
                && write.reply.as_ref().is_some_and(oneshot::Sender::is_closed);
            if gone {
                self.finished(write);
            }
            !gone
        });
        if batch.is_empty() {
            return;
        }
        match self.transaction(&mut batch) {
            Ok(results) => {
                for (write, result) in batch.into_iter().zip(results) {
                    self.answer(write, result);
                }
            }
            Err(failure) => {
                // The error may have left the connection in doubt. Start afresh.
                self.open = None;
                self.running.undo();
                let busy = matches!(failure, Failure::Busy);
                self.locked |= busy;
                for write in batch.into_iter().rev() {
                    if busy && write.patient() {
                        self.waiting.push_front(Job::Write(write));
                    } else {
                        let error = if busy { SettleError::Busy } else { SettleError::Unknown };
                        self.answer(write, Err(error));
                    }
                }
            }
        }
    }

    fn finished(&self, write: &Write) {
        // Refunds are queued by the worker or a ticket and were never counted.
        if write.reply.is_some() {
            self.depth.fetch_sub(1, Ordering::Relaxed);
        }
    }

    fn answer(&mut self, mut write: Write, result: Answer) {
        self.finished(&write);
        let abort = match &mut write.action {
            Action::Reserve { abort, .. } => abort.take(),
            _ => None,
        };
        let abort = match write.reply.take() {
            Some(reply) => match reply.send(Reply { result, abort }) {
                Ok(()) => return,
                Err(reply) => reply.abort,
            },
            None => abort,
        };
        // Nobody heard the answer, so what is left to do is up to us.
        match write.action {
            Action::Reserve { .. } if result == Ok(true) => {
                self.waiting.push_front(Job::Write(Write::refund(write.terms, abort)));
            }
            Action::Settle { .. }
                if result == Err(SettleError::Unknown) && write.since.elapsed() < ALONE =>
            {
                self.retry_at = Instant::now() + RETRY;
                self.later.push(write);
            }
            _ => {}
        }
    }

    /// The connection, reopened if the file was replaced or changed by anyone else.
    /// SQLite's own change counter would miss a backup copied over the file.
    fn connection(&mut self, wait: Duration) -> Result<&mut Connection, Failure> {
        let id = FileId::of(&std::fs::metadata(&self.path)?);
        if self.open.as_ref().is_none_or(|open| open.id != id) {
            self.open = None;
            self.open = Some(Open { db: open(&self.path, true, wait)?, id });
        }
        self.open.as_mut().map(|open| &mut open.db).ok_or(Failure::Other)
    }

    /// Queue behind other gateway processes with a `flock` on the identity file, which Python
    /// takes too. Python looks every 2 ms while it holds the turn, so without one we starve.
    /// SQLite's own lock protects the data. This is only about order, so failing is harmless.
    fn turn(&self) -> Option<File> {
        // Never the ledger itself: closing that would drop SQLite's locks.
        let file = File::open(with_suffix(&self.path, ".ledger-id")).ok()?;
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => return Some(file),
                // A stopped process can't keep the others out.
                Err(TryLockError::WouldBlock) if start.elapsed() < TURN_WAIT => {
                    std::thread::sleep(TURN_POLL);
                }
                // Whoever has the turn or gave up on it now competes for SQLite's lock alone.
                Err(_) => return Some(file),
            }
        }
    }

    fn begin(&mut self, sql: &str, wait: bool) -> Result<(), Failure> {
        let ledger_id = self.ledger_id.clone();
        // Held until the transaction has begun.
        let turn = if wait && sql == "BEGIN IMMEDIATE" { self.turn() } else { None };
        for _ in 0..3 {
            let db = self.connection(if wait { BUSY } else { NOTE_BUSY })?;
            if wait {
                db.busy_handler(Some(if turn.is_some() { poll_in_turn } else { poll }))?;
            } else {
                db.busy_timeout(NOTE_BUSY)?;
            }
            db.execute_batch(sql)?;
            // Reads the first page, which takes the lock a plain BEGIN leaves for later.
            check_ledger(db, &ledger_id)?;
            let id = FileId::of(&std::fs::metadata(&self.path)?);
            // The locked file must still be the one at this path. Other processes'
            // commits while we waited are fine, since the lock came after them.
            if self.open.as_ref().is_some_and(|open| open.id.file == id.file) {
                return Ok(());
            }
            self.open = None;
        }
        Err(Failure::Other)
    }

    fn transaction(&mut self, batch: &mut [Write]) -> Result<Vec<Answer>, Failure> {
        self.begin("BEGIN IMMEDIATE", !batch.iter().all(Write::is_note))?;
        let open = self.open.as_mut().ok_or(Failure::Other)?;
        let db = &open.db;
        let mut results = Vec::with_capacity(batch.len());
        for write in batch.iter_mut() {
            db.prepare_cached("SAVEPOINT attempt")?.execute([])?;
            let result = catch_unwind(AssertUnwindSafe(|| run(db, write, &mut self.running)))
                .unwrap_or(Err(LedgerError::Corrupt));
            if db.is_autocommit() {
                // SQLite gave up the whole transaction, or a callback ended it.
                return Err(Failure::Other);
            }
            // A repeated reservation can have registered new scopes. Undo those too.
            let keep = match (&result, &write.action) {
                (Ok(fresh), Action::Reserve { .. }) => *fresh,
                (Ok(_), _) => true,
                (Err(_), _) => false,
            };
            if !keep {
                db.prepare_cached("ROLLBACK TO attempt")?.execute([])?;
            }
            db.prepare_cached("RELEASE attempt")?.execute([])?;
            results.push(result.map_err(|e| match e {
                // A failed read or write in this savepoint, not a decision.
                LedgerError::Io(_) | LedgerError::Sqlite(_) => SettleError::Unknown,
                e => SettleError::Refused(e.store()),
            }));
        }
        db.execute_batch("COMMIT")?;
        self.running.keep();
        // Remember our own change, so that only someone else's makes us reopen.
        if let Ok(info) = std::fs::metadata(&self.path) {
            let id = FileId::of(&info);
            if id.file == open.id.file {
                open.id = id;
            }
        }
        Ok(results)
    }

    fn read(&mut self, scopes: &[ScopeCap]) -> Result<Balances, Failure> {
        if let Err(failure) = self.begin("BEGIN", true) {
            // The transaction may be open and hold a lock. Closing ends both.
            self.open = None;
            return Err(failure);
        }
        let open = self.open.as_ref().ok_or(Failure::Other)?;
        let balances: Result<Vec<Balance>, LedgerError> =
            scopes.iter().map(|scope| read_balance(&open.db, scope)).collect();
        if open.db.execute_batch("ROLLBACK").is_err() {
            self.open = None;
        }
        Ok(balances.map_err(|e| e.store()))
    }
}

/// As `poll`, for a process that has queued for its turn.
fn poll_in_turn(tries: i32) -> bool {
    let limit = i32::try_from(BUSY.as_millis() / TURN_POLL.as_millis()).unwrap_or(i32::MAX);
    if tries < limit {
        std::thread::sleep(TURN_POLL);
    }
    tries < limit
}

/// SQLite calls this while another process has the lock. False gives up.
fn poll(tries: i32) -> bool {
    let tries = u32::try_from(tries).unwrap_or(u32::MAX);
    let first = [1, 2, 5, 10, 20].map(Duration::from_millis);
    let ramp: Duration = first.iter().sum();
    let quick = u32::try_from(first.len()).unwrap_or(0);
    let half = u32::try_from((BUSY / 2).as_millis() / PATIENT_POLL.as_millis()).unwrap_or(0);
    let (wait, waited) = match first.get(tries as usize) {
        Some(wait) => (*wait, Duration::ZERO),
        None if tries - quick < half => (PATIENT_POLL, ramp + PATIENT_POLL * (tries - quick)),
        None => {
            let urgent = (tries - quick - half).min(10_000);
            (URGENT_POLL, ramp + PATIENT_POLL * half + URGENT_POLL * urgent)
        }
    };
    if waited >= BUSY {
        return false;
    }
    std::thread::sleep(wait);
    true
}

fn run(db: &Connection, write: &mut Write, running: &mut Running) -> Result<bool, LedgerError> {
    let runs = write.runs();
    let terms = &write.terms;
    let attempt = Attempt::new(&terms.attempt, terms.estimate)?;
    if let Action::Reserve { labels, create, .. } = &mut write.action {
        let scopes = scopes_at(&terms.caps, labels)?;
        let why = |balances: &[i128]| running.shortage(db, &scopes, attempt.estimate, balances);
        let fresh = reserve_group(db, &scopes, &attempt, create.as_mut().map(|f| f as _), why)?;
        if fresh && runs {
            running.began(&terms.attempt, attempt.estimate, scopes);
        }
        return Ok(fresh);
    }
    let scopes = scopes_at(&terms.caps, &admitted_labels(db, &terms.attempt)?)?;
    match &mut write.action {
        Action::Settle { actual, finish } => {
            let finish = finish.as_mut().map(|f| f as _);
            let settled = settle_group(db, &scopes, &attempt, amount(*actual)?, finish);
            // A refused settlement is final too. Failures that may pass are not.
            if !matches!(settled, Err(LedgerError::Io(_) | LedgerError::Sqlite(_))) {
                running.ended(&terms.attempt);
            }
            settled
        }
        Action::Note { provider, id } => record_request(db, &scopes, &attempt, provider, id),
        Action::Reserve { .. } | Action::Leave => Err(LedgerError::Corrupt),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_is_bounded() {
        let start = Instant::now();
        assert!((0..).take_while(|tries| poll(*tries)).count() > 300);
        assert!(start.elapsed() >= BUSY && start.elapsed() < BUSY * 2);
        assert!(!poll(i32::MAX));
    }
}
