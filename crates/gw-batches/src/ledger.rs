//! The encrypted tables inside the spend database, ported from `resource_ledger.py` and the
//! constructor of `batch_store.py`.
//!
//! Every call opens its own connection, and commits before it returns. Files and
//! batches change rarely, so this costs nothing and needs no thread of its own.

use crate::error::{Error, Result};
use crate::text::is_hex;
use gw_store_sqlite::check_ledger;
use gw_store_sqlite::fernet::Fernet;
use gw_types::{JsonText, PyStyle, Value, py_dumps};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::fs::{File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(3);
const BUSY: Duration = Duration::from_secs(5);
/// How long we queue behind other writers. The same file and time as in gw-store-sqlite.
const TURN: Duration = Duration::from_millis(2_500);

pub(crate) struct Ledger {
    path: PathBuf,
    id: String,
    cipher: Fernet,
}

impl Ledger {
    /// Open the ledger, and create or upgrade the tables for files and batches.
    pub fn open(path: &Path, id: &str, key: &str) -> Result<Self> {
        let cipher = Fernet::new(key).filter(|_| is_hex(id, 32) && path.is_absolute());
        let cipher = cipher.ok_or(Error::Failed)?;
        Ok(Self { path: path.to_owned(), id: id.to_owned(), cipher })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    /// Run in one transaction. An error rolls everything back.
    pub fn transact<T>(
        &self,
        write: bool,
        initialize: bool,
        run: impl FnOnce(&Connection) -> Result<T>,
    ) -> Result<T> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut db = Connection::open_with_flags(&self.path, flags)?;
        db.busy_handler(Some(poll))?;
        db.pragma_update(None, "trusted_schema", false)?;
        // Like gw-store-sqlite: FULL alone can lose a confirmed commit in a power failure.
        db.pragma_update(None, "synchronous", "EXTRA")?;
        let turn = if write { self.turn() } else { None };
        let tx = db.transaction_with_behavior(if write {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        })?;
        drop(turn);
        check_ledger(&tx, &self.id)?;
        if !initialize {
            self.verify(&tx)?;
        }
        let result = run(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    pub fn read<T>(&self, run: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.transact(false, false, run)
    }
    pub fn write<T>(&self, run: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        self.transact(true, false, run)
    }

    /// Wait behind other gateway processes. SQLite's lock has no queue, so without this a busy
    /// budget could keep a settlement out for seconds. Only about order: failing is harmless.
    fn turn(&self) -> Option<File> {
        let mut name = self.path.as_os_str().to_owned();
        name.push(".ledger-id");
        let file = File::open(PathBuf::from(name)).ok()?;
        let start = Instant::now();
        while matches!(file.try_lock(), Err(TryLockError::WouldBlock)) && start.elapsed() < TURN {
            std::thread::sleep(POLL);
        }
        Some(file)
    }

    /// The tables belong to this ledger and this key.
    pub fn verify(&self, db: &Connection) -> Result<()> {
        let proof = db
            .prepare_cached("SELECT proof FROM batch_key WHERE slot=1")?
            .query_row([], |row| row.get::<_, Vec<u8>>(0))
            .optional()?;
        match proof.and_then(|proof| self.cipher.decrypt(&proof)) {
            Some(id) if id == self.id.as_bytes() => Ok(()),
            _ => Err(Error::Failed),
        }
    }

    pub fn proof(&self) -> Result<Vec<u8>> {
        self.cipher.encrypt(self.id.as_bytes()).map(String::into_bytes).ok_or(Error::Failed)
    }

    /// `[ledger, kind, ...]`, encrypted.
    pub fn seal(&self, kind: &str, rest: Vec<Value>) -> Result<Vec<u8>> {
        let list = [Value::from(self.id.as_str()), kind.into()].into_iter().chain(rest).collect();
        let text = py_dumps(&Value::Array(list), PyStyle::Compact).map_err(|_| Error::Failed)?;
        self.cipher.encrypt(text.as_bytes()).map(String::into_bytes).ok_or(Error::Failed)
    }

    /// The kind and the rest of what [`seal`](Self::seal) made for this ledger.
    pub fn unseal(&self, blob: &[u8]) -> Result<(String, Vec<Value>)> {
        let text = self.cipher.decrypt(blob).ok_or(Error::Failed)?;
        let text = JsonText::client(text.into()).map_err(|_| Error::Failed)?;
        let Value::Array(list) = text.value() else { return Err(Error::Failed) };
        let mut list = list.into_iter();
        match (list.next(), list.next()) {
            (Some(Value::String(id)), Some(Value::String(kind))) if id == self.id => {
                Ok((kind, list.collect()))
            }
            _ => Err(Error::Unavailable),
        }
    }
}

/// SQLite calls this while another process has the lock. False gives up.
fn poll(tries: i32) -> bool {
    let more = u32::try_from(tries).is_ok_and(|tries| POLL * tries < BUSY);
    if more {
        std::thread::sleep(POLL);
    }
    more
}

/// True for a table with this column.
pub(crate) fn has_column(db: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut query = db.prepare("SELECT 1 FROM pragma_table_info(?) WHERE name=?")?;
    Ok(query.exists([table, column])?)
}

// The text, spaces included, is stored in sqlite_master. Keep it as Python writes it.
pub(crate) const KEY_TABLE: &str =
    "CREATE TABLE batch_key (slot INTEGER PRIMARY KEY CHECK (slot=1), proof BLOB NOT NULL)";
pub(crate) const FILES_TABLE: &str = "CREATE TABLE batch_files (
                    ordinal INTEGER PRIMARY KEY AUTOINCREMENT, digest TEXT NOT NULL UNIQUE, owner TEXT NOT NULL,
                    route TEXT NOT NULL, locator TEXT NOT NULL UNIQUE,
                    state TEXT NOT NULL CHECK (state IN ('active', 'deleting', 'deleted')),
                    envelope BLOB, CHECK ((state='deleted') = (envelope IS NULL))
                )";
pub(crate) const FILES_INDEX: &str =
    "CREATE INDEX batch_files_visible ON batch_files(owner,ordinal) WHERE state='active'";
pub(crate) const FILES_KIND: &str =
    "ALTER TABLE batch_files ADD COLUMN kind TEXT NOT NULL DEFAULT 'input'
                              CHECK (kind IN ('input','output','error'))";
pub(crate) const JOBS_TABLE: &str = "CREATE TABLE batch_jobs (
                    ordinal INTEGER PRIMARY KEY AUTOINCREMENT, digest TEXT NOT NULL UNIQUE,
                    file_digest TEXT NOT NULL UNIQUE, attempt TEXT NOT NULL UNIQUE, owner TEXT NOT NULL,
                    route TEXT NOT NULL, locator TEXT UNIQUE,
                    phase TEXT NOT NULL CHECK (phase IN ('pending','dispatched','live','reporting','done')),
                    revision INTEGER NOT NULL, envelope BLOB NOT NULL, poll_after INTEGER NOT NULL DEFAULT 0,
                    CHECK ((phase IN ('live','reporting','done')) = (locator IS NOT NULL))
                )";
pub(crate) const JOBS_INDEXES: [&str; 3] = [
    "CREATE INDEX batch_jobs_visible ON batch_jobs(owner,ordinal) WHERE locator IS NOT NULL",
    "CREATE INDEX batch_jobs_pending ON batch_jobs(ordinal) WHERE phase!='done'",
    "CREATE INDEX batch_jobs_due ON batch_jobs(poll_after,ordinal)
                              WHERE phase IN ('live','reporting')",
];
pub(crate) const DUE_INDEX: &str =
    "CREATE INDEX IF NOT EXISTS batch_jobs_due ON batch_jobs(poll_after,ordinal)
                              WHERE phase IN ('live','reporting')";
pub(crate) const CLAIMS_TABLE: &str = "CREATE TABLE batch_result_claims (
                    locator TEXT PRIMARY KEY NOT NULL, job_digest TEXT NOT NULL,
                    kind TEXT NOT NULL CHECK (kind IN ('output','error')), UNIQUE(job_digest,kind)
                )";
