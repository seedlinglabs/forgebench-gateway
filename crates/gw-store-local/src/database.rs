//! One SQLite file, reopened whenever the path names another file or a call fails.

use gw_types::StoreError;
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Lets `?` turn any SQLite or file error into "unavailable".
pub(crate) struct Fault(pub(crate) StoreError);

impl From<rusqlite::Error> for Fault {
    fn from(_: rusqlite::Error) -> Self {
        Self(StoreError::Unavailable)
    }
}
impl From<std::io::Error> for Fault {
    fn from(_: std::io::Error) -> Self {
        Self(StoreError::Unavailable)
    }
}

pub(crate) const UNAVAILABLE: Fault = Fault(StoreError::Unavailable);

pub(crate) struct Database {
    pub(crate) path: PathBuf,
    /// How long to wait for another process's transaction.
    pub(crate) patience: Duration,
    open: Option<(Connection, (u64, u64))>,
}

impl Database {
    pub(crate) fn new(path: &Path, patience: Duration) -> Self {
        Self { path: path.to_owned(), patience, open: None }
    }

    /// Run `work` in one `BEGIN IMMEDIATE` transaction. An error rolls it back.
    ///
    /// Python opens the path for each call, so it notices a replaced or deleted file. A
    /// kept connection would go on counting in a file nobody else sees.
    pub(crate) fn transaction<T>(
        &mut self,
        create: bool,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, Fault>,
    ) -> Result<T, StoreError> {
        let result = self.attempt(create, work);
        if matches!(result, Err(Fault(StoreError::Unavailable))) {
            self.open = None;
        }
        result.map_err(|Fault(error)| error)
    }

    fn attempt<T>(
        &mut self,
        create: bool,
        work: impl FnOnce(&Transaction<'_>) -> Result<T, Fault>,
    ) -> Result<T, Fault> {
        let identity = |path: &Path| std::fs::metadata(path).map(|info| (info.dev(), info.ino()));
        let kept = match &self.open {
            Some((_, known)) => identity(&self.path)? == *known,
            None => false,
        };
        if !kept {
            self.open = None;
            let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
            if create {
                flags |= OpenFlags::SQLITE_OPEN_CREATE;
            }
            let connection = Connection::open_with_flags(&self.path, flags)?;
            connection.busy_timeout(self.patience)?;
            // With FULL a power failure can bring back a deleted journal and so undo a confirmed
            // commit. A lost claim would let a retry be sent, and paid for, again.
            connection.pragma_update(None, "synchronous", "EXTRA")?;
            connection.pragma_update(None, "trusted_schema", false)?;
            self.open = Some((connection, identity(&self.path)?));
        }
        let (connection, _) = self.open.as_mut().ok_or(UNAVAILABLE)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = work(&transaction)?;
        transaction.commit()?;
        Ok(value)
    }
}

/// Random bytes for a name nobody can guess or repeat.
pub(crate) fn random<const N: usize>() -> Result<[u8; N], StoreError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Unavailable)?;
    Ok(bytes)
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
