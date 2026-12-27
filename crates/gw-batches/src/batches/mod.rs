//! Batches: one job at the provider, one hold in the budget, one settlement.
//!
//! | Phase | Meaning | After a crash |
//! | --- | --- | --- |
//! | `pending` | Money is held. Nothing was sent | An operator releases it |
//! | `dispatched` | The one POST may have been sent | An operator finds the job at the provider and binds it, or makes sure that there is none |
//! | `live` | The provider's ID is known | The poller goes on |
//! | `reporting` | The job ended. Its results are still to be checked | The poller goes on |
//! | `done` | Settled, results attached | Nothing to do |
//!
//! Each change compares the job with what the caller last saw. Of two processes, one wins and the
//! other gets [`Error::Conflict`].

pub(crate) mod evidence;
pub(crate) mod exchange;
pub(crate) mod output;
pub(crate) mod pricing;

use crate::error::{EVIDENCE, Error, Result};
use crate::files::File;
use crate::store::{BatchStore, Cells, Listing, Page, cells, one, rows};
use crate::text::{fingerprint, get, is_hex, object, same, token};
use gw_store_sqlite::reconcile::{attempt_states, settle_states};
use gw_types::{AttemptId, Cap, Hold, Units, Value};
use rusqlite::{Connection, OptionalExtension, params};
use std::sync::Arc;

pub(crate) const COLUMNS: &str =
    "digest,file_digest,attempt,owner,route,locator,phase,revision,envelope";

/// How far a job is. See the table above.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum Phase {
    Pending,
    Dispatched,
    Live,
    Reporting,
    Done,
}

impl Phase {
    /// The name in the database.
    pub fn name(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dispatched => "dispatched",
            Self::Live => "live",
            Self::Reporting => "reporting",
            Self::Done => "done",
        }
    }

    fn read(name: &str) -> Option<Self> {
        [Self::Pending, Self::Dispatched, Self::Live, Self::Reporting, Self::Done]
            .into_iter()
            .find(|phase| phase.name() == name)
    }
}

/// One batch. The members are those of Python's `Job`, in its order.
#[derive(Clone, PartialEq, Debug)]
pub struct Job {
    /// `batch_fb_` and 64 hexadecimal digits.
    pub handle: String,
    /// Fingerprint of the client key.
    pub owner: String,
    /// Fingerprint of alias, model, endpoint and provider key.
    pub route: String,
    /// The client's file.
    pub input_handle: String,
    /// The provider's file.
    pub input_remote: String,
    /// The attempt in the budget.
    pub attempt: String,
    /// Prices, caps and row IDs, fixed at submission.
    pub quote: Value,
    /// Sent as metadata. It proves which submission made a job at the provider.
    pub marker: String,
    /// The client's metadata.
    pub metadata: Option<Value>,
    /// The provider's ID.
    pub remote: Option<String>,
    /// The last checked answer of the provider.
    pub snapshot: Option<Value>,
    /// Handle of the result file.
    pub output: Option<String>,
    /// Handle of the file of failed requests.
    pub errors: Option<String>,
    /// The one cancel may have been sent.
    pub cancel_sent: bool,
    /// See [`Phase`].
    pub phase: Phase,
    /// Goes up with each change.
    pub revision: u64,
}

pub(crate) fn is_handle(text: &str) -> bool {
    text.strip_prefix("batch_fb_").is_some_and(|id| is_hex(id, 64))
}

/// The provider's result file that a snapshot names.
pub(crate) fn result_id<'a>(snapshot: &'a Value, kind: &str) -> Option<&'a str> {
    let name = if kind == "output" { "output_file_id" } else { "error_file_id" };
    get(snapshot, name)?.as_str()
}

fn optional(value: &Option<String>) -> Value {
    value.as_deref().map_or(Value::Null, Value::from)
}

impl Job {
    /// A new job for a file that was just read back, before anything is held.
    pub(crate) fn pending(
        file: &File,
        quote: Value,
        metadata: Option<Value>,
        attempt: AttemptId,
    ) -> Self {
        Self {
            handle: format!("batch_fb_{}", token::<32>()),
            owner: file.owner.clone(),
            route: file.route.clone(),
            input_handle: file.handle.clone(),
            input_remote: file.upstream.clone(),
            attempt: attempt.0,
            quote,
            marker: token::<32>(),
            metadata,
            remote: None,
            snapshot: None,
            output: None,
            errors: None,
            cancel_sent: false,
            phase: Phase::Pending,
            revision: 0,
        }
    }

    /// The amount held for the whole batch.
    pub fn estimate(&self) -> Result<Units> {
        let estimate = self.quote.get("estimate").and_then(Value::as_u64).ok_or(EVIDENCE)?;
        Ok(Units(estimate.into()))
    }

    pub(crate) fn hold(&self, caps: Arc<[Cap]>) -> Result<Hold> {
        Ok(Hold { attempt: AttemptId(self.attempt.clone()), estimate: self.estimate()?, caps })
    }

    pub(crate) fn binding(&self) -> &Value {
        self.quote.get("binding").unwrap_or(&Value::Null)
    }

    pub(crate) fn alias(&self) -> Option<&str> {
        self.binding().get("model")?.as_str()
    }

    fn digest(&self) -> String {
        fingerprint(&[&self.handle])
    }

    fn locator(&self) -> Option<String> {
        self.remote.as_ref().map(|remote| fingerprint(&["openai", remote]))
    }

    fn index(&self) -> [Option<String>; 8] {
        [
            Some(self.digest()),
            Some(fingerprint(&[&self.input_handle])),
            Some(self.attempt.clone()),
            Some(self.owner.clone()),
            Some(self.route.clone()),
            self.locator(),
            Some(self.phase.name().to_owned()),
            Some(self.revision.to_string()),
        ]
    }

    fn write(&self) -> Value {
        object([
            ("handle", self.handle.as_str().into()),
            ("owner", self.owner.as_str().into()),
            ("route", self.route.as_str().into()),
            ("input_handle", self.input_handle.as_str().into()),
            ("input_remote", self.input_remote.as_str().into()),
            ("attempt", self.attempt.as_str().into()),
            ("quote", self.quote.clone()),
            ("marker", self.marker.as_str().into()),
            ("metadata", self.metadata.clone().unwrap_or(Value::Null)),
            ("remote", optional(&self.remote)),
            ("snapshot", self.snapshot.clone().unwrap_or(Value::Null)),
            ("output", optional(&self.output)),
            ("errors", optional(&self.errors)),
            ("cancel_sent", self.cancel_sent.into()),
            ("phase", self.phase.name().into()),
            ("revision", self.revision.into()),
        ])
    }

    fn read(mut value: Value) -> Option<Self> {
        if value.as_object()?.len() != 16 {
            return None;
        }
        let mut take = |name: &str| value.remove(name);
        let text = |value: Option<Value>| match value? {
            Value::String(text) => Some(text),
            _ => None,
        };
        // The outer `None` is a wrong type.
        let maybe = |value: Option<Value>| match value? {
            Value::Null => Some(None),
            Value::String(text) => Some(Some(text)),
            _ => None,
        };
        let tree = |value: Option<Value>| match value? {
            Value::Null => Some(None),
            value @ Value::Object(_) => Some(Some(value)),
            _ => None,
        };
        Some(Self {
            handle: text(take("handle"))?,
            owner: text(take("owner"))?,
            route: text(take("route"))?,
            input_handle: text(take("input_handle"))?,
            input_remote: text(take("input_remote"))?,
            attempt: text(take("attempt"))?,
            quote: tree(take("quote"))??,
            marker: text(take("marker"))?,
            metadata: tree(take("metadata"))?,
            remote: maybe(take("remote"))?,
            snapshot: tree(take("snapshot"))?,
            output: maybe(take("output"))?,
            errors: maybe(take("errors"))?,
            cancel_sent: take("cancel_sent")?.as_bool()?,
            phase: Phase::read(&text(take("phase"))?)?,
            revision: take("revision")?.as_u64()?,
        })
    }
}

impl BatchStore {
    fn seal_job(&self, job: &Job) -> Result<Vec<u8>> {
        self.ledger.seal("batch-job", vec![job.write()])
    }

    /// The index is not encrypted, so every column has to agree with the envelope.
    pub(crate) fn decode_job(&self, row: &Cells, owner: Option<&str>) -> Result<Job> {
        let (kind, mut rest) = self.ledger.unseal(&row.envelope)?;
        let job = rest.pop().and_then(Job::read).ok_or(Error::Failed)?;
        let fine = kind == "batch-job"
            && rest.is_empty()
            && row.text == job.index()
            && owner.is_none_or(|owner| owner == job.owner)
            && is_handle(&job.handle);
        if fine { Ok(job) } else { Err(Error::Unavailable) }
    }

    fn find_job(&self, db: &Connection, owner: &str, handle: &str) -> Result<Job> {
        if !is_handle(handle) {
            return Err(Error::Unavailable);
        }
        let sql = format!("SELECT {COLUMNS} FROM batch_jobs WHERE digest=? AND owner=?");
        let digest = fingerprint(&[handle]);
        let row = db.prepare_cached(&sql)?.query_row([&*digest, owner], cells).optional()?;
        self.decode_job(&row.ok_or(Error::Unavailable)?, Some(owner))
    }

    /// One job of this owner. A job without the provider's ID doesn't exist for the client.
    pub fn job(&self, owner: &str, handle: &str) -> Result<Job> {
        let job = self.ledger.read(|db| self.find_job(db, owner, handle))?;
        if job.remote.is_some() { Ok(job) } else { Err(Error::Unavailable) }
    }

    /// The owner's jobs on these routes, and whether there are more.
    pub fn jobs<T>(
        &self,
        owner: &str,
        routes: &[String],
        page: &Page,
        make: impl Fn(Job) -> Result<T>,
    ) -> Result<(Vec<T>, bool)> {
        let from = Listing {
            table: "batch_jobs",
            columns: COLUMNS,
            filter: "locator IS NOT NULL",
            is_handle,
            owner,
            routes,
        };
        self.page(&from, page, |row| self.decode_job(row, Some(owner)).and_then(&make))
    }

    fn check_input(&self, db: &Connection, job: &Job) -> Result<()> {
        let file = self.find_file(db, &job.owner, &job.input_handle)?;
        let fine = file.route == job.route
            && file.upstream == job.input_remote
            && same(&file.contract, job.binding())
            && file.kind() == "input";
        if fine { Ok(()) } else { Err(Error::Unavailable) }
    }

    /// Refuse a second batch from one file early. [`create`](Self::create) decides.
    pub fn check_unused(&self, file: &File) -> Result<()> {
        self.ledger.read(|db| {
            let sql = "SELECT 1 FROM batch_jobs WHERE file_digest=?";
            if db.prepare(sql)?.exists([file.digest()])? { Err(Error::Conflict) } else { Ok(()) }
        })
    }

    /// Record a pending job. Runs in the transaction that holds the money.
    pub fn create(&self, db: &Connection, job: &Job) -> Result<()> {
        self.ledger.verify(db)?;
        self.check_input(db, job)?;
        if job.phase != Phase::Pending || job.revision != 0 {
            return Err(Error::Conflict);
        }
        let sql = format!(
            "INSERT INTO batch_jobs ({COLUMNS}) VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT DO NOTHING"
        );
        let [digest, file, attempt, owner, route, locator, phase, _] = job.index();
        let envelope = self.seal_job(job)?;
        let values =
            params![digest, file, attempt, owner, route, locator, phase, job.revision, envelope];
        one(db.execute(&sql, values)?, Error::Conflict)
    }

    /// Forget a job that certainly was not sent. Runs in the transaction that returns the money.
    ///
    /// Anyone may do this to a pending job. To a dispatched one, only the request that dispatched
    /// it, before it handed the POST to the provider client or after proof that no byte left.
    pub fn abort(&self, db: &Connection, job: &Job) -> Result<()> {
        self.ledger.verify(db)?;
        if !matches!(job.phase, Phase::Pending | Phase::Dispatched)
            || self.find_job(db, &job.owner, &job.handle)? != *job
        {
            return Err(Error::Conflict);
        }
        let sql = "DELETE FROM batch_jobs WHERE digest=? AND phase=? AND revision=?";
        one(
            db.execute(sql, params![job.digest(), job.phase.name(), job.revision])?,
            Error::Conflict,
        )
    }

    /// Store a changed job if nobody else changed it since `job` was read. A late answer can
    /// neither reopen a finished job nor undo a cancellation.
    fn replace(&self, db: &Connection, job: &Job, change: impl FnOnce(&mut Job)) -> Result<Job> {
        if self.find_job(db, &job.owner, &job.handle)? != *job {
            return Err(Error::Conflict);
        }
        let mut next = job.clone();
        change(&mut next);
        next.revision = job.revision.checked_add(1).ok_or(Error::Failed)?;
        let sql = "UPDATE OR IGNORE batch_jobs SET locator=?, phase=?, revision=?, envelope=? \
                   WHERE digest=? AND phase=? AND revision=?";
        let values = params![
            next.locator(),
            next.phase.name(),
            next.revision,
            self.seal_job(&next)?,
            job.digest(),
            job.phase.name(),
            job.revision
        ];
        one(db.execute(sql, values)?, Error::Conflict)?;
        Ok(next)
    }

    /// Claim the one submission. Whoever gets an answer here may send one POST, nobody else.
    pub fn dispatch(&self, job: &Job) -> Result<Job> {
        if job.phase != Phase::Pending {
            return Err(Error::Conflict);
        }
        self.ledger.write(|db| {
            self.check_input(db, job)?;
            let claimed = self.replace(db, job, |job| job.phase = Phase::Dispatched)?;
            // Tells an operator how old the claim is. Polling only looks at later phases, and a
            // time that has passed means there what 0 does.
            self.stamp_claim(db, job)?;
            Ok(claimed)
        })
    }

    /// Claim the one cancel request.
    pub fn claim_cancel(&self, job: &Job) -> Result<Job> {
        if job.phase != Phase::Live || job.cancel_sent {
            return Err(Error::Conflict);
        }
        self.ledger.write(|db| self.replace(db, job, |job| job.cancel_sent = true))
    }

    /// Give the claim back, if the cancel request certainly was not sent. Polls that came in
    /// between stay.
    pub fn undo_cancel(&self, job: &Job) -> Result<()> {
        self.ledger.write(|db| {
            let current = self.find_job(db, &job.owner, &job.handle)?;
            if current.attempt != job.attempt
                || !job.cancel_sent
                || !current.cancel_sent
                || current.revision < job.revision
            {
                return Err(Error::Conflict);
            }
            if current.phase == Phase::Live {
                self.replace(db, &current, |job| job.cancel_sent = false)?;
            }
            Ok(())
        })
    }

    /// Keep a checked answer of the provider. The end of a job is kept before its results are
    /// asked for.
    pub fn observe(&self, job: &Job, snapshot: Value, terminal: bool) -> Result<Job> {
        let id = snapshot.get("id").and_then(Value::as_str).ok_or(EVIDENCE)?.to_owned();
        if !matches!(job.phase, Phase::Dispatched | Phase::Live)
            || job.remote.as_ref().is_some_and(|known| *known != id)
        {
            return Err(Error::Conflict);
        }
        self.ledger.write(|db| {
            self.claim_results(db, job, &snapshot)?;
            self.replace(db, job, |job| {
                job.remote = Some(id);
                job.snapshot = Some(snapshot);
                job.phase = if terminal { Phase::Reporting } else { Phase::Live };
            })
        })
    }

    /// Charge the exact amount, attach the results and finish the job, all or nothing.
    ///
    /// The hold's own days and months count, even after a restart, a month's end or the end of
    /// the client's key. A second settlement finds the job done and changes nothing.
    pub fn settle(&self, job: &Job, actual: Units, files: &[File]) -> Result<Job> {
        if job.phase != Phase::Reporting {
            return Err(Error::Conflict);
        }
        let snapshot = job.snapshot.as_ref().ok_or(Error::Conflict)?;
        self.ledger.write(|db| {
            if self.find_job(db, &job.owner, &job.handle)? != *job {
                return Err(Error::Conflict);
            }
            let (mut output, mut errors) = (None, None);
            for file in files {
                let kind = file.kind();
                let slot = if kind == "output" { &mut output } else { &mut errors };
                if !file.is_result()
                    || slot.is_some()
                    || file.owner != job.owner
                    || file.route != job.route
                    || result_id(snapshot, kind) != Some(&file.upstream)
                {
                    return Err(Error::Conflict);
                }
                let sql =
                    "DELETE FROM batch_result_claims WHERE locator=? AND job_digest=? AND kind=?";
                let locator = fingerprint(&["openai", &file.upstream]);
                one(db.execute(sql, params![locator, job.digest(), kind])?, Error::Conflict)?;
                self.insert_file(db, file)?;
                *slot = Some(file.handle.clone());
            }
            for (kind, attached) in [("output", &output), ("error", &errors)] {
                if result_id(snapshot, kind).is_some() != attached.is_some() {
                    return Err(Error::Conflict);
                }
            }
            self.pay(db, job, actual)?;
            self.replace(db, job, |job| {
                (job.phase, job.output, job.errors) = (Phase::Done, output, errors);
            })
        })
    }

    /// Replace the hold in every scope. Refuses a hold that anyone settled before.
    fn pay(&self, db: &Connection, job: &Job, actual: Units) -> Result<()> {
        let estimate = job.estimate()?;
        let states = attempt_states(db, &job.attempt, estimate)?;
        if !states.operation_owned || states.scopes.iter().any(|scope| scope.actual.is_some()) {
            return Err(Error::Failed);
        }
        Ok(settle_states(db, &job.attempt, estimate, &states, actual)?)
    }

    /// Return the money of a job that a crash left before its submission.
    pub fn release_pending(&self, job: &Job) -> Result<()> {
        if job.phase != Phase::Pending {
            return Err(Error::Conflict);
        }
        self.ledger.write(|db| {
            self.abort(db, job)?;
            self.pay(db, job, Units(0))
        })
    }

    fn stamp_claim(&self, db: &Connection, job: &Job) -> Result<()> {
        let sql = "UPDATE batch_jobs SET poll_after=unixepoch() WHERE digest=?";
        one(db.execute(sql, [job.digest()])?, Error::Conflict)
    }

    /// The same for a claimed submission that certainly never reached the provider. False while
    /// the claim is younger than `quiet` seconds: its POST may still be on the way, and then the
    /// provider can't know the job yet. Python's claims have no time, so the wait for them begins
    /// with the first call.
    pub fn release_dispatched(&self, job: &Job, quiet: u32) -> Result<bool> {
        if job.phase != Phase::Dispatched {
            return Err(Error::Conflict);
        }
        self.ledger.write(|db| {
            let sql = "SELECT poll_after, poll_after<=unixepoch()-? FROM batch_jobs \
                       WHERE digest=? AND phase='dispatched'";
            let found: Option<(i64, bool)> = db
                .query_row(sql, params![quiet, job.digest()], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            match found.ok_or(Error::Conflict)? {
                (0, _) => {
                    self.stamp_claim(db, job)?;
                    Ok(false)
                }
                (_, false) => Ok(false),
                (_, true) => {
                    self.abort(db, job)?;
                    self.pay(db, job, Units(0))?;
                    Ok(true)
                }
            }
        })
    }

    /// Jobs that aren't done, oldest first, with their place in the table.
    pub fn unfinished(&self, after: i64, limit: usize) -> Result<Vec<(i64, Job)>> {
        if !(1..=100).contains(&limit) {
            return Err(Error::Failed);
        }
        let sql = format!(
            "SELECT ordinal,{COLUMNS} FROM batch_jobs \
             WHERE phase!='done' AND ordinal>? ORDER BY ordinal LIMIT ?"
        );
        let limit = i64::try_from(limit).unwrap_or(100);
        let found = self.ledger.read(|db| rows(db, &sql, [after, limit]))?;
        found.into_iter().map(|row| self.with_place(row)).collect()
    }

    fn with_place(&self, mut row: Cells) -> Result<(i64, Job)> {
        let place = row.text.remove(0).and_then(|text| text.parse().ok()).ok_or(Error::Failed)?;
        Ok((place, self.decode_job(&row, None)?))
    }

    /// The job of an attempt, for an operator.
    pub fn attempt(&self, attempt: &str) -> Result<Job> {
        if !is_hex(attempt, 32) {
            return Err(Error::Unavailable);
        }
        let sql = format!("SELECT {COLUMNS} FROM batch_jobs WHERE attempt=?");
        let row = self.ledger.read(|db| Ok(db.query_row(&sql, [attempt], cells).optional()?))?;
        self.decode_job(&row.ok_or(Error::Unavailable)?, None)
    }

    /// Lease the job whose turn it is. No other process gets it for `interval` seconds. If this
    /// one stops, the next poll comes that much later and nothing else is lost.
    pub fn due(&self, interval: u32) -> Result<Option<Job>> {
        let sql = format!(
            "SELECT ordinal,{COLUMNS} FROM batch_jobs \
             WHERE phase IN ('live','reporting') AND poll_after<=unixepoch() \
             ORDER BY poll_after,ordinal LIMIT 1"
        );
        let row = self.ledger.write(|db| {
            let Some(row) = db.query_row(&sql, [], cells).optional()? else { return Ok(None) };
            let lease = "UPDATE batch_jobs SET poll_after=unixepoch()+? WHERE ordinal=?";
            db.execute(lease, params![interval, row.text.first().cloned().flatten()])?;
            Ok(Some(row))
        })?;
        // Read it after the lease is committed. One damaged job must not hold up the others.
        row.map(|row| self.with_place(row).map(|(_, job)| job)).transpose()
    }
}
