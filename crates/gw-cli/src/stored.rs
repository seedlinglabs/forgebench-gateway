//! `ledger stored`: spend of stored responses that a crash left open. Replaces
//! `reconcile_stored.py`.

use crate::request::{Answer, Fields, Refused, count, is_hex, object, units};
use crate::{Env, paths};
use gw_store_sqlite::check_ledger;
use gw_store_sqlite::reconcile::{AttemptStates, attempt_states, settle_states};
use gw_types::{Units, Value};
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::path::Path;
use std::time::Duration;

pub(crate) const HELP: &str = "\
Resolve uncertain stored-response spend offline without dispatching a request.

Stop all workers and back up the private ledger first. For inspect, pass a
JSON object on stdin with path and the original ledger_id. Page with after
(the last local attempt).
For apply, include one returned attempt, estimate and stage plus actual,
evidence and reference as in \"ledger sqlite\". Verify spend independently.
An interrupted attempt may have left a provider object. This command only
accounts for its cost and never publishes, fetches or deletes that object.";

const PAGE: usize = 100;

pub(crate) fn run(action: &str, mut fields: Fields, _: Env<'_>) -> Answer<Value> {
    let path = fields.path()?;
    let ledger = id(fields.text("ledger_id")?)?;
    if !paths::is_private_file(&path)? {
        return Err(Refused);
    }
    let write = action == "apply";
    let mut db = open(&path, write)?;
    let behavior =
        if write { TransactionBehavior::Immediate } else { TransactionBehavior::Deferred };
    let tx = db.transaction_with_behavior(behavior)?;
    let marker = paths::suffixed(&path, ".ledger-id");
    if !paths::is_private_file(&marker)? || std::fs::read(&marker)? != ledger.as_bytes() {
        return Err(Refused);
    }
    check_ledger(&tx, &ledger)?;
    let answer = if write { apply(&tx, fields)? } else { inspect(&tx, fields)? };
    tx.commit()?;
    Ok(answer)
}

fn open(path: &Path, write: bool) -> Answer<Connection> {
    let mode =
        if write { OpenFlags::SQLITE_OPEN_READ_WRITE } else { OpenFlags::SQLITE_OPEN_READ_ONLY };
    let db = Connection::open_with_flags(path, mode | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    db.busy_timeout(Duration::from_secs(5))?;
    db.pragma_update(None, "trusted_schema", false)?;
    if write {
        // FULL alone can lose a confirmed commit in a power failure.
        db.pragma_update(None, "synchronous", "EXTRA")?;
    }
    Ok(db)
}

fn id(text: String) -> Answer<String> {
    if is_hex(&text, 32) { Ok(text) } else { Err(Refused) }
}

/// Decimal text in its one valid form.
fn amount(text: &str) -> Answer<Units> {
    let value: u128 = text.parse().map_err(|_| Refused)?;
    if value.to_string() == text { Ok(Units(value)) } else { Err(Refused) }
}

fn inspect(db: &Connection, mut fields: Fields) -> Answer<Value> {
    let after = if fields.is_empty() { String::new() } else { id(fields.text("after")?)? };
    fields.end()?;
    let mut query = db.prepare(
        "SELECT o.attempt, g.estimate, o.state FROM response_objects AS o \
         LEFT JOIN budget_groups AS g USING (attempt) \
         WHERE o.state != 'active' AND o.attempt > ? ORDER BY o.attempt LIMIT ?",
    )?;
    let mut rows = query.query(params![after, PAGE as i64 + 1])?;
    let mut items = Vec::new();
    let mut has_more = false;
    while let Some(row) = rows.next()? {
        if items.len() == PAGE {
            has_more = true;
            break;
        }
        let attempt = id(row.get(0)?)?;
        let estimate = amount(&row.get::<_, String>(1)?)?;
        let stage: String = row.get(2)?;
        open_states(db, &attempt, estimate, &stage)?;
        items.push(object([
            ("attempt", attempt.into()),
            ("estimate", units(estimate)),
            ("stage", stage.into()),
        ]));
    }
    Ok(object([("unresolved", items.into()), ("has_more", has_more.into())]))
}

/// The scopes of an attempt that is still open in the ledger and in the object table.
fn open_states(
    db: &Connection,
    attempt: &str,
    estimate: Units,
    stage: &str,
) -> Answer<AttemptStates> {
    if stage != "pending" && stage != "dispatched" {
        return Err(Refused);
    }
    let mut query =
        db.prepare("SELECT state = ?, envelope IS NULL FROM response_objects WHERE attempt = ?")?;
    let found: Vec<(bool, bool)> = query
        .query_map([stage, attempt], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let states = attempt_states(db, attempt, estimate)?;
    let open = states.scopes.iter().all(|scope| scope.actual.is_none());
    if found != [(true, true)] || !states.operation_owned || !open {
        return Err(Refused);
    }
    Ok(states)
}

fn apply(db: &Connection, mut fields: Fields) -> Answer<Value> {
    let actual = fields.settlement()?;
    let stage = fields.text("stage")?;
    let (attempt, estimate) = fields.hold()?;
    let attempt = id(attempt)?;
    let states = open_states(db, &attempt, estimate, &stage)?;
    // Only an attempt that may have reached the provider can have cost anything.
    if actual != Units(0) && stage != "dispatched" {
        return Err(Refused);
    }
    for state in &states.scopes {
        // The balance must agree with every entry of its scope before it may change.
        let mut query =
            db.prepare("SELECT coalesce(actual, estimate) FROM budget_attempts WHERE scope = ?")?;
        let mut rows = query.query([&state.scope.scope])?;
        let mut left = i128::try_from(state.scope.cap.0).map_err(|_| Refused)?;
        while let Some(row) = rows.next()? {
            let used = i128::try_from(amount(&row.get::<_, String>(0)?)?.0).map_err(|_| Refused)?;
            left = left.checked_sub(used).ok_or(Refused)?;
        }
        if left != state.remaining {
            return Err(Refused);
        }
    }
    settle_states(db, &attempt, estimate, &states, actual)?;
    // Without its row, no late worker can activate the handle, and a repeat of this command
    // fails instead of settling twice.
    let removed = db.execute(
        "DELETE FROM response_objects WHERE attempt = ? AND state = ? AND envelope IS NULL",
        [&attempt, &stage],
    )?;
    if removed != 1 {
        return Err(Refused);
    }
    Ok(object([("status", "settled".into()), ("scopes", count(states.scopes.len()))]))
}
