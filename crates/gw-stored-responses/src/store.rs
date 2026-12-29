//! Encrypted records of stored responses, in the ledger's own database. Ports
//! `response_store.py` and `resource_ledger.py`: same tables, same ciphertext.
//!
//! Every change that goes with money is an [`OperationWrite`] and commits with it.

use crate::json::{fingerprint, is_handle};
use gw_store_sqlite::fernet::Fernet;
use gw_store_sqlite::{OperationWrite, check_ledger};
use gw_types::{JsonText, Number, PyStyle, Value, py_dumps};
use rand::TryRngCore;
use rand::rngs::OsRng;
use rusqlite::types::ValueRef;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::fmt;
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Seconds a record can be used.
const TTL: i64 = 86_400;
/// How long a call waits for SQLite's lock, and before that for its turn. As in Python's
/// `sqlite_writer.py`, gw-store-sqlite and gw-batches.
const WAIT: Duration = Duration::from_secs(5);
const TURN: Duration = Duration::from_millis(2_500);
const POLL: Duration = Duration::from_millis(3);

/// Why a record can't be used. Neither says anything about records of other people.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fault {
    /// Absent, expired, deleted, or not this caller's. Nobody can tell which.
    Gone,
    /// The ledger can't answer, or its contents are damaged.
    Broken,
}
impl From<rusqlite::Error> for Fault {
    fn from(_: rusqlite::Error) -> Self {
        Self::Broken
    }
}

/// A response that isn't there yet. Its handle is known to nobody.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Pending {
    /// Also the ledger's name for the hold.
    pub attempt: String,
    pub handle: String,
    /// Fingerprint of the key generation that owns it.
    pub owner: String,
    /// Fingerprint of the alias, model and provider key.
    pub binding: String,
}
impl Pending {
    /// `None` if the system has no randomness.
    pub fn new(attempt: String, owner: String, binding: String) -> Option<Self> {
        let mut random = [0; 32];
        OsRng.try_fill_bytes(&mut random).ok()?;
        let handle = format!("resp_fb_{}", crate::json::hex(&random));
        Some(Self { attempt, handle, owner, binding })
    }

    fn digest(&self) -> String {
        fingerprint(&[&self.handle])
    }
}
impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pending").field("attempt", &self.attempt).finish_non_exhaustive()
    }
}

/// A response that its owner can use.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct Record {
    pub pending: Pending,
    pub alias: String,
    /// The provider's ID. Never leaves the gateway.
    pub upstream_id: String,
    pub projection: Option<String>,
    pub history: Option<String>,
}
impl fmt::Debug for Record {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Record").field("attempt", &self.pending.attempt).finish_non_exhaustive()
    }
}

struct Inner {
    path: PathBuf,
    ledger_id: String,
    cipher: Fernet,
}

/// The table `response_objects` of one ledger.
#[derive(Clone)]
pub(crate) struct ResponseStore(Arc<Inner>);

/// True if either exists.
fn has_tables(db: &Connection) -> rusqlite::Result<bool> {
    db.prepare("SELECT 1 FROM sqlite_master WHERE name IN ('response_key', 'response_objects')")?
        .exists([])
}

/// Ambiguous sends stay until someone reconciles them.
fn purge(db: &Connection) -> rusqlite::Result<()> {
    db.execute(
        "DELETE FROM response_objects WHERE attempt IN (
            SELECT attempt FROM response_objects WHERE state='active' AND expires <= unixepoch()
            ORDER BY expires LIMIT 128)",
        [],
    )
    .map(drop)
}

impl ResponseStore {
    /// Create the tables in a ledger that has none, and prove that the key belongs to them.
    pub fn open(path: &Path, ledger_id: &str, cipher: Fernet) -> Result<Self, Fault> {
        let inner = Inner { path: path.into(), ledger_id: ledger_id.into(), cipher };
        let store = Self(Arc::new(inner));
        store.transact(true, |db| {
            // One table without the other is damage. Never replace a missing proof.
            if !has_tables(db)? {
                store.create_tables(db)?;
            }
            store.prove(db)?;
            Ok(purge(db)?)
        })?;
        Ok(store)
    }

    /// Read only. No tables are as good as tables that belong to this key.
    pub fn check(path: &Path, ledger_id: &str, cipher: Fernet) -> Result<(), Fault> {
        let inner = Inner { path: path.into(), ledger_id: ledger_id.into(), cipher };
        let store = Self(Arc::new(inner));
        store.transact(false, |db| if has_tables(db)? { store.prove(db) } else { Ok(()) })
    }

    fn prove(&self, db: &Connection) -> Result<(), Fault> {
        self.verify(db)?;
        db.prepare(
            "SELECT attempt,digest,owner,binding,expires,state,envelope FROM response_objects LIMIT 0",
        )?;
        Ok(())
    }

    /// The texts are Python's, so that `sqlite_master` is the same whoever came first.
    fn create_tables(&self, db: &Connection) -> Result<(), Fault> {
        db.execute_batch(
            "CREATE TABLE response_key (slot INTEGER PRIMARY KEY CHECK (slot=1), proof BLOB NOT NULL)",
        )?;
        let proof = self.0.cipher.encrypt(self.0.ledger_id.as_bytes()).ok_or(Fault::Broken)?;
        db.execute("INSERT INTO response_key VALUES (1, ?)", [proof.as_bytes()])?;
        db.execute_batch(
            "CREATE TABLE response_objects (
                    attempt TEXT PRIMARY KEY, digest TEXT UNIQUE NOT NULL, owner TEXT NOT NULL,
                    binding TEXT NOT NULL, expires INTEGER NOT NULL,
                    state TEXT NOT NULL CHECK (state IN ('pending','dispatched','active')),
                    envelope BLOB, CHECK ((state='active') = (envelope IS NOT NULL))
                )",
        )?;
        db.execute_batch(
            "CREATE INDEX response_expiry ON response_objects (expires) WHERE state='active'",
        )?;
        Ok(())
    }

    fn verify(&self, db: &Connection) -> rusqlite::Result<()> {
        let proof = db
            .query_row("SELECT proof FROM response_key WHERE slot=1", [], |row| {
                blob(row.get_ref(0)?)
            })
            .optional()?;
        let ledger = proof.and_then(|proof| self.0.cipher.decrypt(&proof));
        if ledger.as_deref() == Some(self.0.ledger_id.as_bytes()) {
            Ok(())
        } else {
            Err(rusqlite::Error::InvalidQuery)
        }
    }

    fn transact<T>(
        &self,
        write: bool,
        run: impl FnOnce(&Transaction<'_>) -> Result<T, Fault>,
    ) -> Result<T, Fault> {
        // Python opens for reading and writing here too. Both need it to recover a journal.
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut db = Connection::open_with_flags(&self.0.path, flags)?;
        db.busy_handler(Some(poll))?;
        db.pragma_update(None, "trusted_schema", false)?;
        // FULL alone can lose a confirmed commit in a power failure. A lost claim would tell
        // the operator that a call was never sent.
        db.pragma_update(None, "synchronous", "EXTRA")?;
        let turn = if write { self.turn() } else { None };
        let behavior =
            if write { TransactionBehavior::Immediate } else { TransactionBehavior::Deferred };
        let tx = db.transaction_with_behavior(behavior)?;
        drop(turn);
        check_ledger(&tx, &self.0.ledger_id).map_err(|_| Fault::Broken)?;
        let result = run(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    /// Queue behind other gateway processes. Only about order, so failing is harmless.
    fn turn(&self) -> Option<File> {
        let mut name = self.0.path.as_os_str().to_owned();
        name.push(".ledger-id");
        let file = File::open(PathBuf::from(name)).ok()?;
        let start = Instant::now();
        while matches!(file.try_lock(), Err(TryLockError::WouldBlock)) && start.elapsed() < TURN {
            std::thread::sleep(POLL);
        }
        Some(file)
    }

    /// Run on a thread that may block. It ends even if nobody waits any more.
    async fn run<T: Send + 'static>(
        &self,
        write: bool,
        work: impl FnOnce(&Self, &Transaction<'_>) -> Result<T, Fault> + Send + 'static,
    ) -> Result<T, Fault> {
        let store = self.clone();
        let work = move || {
            store.transact(write, |db| {
                store.verify(db)?;
                work(&store, db)
            })
        };
        tokio::task::spawn_blocking(work).await.unwrap_or(Err(Fault::Broken))
    }

    /// Add the row in the transaction that holds the money.
    pub fn create(&self, op: &Pending) -> OperationWrite {
        let (store, op) = (self.clone(), op.clone());
        Box::new(move |db| {
            store.verify(db)?;
            purge(db)?;
            let added = db.execute(
                "INSERT INTO response_objects(attempt,digest,owner,binding,expires,state)
               VALUES(?,?,?,?,unixepoch()+?,'pending')",
                params![op.attempt, op.digest(), op.owner, op.binding, TTL],
            )?;
            Ok(added == 1)
        })
    }

    /// Remove the row in the transaction that settles the money.
    pub fn abort(&self, op: &Pending) -> OperationWrite {
        let (store, op) = (self.clone(), op.clone());
        Box::new(move |db| {
            store.verify(db)?;
            let removed = db.execute(
                "DELETE FROM response_objects WHERE attempt=? AND digest=? AND owner=? AND binding=?
               AND state IN ('pending','dispatched')",
                params![op.attempt, op.digest(), op.owner, op.binding],
            )?;
            Ok(removed == 1)
        })
    }

    /// Record that a send may follow. After this, only evidence can say what it cost.
    pub async fn claim(&self, op: &Pending) -> Result<(), Fault> {
        let op = op.clone();
        self.run(true, move |_, db| {
            let changed = db.execute(
                "UPDATE response_objects SET state='dispatched'
                       WHERE attempt=? AND digest=? AND owner=? AND binding=?
                       AND state='pending' AND expires > unixepoch()",
                params![op.attempt, op.digest(), op.owner, op.binding],
            )?;
            if changed == 1 { Ok(()) } else { Err(Fault::Gone) }
        })
        .await
    }

    /// Fill the row in the transaction that settles the money.
    pub fn activate(&self, record: &Record) -> OperationWrite {
        let (store, record) = (self.clone(), record.clone());
        Box::new(move |db| {
            store.verify(db)?;
            let op = &record.pending;
            let expires: Option<i64> = db
                .query_row(
                    "SELECT expires FROM response_objects WHERE attempt=? AND digest=? AND owner=? AND binding=?
               AND state='dispatched' AND expires > unixepoch()",
                    params![op.attempt, op.digest(), op.owner, op.binding],
                    |row| row.get(0),
                )
                .optional()?;
            // Text is kept only for replies without functions.
            if record.history.is_some() && record.projection.is_some() {
                return Ok(false);
            }
            let Some(expires) = expires else { return Ok(false) };
            let Some(envelope) = store.seal(&record, expires) else { return Ok(false) };
            let filled = db.execute(
                "UPDATE response_objects SET state='active', envelope=? WHERE attempt=? AND state='dispatched'",
                params![envelope.as_bytes(), op.attempt],
            )?;
            Ok(filled == 1)
        })
    }

    fn head(&self, op: &Pending, expires: i64) -> [Value; 6] {
        [
            self.0.ledger_id.as_str().into(),
            op.attempt.as_str().into(),
            op.digest().into(),
            op.owner.as_str().into(),
            op.binding.as_str().into(),
            Number::from(expires).into(),
        ]
    }

    /// The row's own columns are part of the text, so that no envelope fits another row.
    fn seal(&self, record: &Record, expires: i64) -> Option<String> {
        let mut fields = self.head(&record.pending, expires).to_vec();
        fields.push(record.alias.as_str().into());
        fields.push(record.upstream_id.as_str().into());
        fields.push(record.projection.as_deref().map_or(Value::Null, Value::from));
        fields.extend(record.history.as_deref().map(Value::from));
        let text = py_dumps(&Value::Array(fields), PyStyle::Compact).ok()?;
        self.0.cipher.encrypt(text.as_bytes())
    }

    fn unseal(&self, op: Pending, expires: i64, envelope: &[u8]) -> Result<Record, Fault> {
        let text = self.0.cipher.decrypt(envelope).ok_or(Fault::Broken)?;
        let fields = JsonText::provider(text.into()).map_err(|_| Fault::Broken)?.value();
        let fields = fields.as_array().ok_or(Fault::Broken)?;
        if fields.get(..6) != Some(&self.head(&op, expires)) {
            return Err(Fault::Gone);
        }
        let owned = |value: &Value| value.as_str().map(str::to_owned);
        let optional = |value: &Value| match value {
            Value::Null => Ok(None),
            value => owned(value).map(Some).ok_or(Fault::Broken),
        };
        // Records from before follow-ups have no history.
        let (alias, upstream, projection, history) = match &fields[6..] {
            [alias, upstream, projection] => (alias, upstream, projection, &Value::Null),
            [alias, upstream, projection, history] => (alias, upstream, projection, history),
            _ => return Err(Fault::Broken),
        };
        Ok(Record {
            pending: op,
            alias: owned(alias).ok_or(Fault::Broken)?,
            upstream_id: owned(upstream).ok_or(Fault::Broken)?,
            projection: optional(projection)?,
            history: optional(history)?,
        })
    }

    /// The owner's record behind a handle.
    pub async fn lookup(&self, handle: &str, owner: &str) -> Result<Record, Fault> {
        if !is_handle(handle) {
            return Err(Fault::Gone);
        }
        let (handle, owner) = (handle.to_owned(), owner.to_owned());
        self.run(false, move |store, db| {
            let row = db
                .query_row(
                    "SELECT attempt,binding,expires,envelope FROM response_objects
                       WHERE digest=? AND owner=? AND state='active' AND expires > unixepoch()",
                    [&fingerprint(&[&handle]), &owner],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, blob(row.get_ref(3)?)?)),
                )
                .optional()?;
            let (attempt, binding, expires, envelope) = row.ok_or(Fault::Gone)?;
            store.unseal(Pending { attempt, handle, owner, binding }, expires, &envelope)
        })
        .await
    }

    /// Remove a record for good. Of two callers, one gets `Gone`.
    pub async fn revoke(&self, record: &Record) -> Result<(), Fault> {
        let op = record.pending.clone();
        self.run(true, move |_, db| {
            let removed = db.execute(
                "DELETE FROM response_objects WHERE attempt=? AND digest=? AND owner=? AND binding=?
                       AND state='active' AND expires > unixepoch()",
                params![op.attempt, op.digest(), op.owner, op.binding],
            )?;
            if removed == 1 { Ok(()) } else { Err(Fault::Gone) }
        })
        .await
    }
}

/// SQLite calls this while another process has the lock. False gives up.
fn poll(tries: i32) -> bool {
    let more = u32::try_from(tries).is_ok_and(|tries| POLL * tries < WAIT);
    if more {
        std::thread::sleep(POLL);
    }
    more
}

fn blob(value: ValueRef<'_>) -> rusqlite::Result<Vec<u8>> {
    match value {
        ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Ok(bytes.to_vec()),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod rev_p26 {
    use super::*;

    /// With the rollback journal, only EXTRA syncs the removal of the journal, which is what
    /// commits. With FULL a power failure can bring back `pending` after the send, and the
    /// operator is told that nothing was sent. `sqlite_writer.py` sets EXTRA for this reason.
    #[test]
    fn a_claim_survives_a_power_failure() {
        let folder = std::env::temp_dir().join(format!("rev-p26-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("spend.db");
        let id = gw_store_sqlite::provision_budget_db(&path).unwrap();
        let cipher = Fernet::new(&format!("{}=", "A".repeat(43))).unwrap();
        let store = ResponseStore::open(&path, &id, cipher).unwrap();
        let level = store.transact(true, |db| {
            Ok(db.query_row("PRAGMA synchronous", [], |row| row.get::<_, i64>(0))?)
        });
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(level, Ok(3), "3 is EXTRA");
    }
}
