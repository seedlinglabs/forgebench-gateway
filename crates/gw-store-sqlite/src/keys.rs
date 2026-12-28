//! Client keys in SQLite. Ported from `sqlite_client_keys.py`.
//!
//! [`KeyRegistry`] changes keys and blocks its thread. [`SqliteKeys`] looks them up for
//! requests. Its own thread proves with `PRAGMA data_version` that grants in memory still
//! match the file, once per batch of waiting requests, so a change that was committed
//! before a lookup started always counts. A key that was found before is proven on the
//! caller's thread instead, as Python does on its event loop: that check never waits for a
//! lock, and it spares each request two changes of thread. In WAL mode SQLite can sleep for
//! seconds, so there every lookup goes to the thread.

use crate::files::{FileId, open, owned_privately, with_suffix};
use crate::grants::{ClientAccess, KeyInfo, digest, registration_digest};
use crate::text::{dump_list, parse_list, uuid4_hex};
use crate::{KeyError, ledger::column_optional, ledger::column_text};
use gw_types::{BoxFuture, Caller, KeyStore, PyStyle, StoreError};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, Row, Transaction, TransactionBehavior, params};
use std::collections::{BTreeSet, HashMap};
use std::fs::{self, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Mutex, TryLockError};
use std::time::Duration;
use tokio::sync::oneshot;

const BUSY: Duration = Duration::from_secs(2);
const INVALID: KeyError = KeyError::Invalid("Invalid client grant");

/// Creates and changes keys. Every call opens the file, commits and closes it again.
#[derive(Clone, Debug)]
pub struct KeyRegistry {
    path: PathBuf,
}

impl KeyRegistry {
    /// `create` also makes the file and its tables if they are missing. The directory must
    /// exist with mode 0700 and the file must have mode 0600.
    pub fn open(path: &Path, create: bool) -> Result<Self, KeyError> {
        let (true, Some(parent)) = (path.is_absolute(), path.parent()) else {
            return Err(KeyError::Invalid("Expected an absolute client key database path"));
        };
        if !owned_privately(&fs::metadata(parent)?) {
            return Err(KeyError::Invalid("Use a private client key directory (0700)"));
        }
        if create {
            // Never open an existing file here. Closing it would drop SQLite's locks.
            match OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                other => drop(other?),
            }
        }
        let info = fs::symlink_metadata(path)?;
        if !info.is_file() || !owned_privately(&info) {
            return Err(KeyError::Invalid("Use a private regular client key file (0600)"));
        }
        let registry = Self { path: path.to_owned() };
        registry.write(|db| {
            if create && !db.prepare("SELECT 1 FROM sqlite_master LIMIT 1")?.exists([])? {
                db.execute_batch(SCHEMA)?;
            }
            db.prepare(
                "SELECT key_id, digest, client, models, operations, expires, blocked \
                 FROM client_keys LIMIT 0",
            )?;
            db.prepare("SELECT digest FROM retired_keys LIMIT 0")?;
            Ok(())
        })?;
        Ok(registry)
    }

    fn write<T>(
        &self,
        run: impl FnOnce(&Transaction<'_>) -> Result<T, KeyError>,
    ) -> Result<T, KeyError> {
        let mut db = open(&self.path, true, BUSY)?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let result = run(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    /// Returns the new key's ID.
    pub fn register(&self, key: &str, access: &ClientAccess) -> Result<String, KeyError> {
        let digest = registration_digest(key)?;
        access.check()?;
        let key_id = uuid4_hex();
        self.write(|db| {
            require_fresh(db, &digest)?;
            let (models, operations) = grants(access);
            db.execute(
                "INSERT INTO client_keys VALUES (?, ?, ?, ?, ?, ?, 0)",
                params![key_id, digest, access.client_id, models, operations, access.expires_at],
            )?;
            Ok(())
        })?;
        Ok(key_id)
    }

    /// Replace the grants. Neither the client nor a block changes. False for an unknown ID.
    pub fn update(&self, key_id: &str, access: &ClientAccess) -> Result<bool, KeyError> {
        access.check()?;
        self.write(|db| {
            let mut query = db.prepare("SELECT client FROM client_keys WHERE key_id=?")?;
            let mut rows = query.query([key_id])?;
            let Some(row) = rows.next()? else { return Ok(false) };
            if row.get_ref(0)?.as_str().ok() != Some(access.client_id.as_str()) {
                return Err(KeyError::Invalid("Cannot reassign client identity"));
            }
            let (models, operations) = grants(access);
            db.execute(
                "UPDATE client_keys SET models=?, operations=?, expires=? WHERE key_id=?",
                params![models, operations, access.expires_at, key_id],
            )?;
            Ok(true)
        })
    }

    fn retire(
        &self,
        find: impl FnOnce(&Transaction<'_>) -> Result<Option<Vec<u8>>, KeyError>,
        replacement: Option<[u8; 32]>,
    ) -> Result<bool, KeyError> {
        self.write(|db| {
            let Some(old) = find(db)? else { return Ok(false) };
            match replacement {
                Some(new) => {
                    require_fresh(db, &new)?;
                    db.execute(
                        "UPDATE client_keys SET digest=? WHERE digest=?",
                        params![new, old],
                    )?;
                }
                None => {
                    db.execute("DELETE FROM client_keys WHERE digest=?", params![old])?;
                }
            }
            db.execute("INSERT INTO retired_keys VALUES (?)", params![old])?;
            Ok(true)
        })
    }

    /// Give a registration a new key. False if the old key is unknown.
    pub fn rotate(&self, old_key: &str, new_key: &str) -> Result<bool, KeyError> {
        let new = registration_digest(new_key)?;
        let old = digest(old_key);
        self.retire(|db| known(db, &old), Some(new))
    }
    pub fn rotate_id(&self, key_id: &str, new_key: &str) -> Result<bool, KeyError> {
        let new = registration_digest(new_key)?;
        self.retire(|db| digest_of(db, key_id), Some(new))
    }
    /// Remove a key for good. False if it is unknown.
    pub fn revoke(&self, key: &str) -> Result<bool, KeyError> {
        let old = digest(key);
        self.retire(|db| known(db, &old), None)
    }
    pub fn revoke_id(&self, key_id: &str) -> Result<bool, KeyError> {
        self.retire(|db| digest_of(db, key_id), None)
    }

    /// Suspend or restore a key. False for an unknown ID.
    pub fn set_blocked(&self, key_id: &str, blocked: bool) -> Result<bool, KeyError> {
        self.write(|db| {
            let sql = "UPDATE client_keys SET blocked=? WHERE key_id=?";
            Ok(db.execute(sql, params![blocked, key_id])? == 1)
        })
    }
    pub fn block_key(&self, key: &str, blocked: bool) -> Result<bool, KeyError> {
        let digest = digest(key);
        self.write(|db| {
            let sql = "UPDATE client_keys SET blocked=? WHERE digest=?";
            Ok(db.execute(sql, params![blocked, digest])? == 1)
        })
    }

    pub fn describe(&self, key_id: &str) -> Result<Option<KeyInfo>, KeyError> {
        let sql = "SELECT client, models, operations, expires, key_id, blocked \
                   FROM client_keys WHERE key_id=?";
        Ok(self.list(sql, &[key_id])?.pop())
    }
    /// Every key, by client and then ID.
    pub fn keys(&self) -> Result<Vec<KeyInfo>, KeyError> {
        let sql = "SELECT client, models, operations, expires, key_id, blocked \
                   FROM client_keys ORDER BY client, key_id";
        self.list(sql, &[])
    }
    fn list(&self, sql: &str, values: &[&str]) -> Result<Vec<KeyInfo>, KeyError> {
        let db = open(&self.path, false, BUSY)?;
        let mut query = db.prepare(sql)?;
        let mut rows = query.query(rusqlite::params_from_iter(values))?;
        let mut found = Vec::new();
        while let Some(row) = rows.next()? {
            found.push(KeyInfo { access: access(row)?, key_id: row.get(4)?, blocked: row.get(5)? });
        }
        Ok(found)
    }
}

// The text, spaces included, is stored in sqlite_master. Keep it as Python writes it.
const SCHEMA: &str = "CREATE TABLE client_keys (
                    key_id TEXT PRIMARY KEY, digest BLOB NOT NULL UNIQUE,
                    client TEXT NOT NULL, models TEXT NOT NULL, operations TEXT,
                    expires INTEGER, blocked INTEGER NOT NULL CHECK(blocked IN (0,1))
                );
                CREATE TABLE retired_keys (digest BLOB PRIMARY KEY);";

fn require_fresh(db: &Connection, digest: &[u8; 32]) -> Result<(), KeyError> {
    let used = db
        .prepare(
            "SELECT 1 FROM client_keys WHERE digest=?1 \
             UNION ALL SELECT 1 FROM retired_keys WHERE digest=?1",
        )?
        .exists([digest])?;
    if used {
        return Err(KeyError::Invalid("Client key already registered or retired"));
    }
    Ok(())
}

fn known(db: &Connection, digest: &[u8; 32]) -> Result<Option<Vec<u8>>, KeyError> {
    let found = db.prepare("SELECT 1 FROM client_keys WHERE digest=?")?.exists([digest])?;
    Ok(found.then(|| digest.to_vec()))
}

fn digest_of(db: &Connection, key_id: &str) -> Result<Option<Vec<u8>>, KeyError> {
    let mut query = db.prepare("SELECT digest FROM client_keys WHERE key_id=?")?;
    let mut rows = query.query([key_id])?;
    Ok(match rows.next()? {
        Some(row) => Some(row.get(0)?),
        None => None,
    })
}

fn grants(access: &ClientAccess) -> (String, Option<String>) {
    let text =
        |items: &BTreeSet<String>| dump_list(&items.iter().collect::<Vec<_>>(), PyStyle::Default);
    (text(&access.models), access.operations.as_ref().map(text))
}

/// Client, models, operations and expiry, in the first four columns.
fn access(row: &Row<'_>) -> Result<ClientAccess, KeyError> {
    let list = |text: &str| -> Result<BTreeSet<String>, KeyError> {
        Ok(parse_list(text).ok_or(INVALID)?.into_iter().collect())
    };
    let access = ClientAccess {
        client_id: column_text(row, 0).map_err(|_| INVALID)?.to_owned(),
        models: list(column_text(row, 1).map_err(|_| INVALID)?)?,
        operations: match column_optional(row, 2).map_err(|_| INVALID)? {
            Some(text) => Some(list(&text)?),
            None => None,
        },
        expires_at: match row.get_ref(3)? {
            ValueRef::Null => None,
            ValueRef::Integer(time) => Some(time),
            _ => return Err(INVALID),
        },
    };
    access.check().map_err(|_| INVALID)?;
    Ok(access)
}

enum Ask {
    Grants([u8; 32], oneshot::Sender<Result<Option<Caller>, StoreError>>),
    /// The key's ID as well, for objects that belong to a key.
    Active([u8; 32], oneshot::Sender<Result<Option<KeyInfo>, StoreError>>),
}

/// Lookups for requests. Cheap to share, and never waits for a lock on the runtime.
pub struct SqliteKeys {
    asks: SyncSender<Ask>,
    known: Mutex<Known>,
}

/// Lookups that can wait. Python allows 1,024 per worker process.
const MAX_WAITING: usize = 8192;
const BATCH: usize = 64;
const MAX_CACHED: usize = 100_000;

impl SqliteKeys {
    /// Checks the directory, file and tables, like [`KeyRegistry::open`].
    pub fn open(path: &Path, create: bool) -> Result<Self, KeyError> {
        KeyRegistry::open(path, create)?;
        let (asks, queue) = sync_channel(MAX_WAITING);
        let reader = Reader { path: path.to_owned(), open: None };
        let known =
            Known { path: path.to_owned(), wal: with_suffix(path, "-wal"), open: None, turn: 0 };
        std::thread::Builder::new()
            .name("gw-sqlite-keys".into())
            .spawn(move || reader.run(&queue))?;
        Ok(Self { asks, known: Mutex::new(known) })
    }

    async fn ask<T>(
        &self,
        ask: impl FnOnce(oneshot::Sender<Result<T, StoreError>>) -> Ask,
    ) -> Result<T, StoreError> {
        let (reply, answer) = oneshot::channel();
        self.asks.try_send(ask(reply)).map_err(|_| StoreError::Unavailable)?;
        answer.await.unwrap_or(Err(StoreError::Unavailable))
    }

    /// The ID and current grants of a key that is neither blocked nor expired.
    pub async fn lookup_active(&self, digest: &[u8; 32]) -> Result<Option<KeyInfo>, StoreError> {
        self.ask(|reply| Ask::Active(*digest, reply)).await
    }
}

impl KeyStore for SqliteKeys {
    fn lookup<'a>(
        &'a self,
        digest: &'a [u8; 32],
    ) -> BoxFuture<'a, Result<Option<Caller>, StoreError>> {
        Box::pin(async move {
            // The turn is from before the read below, so a commit in between makes it stale.
            let turn = match self.known(|known| known.check(digest)) {
                Some(Ok(caller)) => return Ok(Some(caller)),
                Some(Err(turn)) => turn,
                None => None,
            };
            let found = self.ask(|reply| Ask::Grants(*digest, reply)).await?;
            if let (Some(turn), Some(caller)) = (turn, &found) {
                self.known(|known| known.remember(turn, *digest, caller));
            }
            Ok(found)
        })
    }
}

impl SqliteKeys {
    /// `None` if another request is in there. Nobody waits: the thread can answer too.
    fn known<T>(&self, run: impl FnOnce(&mut Known) -> T) -> Option<T> {
        match self.known.try_lock() {
            Ok(mut known) => Some(run(&mut known)),
            Err(TryLockError::Poisoned(broken)) => {
                self.known.clear_poison();
                let mut known = broken.into_inner();
                known.open = None;
                Some(run(&mut known))
            }
            Err(TryLockError::WouldBlock) => None,
        }
    }
}

/// Grants that the thread has read, and a connection of its own that proves they are current.
struct Known {
    path: PathBuf,
    wal: PathBuf,
    open: Option<Open>,
    /// Counts how often the grants were forgotten.
    turn: u64,
}

impl Known {
    /// The caller if its grant is here and nothing was committed since it was read. Otherwise
    /// the turn for [`remember`](Self::remember), or `None` if that can't be told without waiting.
    fn check(&mut self, digest: &[u8; 32]) -> Result<Caller, Option<u64>> {
        if self.current().is_err() {
            self.open = None;
            return Err(None);
        }
        match self.open.as_ref().and_then(|open| open.grants.get(digest)) {
            Some(caller) => Ok(caller.clone()),
            None => Err(Some(self.turn)),
        }
    }

    fn current(&mut self) -> Result<(), Failed> {
        let id = identity(&self.path)?;
        if fs::symlink_metadata(&self.wal).is_ok() {
            return Err(Failed { busy: false });
        }
        if self.open.as_ref().is_none_or(|open| open.id != id) {
            self.open = None;
            self.turn += 1;
            let db = open(&self.path, false, Duration::ZERO)?;
            self.open = Some(Open { db, id, version: 0, grants: HashMap::new() });
        }
        let Some(open) = self.open.as_mut() else { return Err(Failed { busy: false }) };
        if open.renew()? {
            self.turn += 1;
        }
        Ok(())
    }

    fn remember(&mut self, turn: u64, digest: [u8; 32], caller: &Caller) {
        if let Some(open) = self.open.as_mut().filter(|_| self.turn == turn)
            && open.grants.len() < MAX_CACHED
        {
            open.grants.insert(digest, caller.clone());
        }
    }
}

struct Open {
    db: Connection,
    id: FileId,
    version: i64,
    /// Grants read at `version` or later. Unknown keys are never kept: anyone can invent them.
    grants: HashMap<[u8; 32], Caller>,
}

impl Open {
    /// Forget the grants if anything was committed. True if so.
    fn renew(&mut self) -> Result<bool, Failed> {
        let version =
            self.db.prepare_cached("PRAGMA data_version")?.query_row([], |row| row.get(0))?;
        let changed = self.version != version;
        if changed {
            self.grants.clear();
            self.version = version;
        }
        Ok(changed)
    }
}

struct Reader {
    path: PathBuf,
    open: Option<Open>,
}

/// True if another process held the lock for the whole wait.
struct Failed {
    busy: bool,
}
impl From<rusqlite::Error> for Failed {
    fn from(e: rusqlite::Error) -> Self {
        let code = e.sqlite_error_code();
        let busy = matches!(code, Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked));
        Self { busy }
    }
}

fn identity(path: &Path) -> Result<FileId, Failed> {
    let info = fs::symlink_metadata(path).map_err(|_| Failed { busy: false })?;
    if !info.is_file() || !owned_privately(&info) || info.mode() & 0o400 == 0 {
        return Err(Failed { busy: false });
    }
    Ok(FileId::of(&info))
}

impl Reader {
    fn run(mut self, queue: &Receiver<Ask>) {
        while let Ok(first) = queue.recv() {
            // Everyone in this batch asked before the check below, so one check serves all.
            let mut batch = vec![first];
            while batch.len() < BATCH
                && let Ok(next) = queue.try_recv()
            {
                batch.push(next);
            }
            if let Err(Failed { busy }) = self.answer(&mut batch) {
                self.open = None;
                if busy {
                    // One wait is enough for everyone who sat through it.
                    batch.extend(queue.try_iter().take(MAX_WAITING));
                }
                for ask in batch {
                    match ask {
                        Ask::Grants(_, reply) => drop(reply.send(Err(StoreError::Unavailable))),
                        Ask::Active(_, reply) => drop(reply.send(Err(StoreError::Unavailable))),
                    }
                }
            }
        }
    }

    /// Answers and removes asks from the batch. On an error the rest get no answer.
    fn answer(&mut self, batch: &mut Vec<Ask>) -> Result<(), Failed> {
        let id = identity(&self.path)?;
        if self.open.as_ref().is_none_or(|open| open.id != id) {
            self.open = None;
            let db = open(&self.path, false, BUSY)?;
            self.open = Some(Open { db, id, version: 0, grants: HashMap::new() });
        }
        let Some(open) = self.open.as_mut() else { return Err(Failed { busy: false }) };
        // This version is older than any row read below. If a commit lands in between,
        // the next check sees another version and forgets those rows.
        open.renew()?;
        let mut found: HashMap<[u8; 32], Option<Caller>> = HashMap::new();
        for ask in batch.iter() {
            if let Ask::Grants(digest, reply) = ask
                && !reply.is_closed()
                && !open.grants.contains_key(digest)
                && !found.contains_key(digest)
            {
                match read_grant(&open.db, digest)? {
                    Some(Ok(caller)) => drop(found.insert(*digest, Some(caller))),
                    // A malformed grant must not deny another client's request.
                    Some(Err(_)) => drop(found.insert(*digest, None)),
                    None => {}
                }
            }
        }
        let mut active = Vec::new();
        for ask in batch.iter() {
            if let Ask::Active(digest, _) = ask {
                active.push(read_active(&open.db, digest)?);
            }
        }
        // Whatever was read must have come from the file that is still there.
        let now = identity(&self.path)?;
        let Some(open) = self.open.as_mut() else { return Err(Failed { busy: false }) };
        if now.file != id.file {
            return Err(Failed { busy: false });
        }
        let mut active = active.into_iter();
        for ask in batch.drain(..) {
            match ask {
                Ask::Grants(digest, reply) => {
                    let answer = match (open.grants.get(&digest), found.get(&digest)) {
                        (Some(caller), _) | (None, Some(Some(caller))) => Ok(Some(caller.clone())),
                        (None, Some(None)) => Err(StoreError::Unavailable),
                        (None, None) => Ok(None),
                    };
                    let _ = reply.send(answer);
                }
                Ask::Active(_, reply) => {
                    let answer = active.next().unwrap_or(Err(KeyError::Unavailable));
                    let _ = reply.send(answer.map_err(|_| StoreError::Unavailable));
                }
            }
        }
        for (digest, caller) in found {
            if let Some(caller) = caller
                && open.grants.len() < MAX_CACHED
            {
                open.grants.insert(digest, caller);
            }
        }
        Ok(())
    }
}

type Found<T> = Result<Option<Result<T, KeyError>>, rusqlite::Error>;

fn read_grant(db: &Connection, digest: &[u8; 32]) -> Found<Caller> {
    let mut query = db.prepare_cached(
        "SELECT client, models, operations, expires FROM client_keys \
         WHERE digest=? AND blocked=0",
    )?;
    let mut rows = query.query([digest])?;
    Ok(rows.next()?.map(|row| access(row).map(|access| access.caller(*digest))))
}

fn read_active(
    db: &Connection,
    digest: &[u8; 32],
) -> Result<Result<Option<KeyInfo>, KeyError>, rusqlite::Error> {
    let mut query = db.prepare_cached(
        "SELECT client, models, operations, expires, key_id FROM client_keys \
         WHERE digest=? AND blocked=0 \
           AND (expires IS NULL OR expires > CAST(strftime('%s', 'now') AS INTEGER))",
    )?;
    let mut rows = query.query([digest])?;
    let Some(row) = rows.next()? else { return Ok(Ok(None)) };
    let Ok(key_id) = column_text(row, 4).map(str::to_owned) else { return Ok(Err(INVALID)) };
    Ok(access(row).map(|access| Some(KeyInfo { key_id, access, blocked: false })))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn a_known_key_needs_no_other_thread_until_something_changes() {
        let dir = std::env::temp_dir().join(format!("gw-known-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, PermissionsExt::from_mode(0o700)).unwrap();
        let path = dir.join("keys.db");
        let registry = KeyRegistry::open(&path, true).unwrap();
        let access = ClientAccess {
            client_id: "a".into(),
            models: ["m".to_owned()].into(),
            operations: None,
            expires_at: None,
        };
        let id = registry.register("key", &access).unwrap();
        let key = digest("key");
        let keys = SqliteKeys::open(&path, false).unwrap();
        let known = || keys.known(|known| known.check(&key).is_ok()).unwrap();
        assert!(!known());
        assert!(keys.lookup(&key).await.unwrap().is_some());
        assert!(known());
        // A turn from before a commit is worthless afterwards.
        let turn = keys.known(|known| known.turn).unwrap();
        registry.set_blocked(&id, true).unwrap();
        assert!(!known());
        let caller = access.caller(key);
        keys.known(|known| known.remember(turn, key, &caller)).unwrap();
        assert!(!known());
        assert!(keys.lookup(&key).await.unwrap().is_none());
        registry.set_blocked(&id, false).unwrap();
        assert!(keys.lookup(&key).await.unwrap().is_some() && known());
        // Locked, or in WAL mode: only the thread may wait.
        let db = Connection::open(&path).unwrap();
        db.execute_batch("BEGIN EXCLUSIVE").unwrap();
        assert!(!known());
        db.execute_batch("COMMIT; PRAGMA journal_mode = WAL; UPDATE client_keys SET blocked = 1")
            .unwrap();
        assert!(!known());
        assert!(keys.lookup(&key).await.unwrap().is_none());
        fs::remove_dir_all(&dir).unwrap();
    }
}
