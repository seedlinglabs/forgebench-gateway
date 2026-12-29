//! The ledger's rules, ported from `sqlite_budget.py`. Everything here runs inside a
//! transaction that the caller opened with `BEGIN IMMEDIATE`, or `BEGIN` for reads.

use crate::files::{ensure_attempt_kind, has_attempt_kind, has_group_schema};
use crate::text::{dump_list, is_blank, py_int, valid_request_id};
use gw_types::{Balance, PyStyle, Shortage, StoreError, Units};
use rusqlite::{Connection, OptionalExtension, Row, params, types::ValueRef};
use std::collections::BTreeSet;

#[derive(Debug)]
pub enum LedgerError {
    /// Not enough left. Nothing was held.
    Exceeded(Shortage),
    /// The attempt exists with other terms, or was settled with another amount.
    Conflict,
    Missing,
    /// Larger than this port can count, 2^127 - 1. Python has no such limit.
    Overflow,
    /// A stored value or a setting breaks a rule. Python's ValueError.
    Invalid(&'static str),
    /// A stored value has the wrong type. Python's TypeError.
    Corrupt,
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
}
impl LedgerError {
    pub fn store(&self) -> StoreError {
        match self {
            Self::Exceeded(why) => StoreError::Exceeded(*why),
            Self::Conflict => StoreError::Conflict,
            Self::Missing => StoreError::Missing,
            Self::Overflow => StoreError::Overflow,
            _ => StoreError::Unavailable,
        }
    }
}
impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Exceeded(_) => "Budget exceeded",
            Self::Conflict => "Budget attempt conflict",
            Self::Missing => "Missing budget entry",
            Self::Overflow => "Budget amount too large",
            Self::Invalid(why) => why,
            Self::Corrupt => "Invalid budget ledger",
            // The cause can contain a path.
            Self::Io(_) | Self::Sqlite(_) => "Budget ledger unavailable",
        })
    }
}
impl std::error::Error for LedgerError {}
impl From<std::io::Error> for LedgerError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
impl From<rusqlite::Error> for LedgerError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Sqlite(e)
    }
}
type Result<T> = std::result::Result<T, LedgerError>;

/// One balance and its limit. The limit is fixed once the scope exists.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScopeCap {
    pub scope: String,
    pub cap: Units,
}

pub(crate) struct Entry {
    pub estimate: String,
    pub actual: Option<String>,
}

pub(crate) struct Attempt<'a> {
    pub id: &'a str,
    pub estimate: i128,
}
impl<'a> Attempt<'a> {
    pub(crate) fn new(id: &'a str, estimate: Units) -> Result<Self> {
        if is_blank(id) {
            return Err(LedgerError::Invalid("Expected a nonempty attempt ID"));
        }
        Ok(Self { id, estimate: amount(estimate)? })
    }
}

pub(crate) type Operation<'a> = &'a mut dyn FnMut(&Connection) -> rusqlite::Result<bool>;

pub(crate) fn amount(value: Units) -> Result<i128> {
    i128::try_from(value.0).map_err(|_| LedgerError::Overflow)
}

pub(crate) fn number(text: &str) -> Result<i128> {
    py_int(text).map_err(|large| {
        if large { LedgerError::Overflow } else { LedgerError::Invalid("Invalid budget amount") }
    })
}

pub(crate) fn column_text<'r>(row: &'r Row<'_>, index: usize) -> Result<&'r str> {
    match row.get_ref(index)? {
        ValueRef::Text(text) => std::str::from_utf8(text).map_err(|_| LedgerError::Corrupt),
        _ => Err(LedgerError::Corrupt),
    }
}

pub(crate) fn column_optional(row: &Row<'_>, index: usize) -> Result<Option<String>> {
    match row.get_ref(index)? {
        ValueRef::Null => Ok(None),
        _ => Ok(Some(column_text(row, index)?.to_owned())),
    }
}

/// True for a table or an index with this name.
pub(crate) fn has_table(db: &Connection, name: &str) -> rusqlite::Result<bool> {
    db.prepare_cached("SELECT 1 FROM sqlite_master WHERE name = ?")?.exists([name])
}

/// Every transaction on a running gateway's ledger starts with this.
pub fn check_ledger(db: &Connection, expected: &str) -> Result<()> {
    let mut query = db.prepare_cached("SELECT id FROM budget_ledger LIMIT 2")?;
    let mut rows = query.query([])?;
    let same = match rows.next()? {
        Some(row) => column_text(row, 0).is_ok_and(|id| id == expected),
        None => false,
    };
    if same && rows.next()?.is_none() {
        return Ok(());
    }
    Err(LedgerError::Invalid("Budget ledger identity changed"))
}

/// A verified balance. It can be negative after an overage, never above the cap.
pub(crate) fn valid_balance(limit: i128, cap: &str, balance: &str) -> Result<i128> {
    if cap != limit.to_string() {
        return Err(LedgerError::Invalid("Budget limit differs from persisted scope limit"));
    }
    let remaining = number(balance)?;
    if remaining > limit || remaining.to_string() != balance {
        return Err(LedgerError::Invalid("Invalid budget balance"));
    }
    Ok(remaining)
}

fn balance_row(db: &Connection, scope: &str, limit: i128) -> Result<Option<i128>> {
    let mut query = db.prepare_cached("SELECT cap, balance FROM budget_scopes WHERE scope = ?")?;
    let mut rows = query.query([scope])?;
    match rows.next()? {
        Some(row) => {
            let cap = column_text(row, 0);
            let balance = column_text(row, 1);
            // Python compares the cap first and calls a balance of the wrong type invalid.
            let bad = |_| LedgerError::Invalid("Invalid budget balance");
            Ok(Some(valid_balance(limit, cap.map_err(bad)?, balance.map_err(bad)?)?))
        }
        None => Ok(None),
    }
}

/// A missing balance can't mean a new period if its history survived.
fn require_unused(db: &Connection, scope: &str) -> Result<()> {
    if db
        .prepare_cached("SELECT 1 FROM budget_attempts WHERE scope = ? LIMIT 1")?
        .exists([scope])?
    {
        return Err(LedgerError::Invalid("Missing balance for existing budget scope"));
    }
    Ok(())
}

pub(crate) fn read_balance(db: &Connection, scope: &ScopeCap) -> Result<Balance> {
    let limit = amount(scope.cap)?;
    let Some(remaining) = balance_row(db, &scope.scope, limit)? else {
        require_unused(db, &scope.scope)?;
        return Ok(Balance {
            cap: scope.cap,
            committed: Units(0),
            pending: Units(0),
            remaining: limit,
        });
    };
    let mut query = db.prepare_cached(
        "SELECT estimate FROM budget_attempts WHERE scope = ? AND actual IS NULL",
    )?;
    let mut rows = query.query([&scope.scope])?;
    let mut held = 0i128;
    while let Some(row) = rows.next()? {
        held = held.checked_add(number(column_text(row, 0)?)?).ok_or(LedgerError::Overflow)?;
    }
    let used = limit.checked_sub(remaining).ok_or(LedgerError::Overflow)?;
    let units = |value: Option<i128>| {
        value
            .and_then(|value| u128::try_from(value).ok())
            .map(Units)
            .ok_or(LedgerError::Invalid("Invalid budget balance"))
    };
    Ok(Balance {
        cap: scope.cap,
        committed: units(used.checked_sub(held))?,
        pending: units(Some(held))?,
        remaining,
    })
}

/// The balance and the attempt's entry in one scope.
pub(crate) fn read_scope(
    db: &Connection,
    scope: &ScopeCap,
    attempt: &Attempt<'_>,
    register: bool,
) -> Result<(i128, Option<Entry>)> {
    let limit = amount(scope.cap)?;
    if register {
        let text = limit.to_string();
        let inserted = db
            .prepare_cached(
                "INSERT INTO budget_scopes(scope, cap, balance) VALUES (?, ?, ?) \
                 ON CONFLICT(scope) DO NOTHING",
            )?
            .execute(params![scope.scope, text, text])?;
        if inserted > 0 {
            require_unused(db, &scope.scope)?;
        }
    }
    let balance = balance_row(db, &scope.scope, limit)?.ok_or(LedgerError::Missing)?;
    let mut query = db.prepare_cached(
        "SELECT estimate, actual FROM budget_attempts WHERE scope = ? AND attempt = ?",
    )?;
    let mut rows = query.query([&scope.scope, attempt.id])?;
    let entry = match rows.next()? {
        Some(row) => Some(Entry {
            estimate: column_text(row, 0)?.to_owned(),
            actual: column_optional(row, 1)?,
        }),
        None => None,
    };
    if let Some(entry) = &entry
        && number(&entry.estimate)? != attempt.estimate
    {
        return Err(LedgerError::Conflict);
    }
    Ok((balance, entry))
}

fn store_balance(db: &Connection, scope: &str, balance: i128) -> Result<()> {
    let changed = db
        .prepare_cached("UPDATE budget_scopes SET balance = ? WHERE scope = ?")?
        .execute(params![balance.to_string(), scope])?;
    if changed == 1 { Ok(()) } else { Err(LedgerError::Conflict) }
}

/// Replace a hold with exact spend in one scope. Repeating the same amount changes nothing.
pub(crate) fn settle_scope(
    db: &Connection,
    scope: &str,
    attempt: &Attempt<'_>,
    actual: i128,
    balance: i128,
    entry: Option<&Entry>,
) -> Result<()> {
    let entry = entry.ok_or(LedgerError::Missing)?;
    let text = actual.to_string();
    match &entry.actual {
        Some(previous) if *previous == text => return Ok(()),
        Some(_) => return Err(LedgerError::Conflict),
        None => {}
    }
    let balance = attempt
        .estimate
        .checked_sub(actual)
        .and_then(|back| balance.checked_add(back))
        .ok_or(LedgerError::Overflow)?;
    let changed = db
        .prepare_cached("UPDATE budget_attempts SET actual = ? WHERE scope = ? AND attempt = ?")?
        .execute(params![text, scope, attempt.id])?;
    if changed != 1 {
        return Err(LedgerError::Conflict);
    }
    store_balance(db, scope, balance)
}

/// Hold the estimate in every scope or in none. False means the attempt already exists:
/// roll back, because new scopes may have been registered on the way. `why` finds the reason
/// if the estimate doesn't fit these balances, one for each scope.
pub(crate) fn reserve_group(
    db: &Connection,
    scopes: &[ScopeCap],
    attempt: &Attempt<'_>,
    operation: Option<Operation<'_>>,
    why: impl FnOnce(&[i128]) -> Result<Shortage>,
) -> Result<bool> {
    ensure_attempt_kind(db)?;
    let owned = operation.is_some();
    let binding = group_binding(scopes.iter().map(|s| s.scope.as_str()), owned);
    let register = !check_group(db, scopes, attempt, &binding, true, false)?;
    let states = read_all(db, scopes, attempt, register)?;
    if states.iter().any(|(_, entry)| entry.is_some()) {
        return Ok(false);
    }
    if states.iter().any(|(balance, _)| attempt.estimate > *balance) {
        let balances: Vec<i128> = states.iter().map(|(balance, _)| *balance).collect();
        return Err(LedgerError::Exceeded(why(&balances)?));
    }
    for (scope, (balance, _)) in scopes.iter().zip(&states) {
        db.prepare_cached(
            "INSERT INTO budget_attempts(scope, attempt, estimate, kind) VALUES (?, ?, ?, ?)",
        )?
        .execute(params![
            scope.scope,
            attempt.id,
            attempt.estimate.to_string(),
            if owned { "operation" } else { "group" }
        ])?;
        let left = balance.checked_sub(attempt.estimate).ok_or(LedgerError::Overflow)?;
        store_balance(db, &scope.scope, left)?;
    }
    db.prepare_cached("INSERT INTO budget_groups(attempt, estimate, scopes) VALUES (?, ?, ?)")?
        .execute(params![attempt.id, attempt.estimate.to_string(), binding])?;
    transition(db, operation)?;
    Ok(true)
}

/// Replace the hold in every scope. True if an operation made its transition.
pub(crate) fn settle_group(
    db: &Connection,
    scopes: &[ScopeCap],
    attempt: &Attempt<'_>,
    actual: i128,
    operation: Option<Operation<'_>>,
) -> Result<bool> {
    let owned = operation.is_some();
    let binding = group_binding(scopes.iter().map(|s| s.scope.as_str()), owned);
    check_group(db, scopes, attempt, &binding, false, false)?;
    let states = read_all(db, scopes, attempt, false)?;
    if owned {
        // These attempts have always been atomic, so a partial settlement is no replay.
        let estimate = attempt.estimate.to_string();
        let all = |wanted: Option<&str>| {
            states.iter().all(|(_, entry)| {
                entry
                    .as_ref()
                    .is_some_and(|e| e.estimate == estimate && e.actual.as_deref() == wanted)
            })
        };
        if all(Some(&actual.to_string())) {
            return Ok(false);
        }
        if !all(None) {
            return Err(LedgerError::Conflict);
        }
    }
    for (scope, (balance, entry)) in scopes.iter().zip(&states) {
        settle_scope(db, &scope.scope, attempt, actual, *balance, entry.as_ref())?;
    }
    transition(db, operation)?;
    Ok(owned)
}

fn transition(db: &Connection, operation: Option<Operation<'_>>) -> Result<()> {
    let Some(run) = operation else { return Ok(()) };
    if run(db)? { Ok(()) } else { Err(LedgerError::Conflict) }
}

fn read_all(
    db: &Connection,
    scopes: &[ScopeCap],
    attempt: &Attempt<'_>,
    register: bool,
) -> Result<Vec<(i128, Option<Entry>)>> {
    scopes.iter().map(|scope| read_scope(db, scope, attempt, register)).collect()
}

/// Keep the provider's request ID with a pending hold. Never changes a balance.
pub(crate) fn record_request(
    db: &Connection,
    scopes: &[ScopeCap],
    attempt: &Attempt<'_>,
    provider: &str,
    id: &str,
) -> Result<bool> {
    if !valid_request_id(provider, id) {
        return Ok(false);
    }
    let binding = group_binding(scopes.iter().map(|s| s.scope.as_str()), false);
    check_group(db, scopes, attempt, &binding, false, true)?;
    let estimate = attempt.estimate.to_string();
    for (_, entry) in read_all(db, scopes, attempt, false)? {
        if !entry.is_some_and(|e| e.estimate == estimate && e.actual.is_none()) {
            return Ok(false);
        }
    }
    db.execute_batch(
        "
                    CREATE TABLE IF NOT EXISTS budget_requests (
                        attempt TEXT NOT NULL PRIMARY KEY,
                        provider TEXT NOT NULL, request_id TEXT NOT NULL
                    )
                ",
    )?;
    db.prepare_cached(
        "INSERT INTO budget_requests(attempt, provider, request_id) VALUES (?, ?, ?) \
         ON CONFLICT(attempt) DO NOTHING",
    )?
    .execute([attempt.id, provider, id])?;
    Ok(true)
}

/// The scopes an attempt was admitted under. The tag on operations keeps ordinary
/// settlement away from them.
pub(crate) fn group_binding<'a>(scopes: impl Iterator<Item = &'a str>, operation: bool) -> String {
    let ordered: Vec<&str> = scopes.collect::<BTreeSet<_>>().into_iter().collect();
    let list = dump_list(&ordered, PyStyle::Compact);
    if operation { format!("{{\"operation-v1\":{list}}}") } else { list }
}

pub(crate) fn read_binding(db: &Connection, attempt: &str) -> Result<Option<(String, String)>> {
    let mut query =
        db.prepare_cached("SELECT estimate, scopes FROM budget_groups WHERE attempt = ?")?;
    let mut rows = query.query([attempt])?;
    match rows.next()? {
        Some(row) => Ok(Some((column_text(row, 0)?.to_owned(), column_text(row, 1)?.to_owned()))),
        None => Ok(None),
    }
}

/// Compare the attempt with its recorded group. True if the group exists.
fn check_group(
    db: &Connection,
    scopes: &[ScopeCap],
    attempt: &Attempt<'_>,
    binding: &str,
    reserve: bool,
    evidence: bool,
) -> Result<bool> {
    let original = read_binding(db, attempt.id)?;
    let wanted: BTreeSet<&str> = scopes.iter().map(|s| s.scope.as_str()).collect();
    let mut recorded = BTreeSet::new();
    let mut query =
        db.prepare_cached("SELECT scope FROM budget_attempts WHERE attempt = ? LIMIT ?")?;
    let limit = i64::try_from(wanted.len()).unwrap_or(i64::MAX).saturating_add(1);
    let mut rows = query.query(params![attempt.id, limit])?;
    while let Some(row) = rows.next()? {
        recorded.insert(column_text(row, 0)?.to_owned());
    }
    let inside = recorded.iter().all(|scope| wanted.contains(scope.as_str()));
    if let Some((estimate, original)) = original {
        if !inside || recorded.len() != wanted.len() || estimate != attempt.estimate.to_string() {
            return Err(LedgerError::Conflict);
        }
        let owned = original == group_binding(wanted.into_iter(), true);
        if original != binding && !(evidence && owned) {
            return Err(LedgerError::Conflict);
        }
        check_group_kind(db, attempt.id, owned)?;
        return Ok(true);
    }
    if !inside || (!recorded.is_empty() && !reserve) {
        return Err(LedgerError::Conflict);
    }
    if reserve { Ok(false) } else { Err(LedgerError::Missing) }
}

/// A group from before the upgrade has no tags. Never accept a mix.
pub(crate) fn check_group_kind(db: &Connection, attempt: &str, owned: bool) -> Result<()> {
    if !has_attempt_kind(db)? {
        return Ok(());
    }
    let mut query =
        db.prepare_cached("SELECT DISTINCT kind FROM budget_attempts WHERE attempt = ? LIMIT 2")?;
    let mut rows = query.query([attempt])?;
    let good = match rows.next()? {
        Some(row) => match row.get_ref(0)? {
            ValueRef::Null => true,
            ValueRef::Text(kind) => kind == if owned { &b"operation"[..] } else { &b"group"[..] },
            _ => false,
        },
        None => false,
    };
    if good && rows.next()?.is_none() { Ok(()) } else { Err(LedgerError::Conflict) }
}

/// Refuse to settle one scope of a group on its own.
pub(crate) fn check_single_scope(db: &Connection, scope: &str, attempt: &str) -> Result<()> {
    let grouped = has_group_schema(db)?;
    if grouped && read_binding(db, attempt)?.is_some() {
        return Err(LedgerError::Conflict);
    }
    if has_attempt_kind(db)? {
        let owned = db
            .query_row(
                "SELECT 1 FROM budget_attempts WHERE scope = ? AND attempt = ? AND kind IS NOT 'single'",
                [scope, attempt],
                |_| Ok(()),
            )
            .optional()?;
        if owned.is_some() {
            return Err(LedgerError::Conflict);
        }
    } else if grouped {
        return Err(LedgerError::Conflict);
    }
    Ok(())
}
