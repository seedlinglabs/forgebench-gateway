//! Creating, migrating and identifying the ledger file, as `budget_policy.py` and
//! `sqlite_budget.prepare_ledger` do.
//!
//! Never open and close the database outside SQLite. That drops the locks SQLite holds
//! for this process. Everything here uses `lstat`, links or files of its own.

use crate::ledger::{LedgerError, check_ledger, column_text, has_table};
use crate::text::{is_hex32, uuid4_hex};
use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Device, inode, and both change times. Any difference means "look again".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct FileId {
    pub file: (u64, u64),
    times: [i64; 4],
}
impl FileId {
    pub(crate) fn of(info: &Metadata) -> Self {
        Self {
            file: (info.dev(), info.ino()),
            times: [info.mtime(), info.mtime_nsec(), info.ctime(), info.ctime_nsec()],
        }
    }
}

pub(crate) fn owned_privately(info: &Metadata) -> bool {
    info.uid() == rustix::process::geteuid().as_raw() && info.mode() & 0o077 == 0
}

pub(crate) fn open(path: &Path, write: bool, timeout: Duration) -> rusqlite::Result<Connection> {
    let mode =
        if write { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
    let db = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(timeout)?;
    db.pragma_update(None, "trusted_schema", false)?;
    if write {
        // FULL does not sync the directory after the rollback journal is removed. A power
        // loss could bring the journal back and undo a hold or a revocation we confirmed.
        db.pragma_update(None, "synchronous", "EXTRA")?;
    }
    Ok(db)
}

pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn private_file(path: &Path) -> Result<Metadata, LedgerError> {
    let info = fs::symlink_metadata(path)?;
    if !info.is_file() || !owned_privately(&info) {
        return Err(LedgerError::Invalid("Expected a private budget database"));
    }
    Ok(info)
}

pub(crate) fn read_identity(marker: &Path) -> Result<String, LedgerError> {
    const BAD: LedgerError = LedgerError::Invalid("Invalid budget ledger identity");
    if private_file(marker)?.len() != 32 {
        return Err(BAD);
    }
    let text = String::from_utf8(fs::read(marker)?).map_err(|_| BAD)?;
    if is_hex32(&text) { Ok(text) } else { Err(BAD) }
}

fn absent<T>(result: Result<T, LedgerError>) -> Result<Option<T>, LedgerError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(LedgerError::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// A new private file beside `path`, removed when dropped.
struct Temporary(PathBuf);
impl Temporary {
    fn beside(path: &Path, content: &[u8]) -> io::Result<Self> {
        let parent = path.parent().ok_or(ErrorKind::InvalidInput)?;
        let name = parent.join(format!("tmp{}", uuid4_hex()));
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&name)?;
        let made = Self(name);
        if !content.is_empty() {
            file.write_all(content)?;
            file.sync_all()?;
        }
        Ok(made)
    }
}
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn create_ledger(path: &Path) -> Result<(), LedgerError> {
    let temporary = Temporary::beside(path, b"")?;
    prepare_ledger(&temporary.0, true, None)?;
    fs::hard_link(&temporary.0, path)?;
    Ok(())
}

fn absolute(path: &Path) -> Result<(), LedgerError> {
    if path.is_absolute() && path.file_name().is_some() {
        return Ok(());
    }
    Err(LedgerError::Invalid("Expected an absolute local database path"))
}

/// Create a fresh ledger offline and return its identity. Existing state is left untouched.
pub fn provision_budget_db(path: &Path) -> Result<String, LedgerError> {
    absolute(path)?;
    for suffix in ["", ".ledger-id", "-journal", "-wal", "-shm"] {
        match fs::symlink_metadata(with_suffix(path, suffix)) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
            Ok(_) => return Err(io::Error::from(ErrorKind::AlreadyExists).into()),
        }
    }
    create_ledger(path)?;
    prepare_budget_db(path, None)
}

/// Open or create the ledger at startup and return its identity.
///
/// The identity also lives in `FILE.ledger-id`, so a database that vanished can't be
/// mistaken for first use. With `expected_id` from the policy nothing is created or migrated.
pub fn prepare_budget_db(path: &Path, expected_id: Option<&str>) -> Result<String, LedgerError> {
    const CHANGED: LedgerError = LedgerError::Invalid("Budget ledger identity changed");
    absolute(path)?;
    let marker = with_suffix(path, ".ledger-id");
    let expected = absent(read_identity(&marker))?;
    if let Some(pin) = expected_id {
        match &expected {
            None => return Err(LedgerError::Invalid("Missing budget ledger identity")),
            Some(id) if id != pin => return Err(CHANGED),
            Some(_) => {}
        }
    }
    if absent(private_file(path))?.is_none() {
        if expected.is_some() {
            return Err(LedgerError::Invalid("Missing budget ledger"));
        }
        match create_ledger(path) {
            Err(LedgerError::Io(e)) if e.kind() == ErrorKind::AlreadyExists => {}
            other => other?,
        }
        private_file(path)?;
    }
    let id = prepare_ledger(path, false, expected.as_deref())?;
    if expected.is_none() {
        let temporary = Temporary::beside(path, id.as_bytes())?;
        match fs::hard_link(&temporary.0, &marker) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            other => other?,
        }
        drop(temporary);
        if read_identity(&marker)? != id {
            return Err(CHANGED);
        }
    }
    Ok(id)
}

fn prepare_ledger(path: &Path, new: bool, expected: Option<&str>) -> Result<String, LedgerError> {
    let mut db = open(path, true, Duration::from_secs(5))?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if new {
        tx.execute_batch(SCHEMA)?;
    } else {
        tx.prepare("SELECT scope, cap, balance FROM budget_scopes LIMIT 0")?;
        tx.prepare("SELECT scope, attempt, estimate, actual FROM budget_attempts LIMIT 0")?;
    }
    let id = match expected {
        Some(id) => id.to_owned(),
        None if !has_table(&tx, "budget_ledger")? => {
            ensure_attempt_kind(&tx)?;
            tx.execute_batch(GROUP_SCHEMA)?;
            tx.execute_batch("CREATE TABLE budget_ledger (id TEXT NOT NULL PRIMARY KEY)")?;
            let id = uuid4_hex();
            tx.execute("INSERT INTO budget_ledger(id) VALUES (?)", [&id])?;
            id
        }
        None => {
            let mut query = tx.prepare("SELECT id FROM budget_ledger")?;
            let mut rows = query.query([])?;
            let id = match rows.next()? {
                Some(row) => column_text(row, 0).ok().filter(|id| is_hex32(id)).map(str::to_owned),
                None => None,
            };
            id.ok_or(LedgerError::Invalid("Invalid budget ledger identity"))?
        }
    };
    check_ledger(&tx, &id)?;
    tx.prepare("SELECT attempt, estimate, scopes FROM budget_groups LIMIT 0")?;
    tx.commit()?;
    Ok(id)
}

pub(crate) fn has_attempt_kind(db: &Connection) -> rusqlite::Result<bool> {
    let mut query = db.prepare_cached("PRAGMA table_info(budget_attempts)")?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        if row.get_ref(1)?.as_str().is_ok_and(|name| name == "kind") {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) fn has_group_schema(db: &Connection) -> rusqlite::Result<bool> {
    Ok(has_table(db, "budget_groups")?
        || has_table(db, "budget_ledger")?
        || has_table(db, "budget_attempts_by_attempt")?)
}

/// Only a ledger without groups proves that all its old holds stood alone.
pub(crate) fn ensure_attempt_kind(db: &Connection) -> rusqlite::Result<()> {
    if has_attempt_kind(db)? {
        return Ok(());
    }
    let default = if has_group_schema(db)? { "" } else { " DEFAULT 'single'" };
    db.execute_batch(&format!("ALTER TABLE budget_attempts ADD COLUMN kind TEXT{default}"))
}

// The text, spaces included, is stored in sqlite_master. Keep it as Python writes it.
const SCHEMA: &str = "
        CREATE TABLE IF NOT EXISTS budget_scopes (
            scope TEXT PRIMARY KEY, cap TEXT NOT NULL, balance TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS budget_attempts (
            scope TEXT NOT NULL, attempt TEXT NOT NULL,
            estimate TEXT NOT NULL, actual TEXT, kind TEXT,
            PRIMARY KEY (scope, attempt)
        );";
const GROUP_SCHEMA: &str = "
        CREATE TABLE IF NOT EXISTS budget_groups (
            attempt TEXT NOT NULL PRIMARY KEY, estimate TEXT NOT NULL, scopes TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS budget_attempts_by_attempt ON budget_attempts(attempt);";
