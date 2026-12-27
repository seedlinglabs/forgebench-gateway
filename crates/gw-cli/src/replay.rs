//! `ledger replay`: idempotency claims in SQLite. Replaces `reconcile_idempotency.py`.

use crate::request::{Answer, Fields, Refused, object};
use crate::{Env, paths};
use gw_types::Value;
use rusqlite::{Connection, OpenFlags};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const HELP: &str = r#"Offline inspection only. Stop every worker and back up the database first.

For inspect, pipe {"path":"/absolute/replay.db"} on stdin.

Active claims have an owner and no expiry. Uncertain markers have no owner
and are reported only until expiry. Row numbers are local to this snapshot
and can be reused. Neither state proves whether a request was sent or billed.
Verify provider and billing records independently. This tool cannot settle
claims. Use a cleanly closed database without journal or WAL sidecars."#;

pub(crate) fn run(_: &str, mut fields: Fields, _: Env<'_>) -> Answer<Value> {
    let path = fields.path()?;
    fields.end()?;
    if !paths::is_private_directory(paths::parent(&path))? || !paths::is_private_file(&path)? {
        return Err(Refused);
    }
    // An immutable read skips recovery and locks, so a database in use would give a stale answer.
    for suffix in ["-journal", "-wal", "-shm"] {
        match std::fs::symlink_metadata(paths::suffixed(&path, suffix)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            _ => return Err(Refused),
        }
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let mut db = Connection::open_with_flags(uri(&path) + "?mode=ro&immutable=1", flags)?;
    db.pragma_update(None, "query_only", true)?;
    db.pragma_update(None, "trusted_schema", false)?;
    let tx = db.transaction()?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    let counted: bool = tx.query_row(
        "SELECT occupied = (SELECT count(*) FROM replay) FROM replay_config WHERE id=1",
        [],
        |row| row.get(0),
    )?;
    if version != 1 || !counted {
        return Err(Refused);
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| Refused)?.as_secs_f64();
    let mut query = tx.prepare(
        "SELECT rowid, owner IS NOT NULL, expires IS NULL, status IS NULL
         FROM replay WHERE expires IS NULL OR expires > ? ORDER BY rowid",
    )?;
    let mut rows = query.query([now])?;
    let (mut active, mut uncertain, mut claims) = (0u64, 0u64, Vec::new());
    while let Some(row) = rows.next()? {
        let (id, owned): (i64, bool) = (row.get(0)?, row.get(1)?);
        let (permanent, unresolved): (bool, bool) = (row.get(2)?, row.get(3)?);
        if owned != permanent || (owned && !unresolved) {
            return Err(Refused);
        }
        if unresolved {
            *(if owned { &mut active } else { &mut uncertain }) += 1;
            let state = if owned { "active" } else { "uncertain" };
            claims.push(object([("rowid", id.into()), ("status", state.into())]));
        }
    }
    Ok(object([
        ("active", active.into()),
        ("uncertain", uncertain.into()),
        ("claims", claims.into()),
    ]))
}

/// SQLite takes `immutable` only from a URI.
pub(crate) fn uri(path: &Path) -> String {
    let mut text = String::from("file://");
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'.' | b'-' | b'_' | b'~' => {
                text.push(char::from(*byte));
            }
            _ => text.push_str(&format!("%{byte:02X}")),
        }
    }
    text
}
