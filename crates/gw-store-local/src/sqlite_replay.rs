//! Idempotent replay in one SQLite file. Port of `sqlite_idempotency.py`. Python and
//! native may use the file at the same time.
//!
//! Replies are stored as plain text. A crash can leave an active claim for good, and an
//! operator then has to compare it with the provider's records.

use crate::Report;
use crate::database::{Database, Fault, UNAVAILABLE, random};
use crate::limits::error;
use crate::worker::Worker;
use bytes::Bytes;
use gw_types::{
    BoxFuture, Claim, ClaimAnswer, ClaimEnd, Clock, ConfigError, ReplayStore, StoreError,
    StoredReply,
};
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const MARKER_SECONDS: f64 = 24.0 * 3600.0;
const REPLAY_SECONDS: f64 = 3600.0;
const MOST_BODY_BYTES: usize = 256 * 1024;
const MOST_MIME_CHARACTERS: usize = 1024;
const LOST: &str = "Cancelled replay write failed. Reconcile the active claim.";

/// Fixed when the file is created. Every process must use the same values.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ReplayCapacity {
    /// Keys kept at once.
    pub entries: u64,
    /// Total bytes of stored replies.
    pub bytes: u64,
}

impl Default for ReplayCapacity {
    fn default() -> Self {
        Self { entries: 10_000, bytes: 32 * 1024 * 1024 }
    }
}

/// Replay shared by every process that opens the same file.
pub struct SqliteReplay {
    worker: Worker<State>,
    report: Report,
}

struct State {
    database: Database,
    clock: Arc<dyn Clock>,
    entries: i64,
    bytes: i64,
}

struct Ask {
    key: [u8; 64],
    fingerprint: [u8; 32],
    owner: [u8; 32],
}

impl SqliteReplay {
    /// Does not touch the file. The first claim creates it.
    pub fn new(
        path: &Path,
        capacity: ReplayCapacity,
        clock: Arc<dyn Clock>,
        report: Report,
    ) -> Result<Self, ConfigError> {
        if !path.is_absolute() {
            return Err(error("Expected an absolute local database path"));
        }
        let (Ok(entries @ 1..), Ok(bytes)) =
            (i64::try_from(capacity.entries), i64::try_from(capacity.bytes))
        else {
            return Err(error("Invalid replay capacity"));
        };
        let database = Database::new(path, Duration::from_secs(5));
        let worker = Worker::spawn("gw-replay", State { database, clock, entries, bytes })
            .map_err(|_| error("Unable to start the replay thread"))?;
        Ok(Self { worker, report })
    }

    /// Wait for every write queued so far. Call it once at shutdown.
    pub async fn drain(&self) {
        let _ = self.worker.run(|_| Ok(())).await;
    }
}

impl ReplayStore for SqliteReplay {
    /// If the future is dropped, a claim it won is released again.
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        fingerprint: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
        Box::pin(async move {
            let key = key.trim_matches([' ', '\t']);
            if key.is_empty() || key.len() > 128 || !key.bytes().all(|b| (b' '..=b'~').contains(&b))
            {
                return Ok(refused(
                    400,
                    "invalid_idempotency_key",
                    "Idempotency-Key must be one header of 1 to 128 printable ASCII characters.",
                ));
            }
            let mut name = [0; 64];
            name[..32].copy_from_slice(&Sha256::digest(scope));
            name[32..].copy_from_slice(&Sha256::digest(key));
            let ask = Ask {
                key: name,
                fingerprint: Sha256::digest(fingerprint).into(),
                owner: random()?,
            };
            let report = self.report.clone();
            let undo = move |state: &mut State, answer| {
                if let ClaimAnswer::Claimed(claim) = answer
                    && state.end(&claim, &ClaimEnd::Release).is_err()
                {
                    report(LOST);
                }
            };
            self.worker.acquire(move |state| state.claim(&ask), undo).await
        })
    }

    /// Runs to its end even if the future is dropped.
    fn end(&self, claim: Claim, end: ClaimEnd) -> BoxFuture<'_, Result<(), StoreError>> {
        self.worker.run(move |state| state.end(&claim, &end))
    }
}

fn refused(status: u16, code: &'static str, message: &'static str) -> ClaimAnswer {
    ClaimAnswer::Refused { status, code, message }
}

impl State {
    fn claim(&mut self, ask: &Ask) -> Result<ClaimAnswer, StoreError> {
        let entries = self.entries;
        // A refusal commits too, which keeps the removal of expired rows.
        self.transaction(true, |db, _| {
            let (scope, key) = ask.key.split_at(32);
            let found = db
                .prepare_cached(
                    "SELECT fingerprint, status, media_type, body FROM replay WHERE scope=? AND key=?",
                )?
                .query_row(params![scope, key], |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)? == ask.fingerprint,
                        row.get::<_, Option<u16>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, Option<Vec<u8>>>(3)?,
                    ))
                })
                .optional()?;
            match found {
                Some((false, ..)) => Ok(refused(
                    409,
                    "idempotency_key_reused",
                    "This Idempotency-Key was used with a different request body.",
                )),
                Some((true, None, ..)) => Ok(refused(
                    409,
                    "idempotency_key_in_flight",
                    "A request with this Idempotency-Key is still in progress.",
                )),
                Some((true, Some(_), _, None)) => Ok(refused(
                    409,
                    "idempotency_key_completed",
                    "A request with this Idempotency-Key already completed and its response is no \
                     longer available.",
                )),
                Some((true, Some(status), mime, Some(body))) => {
                    let mime = mime.ok_or(UNAVAILABLE)?;
                    Ok(ClaimAnswer::Replay(StoredReply { status, mime, body: Bytes::from(body) }))
                }
                None => {
                    let occupied: i64 = db
                        .prepare_cached("SELECT occupied FROM replay_config WHERE id=1")?
                        .query_row([], |row| row.get(0))?;
                    if occupied >= entries {
                        return Ok(refused(
                            503,
                            "idempotency_unavailable",
                            "Idempotency key store is full. Nothing was sent.",
                        ));
                    }
                    db.prepare_cached(
                        "INSERT INTO replay(scope,key,fingerprint,owner) VALUES (?,?,?,?)",
                    )?
                    .execute(params![scope, key, &ask.fingerprint[..], &ask.owner[..]])?;
                    Ok(ClaimAnswer::Claimed(Claim {
                        key: ask.key,
                        owner: ask.owner,
                        fingerprint: ask.fingerprint,
                    }))
                }
            }
        })
    }

    /// Does nothing if the claim no longer owns its key.
    fn end(&mut self, claim: &Claim, end: &ClaimEnd) -> Result<(), StoreError> {
        let most = self.bytes;
        self.transaction(false, |db, now| {
            let (scope, key) = claim.key.split_at(32);
            let owner = &claim.owner[..];
            let (status, reply) = match end {
                ClaimEnd::Release => {
                    db.prepare_cached("DELETE FROM replay WHERE scope=? AND key=? AND owner=?")?
                        .execute(params![scope, key, owner])?;
                    return Ok(());
                }
                ClaimEnd::Uncertain => (None, None),
                ClaimEnd::CompleteWithoutReply => (Some(200), None),
                ClaimEnd::Complete(reply) => (Some(reply.status), Some(reply)),
            };
            let mut kept = None;
            if let Some(reply) = reply
                && reply.body.len() <= MOST_BODY_BYTES
                && reply.mime.chars().count() <= MOST_MIME_CHARACTERS
            {
                let used: i64 = db
                    .prepare_cached("SELECT used FROM replay_config WHERE id=1")?
                    .query_row([], |row| row.get(0))?;
                // The body has at most 256 KiB, so the sum can't overflow.
                kept = (used.saturating_add(reply.body.len() as i64) <= most).then_some(reply);
            }
            db.prepare_cached(
                "UPDATE replay SET owner=NULL, expires=?, replay_until=?, status=?, media_type=?, body=? \
                 WHERE scope=? AND key=? AND owner=?",
            )?
            .execute(params![
                now + MARKER_SECONDS,
                kept.map(|_| now + REPLAY_SECONDS),
                status,
                kept.map(|reply| &reply.mime),
                kept.map(|reply| &reply.body[..]),
                scope,
                key,
                owner
            ])?;
            Ok(())
        })
    }

    fn transaction<T>(
        &mut self,
        claiming: bool,
        work: impl FnOnce(&Transaction<'_>, f64) -> Result<T, Fault>,
    ) -> Result<T, StoreError> {
        let Self { database, clock, entries, bytes } = self;
        private_file(&database.path, claiming).map_err(|Fault(error)| error)?;
        database.transaction(false, |db| {
            if claiming {
                let version: i64 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
                if version == 0 {
                    create(db, *entries, *bytes)?;
                }
            }
            let saved: Option<(i64, i64)> = db
                .prepare_cached("SELECT entries, bytes FROM replay_config WHERE id=1")?
                .query_row([], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if saved != Some((*entries, *bytes)) {
                return Err(UNAVAILABLE);
            }
            let now = clock.wall();
            if !now.is_finite() {
                return Err(UNAVAILABLE);
            }
            db.prepare_cached("DELETE FROM replay WHERE expires <= ?")?.execute([now])?;
            db.prepare_cached(
                "UPDATE replay SET body=NULL, replay_until=NULL WHERE replay_until <= ?",
            )?
            .execute([now])?;
            work(db, now)
        })
    }
}

/// The directory and file must belong to this user alone. Only a claim may create the file.
fn private_file(path: &Path, create: bool) -> Result<(), Fault> {
    let user = rustix::process::geteuid().as_raw();
    let private = |info: &fs::Metadata| info.uid() == user && info.mode() & 0o077 == 0;
    let directory = path.parent().ok_or(UNAVAILABLE)?;
    if !private(&fs::metadata(directory)?) {
        return Err(UNAVAILABLE);
    }
    let info = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
            // Publish a file that is already closed. Closing a descriptor of a file that
            // SQLite has open would drop this process's locks on it.
            let name = crate::database::hex(&random::<16>().map_err(Fault)?);
            let temporary = directory.join(format!("tmp{name}"));
            drop(fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?);
            let linked = fs::hard_link(&temporary, path);
            fs::remove_file(&temporary)?;
            match linked {
                Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                    return Err(error.into());
                }
                _ => fs::symlink_metadata(path)?,
            }
        }
        other => other?,
    };
    if info.is_file() && private(&info) { Ok(()) } else { Err(UNAVAILABLE) }
}

fn create(db: &Transaction<'_>, entries: i64, bytes: i64) -> Result<(), Fault> {
    // The text is Python's, spaces included, so both create the same schema.
    db.execute(
        "CREATE TABLE replay_config(
            id INTEGER PRIMARY KEY, entries INTEGER, bytes INTEGER,
            occupied INTEGER DEFAULT 0, used INTEGER DEFAULT 0)",
        [],
    )?;
    db.execute(
        "INSERT INTO replay_config(id,entries,bytes) VALUES (1, ?, ?)",
        params![entries, bytes],
    )?;
    for statement in [
        "CREATE TABLE IF NOT EXISTS replay(
            scope BLOB, key BLOB, fingerprint BLOB NOT NULL, owner BLOB,
            expires REAL, replay_until REAL, status INTEGER, media_type TEXT, body BLOB,
            PRIMARY KEY(scope, key))",
        "CREATE INDEX IF NOT EXISTS marker_expiry ON replay(expires)",
        "CREATE INDEX IF NOT EXISTS body_expiry ON replay(replay_until)",
        "CREATE TRIGGER replay_insert AFTER INSERT ON replay BEGIN
            UPDATE replay_config SET occupied=occupied+1 WHERE id=1;
        END",
        "CREATE TRIGGER replay_delete AFTER DELETE ON replay BEGIN
            UPDATE replay_config SET occupied=occupied-1,
                used=used-coalesce(length(OLD.body),0) WHERE id=1;
        END",
        "CREATE TRIGGER replay_body AFTER UPDATE OF body ON replay BEGIN
            UPDATE replay_config SET used=used+coalesce(length(NEW.body),0)-coalesce(length(OLD.body),0)
                WHERE id=1;
        END",
    ] {
        db.execute(statement, [])?;
    }
    db.pragma_update(None, "user_version", 1)?;
    Ok(())
}
