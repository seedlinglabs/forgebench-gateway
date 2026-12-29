//! Finding and settling holds that a crash left behind. Stop all workers and back up the
//! ledger first. Ported from `policy_attempts.py`, `reconcile_policy.py` and
//! `reconcile_budget.py`. The commands and their JSON belong to `gw-cli`.

use crate::calendar::{Period, ScopeParts, parse_scope};
use crate::files::{open, read_identity, with_suffix};
use crate::ledger::{
    Attempt, Entry, LedgerError, ScopeCap, amount, check_group_kind, check_ledger,
    check_single_scope, column_optional, column_text, group_binding, has_table, number,
    read_binding, read_scope, settle_scope, valid_balance,
};
use crate::text::{is_blank, is_hex32, valid_request_id};
use gw_types::Units;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

type Result<T> = std::result::Result<T, LedgerError>;
const PAGE: usize = 100;

/// Who verified the charge, and how. Age, a timeout or missing usage are not evidence.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Evidence {
    /// A positive charge from the provider's records.
    ExactSpend,
    /// Proof that nothing was spent. Zero only.
    ConfirmedNonSpend,
}

/// An operator's statement about one attempt. Building it checks only that the parts fit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settlement(i128);
impl Settlement {
    /// `reference` names the operator's own record. It is checked and not stored.
    pub fn new(actual: Units, evidence: Evidence, reference: &str) -> Result<Self> {
        let expected =
            if actual == Units(0) { Evidence::ConfirmedNonSpend } else { Evidence::ExactSpend };
        if evidence != expected || is_blank(reference) {
            return Err(LedgerError::Invalid("The evidence does not fit the amount"));
        }
        Ok(Self(amount(actual)?))
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Pending {
    pub attempt: String,
    pub estimate: Units,
}
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct PendingPage {
    pub records: Vec<Pending>,
    /// Groups on this page whose records disagree. They need a person.
    pub conflicts: usize,
    /// Pass it back for the next page.
    pub cursor: Option<String>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct AttemptReport {
    pub scopes: usize,
    /// Scopes that still hold the estimate. Zero means settled.
    pub pending: usize,
    pub provider_request: Option<(String, String)>,
    /// A stored response or batch owns the attempt. Settle it there.
    pub operation_owned: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScopeReport {
    pub pending: usize,
    pub held: Units,
}

/// One scope of an attempt, as the ledger records it.
pub struct ScopeState {
    pub scope: ScopeCap,
    pub remaining: i128,
    /// None while the estimate is held.
    pub actual: Option<Units>,
    entry: Entry,
}

/// Everything the ledger knows about one attempt of the standalone policy.
pub struct AttemptStates {
    pub scopes: Vec<ScopeState>,
    pub operation_owned: bool,
}

/// Recover an attempt's client and team periods, and check that they agree.
/// Call it inside a transaction, after [`check_ledger`].
pub fn attempt_states(db: &Connection, attempt: &str, estimate: Units) -> Result<AttemptStates> {
    states(db, &Attempt::new(attempt, estimate)?)
}

/// Settle every scope of an attempt inside the caller's `BEGIN IMMEDIATE` transaction.
pub fn settle_states(
    db: &Connection,
    attempt: &str,
    estimate: Units,
    states: &AttemptStates,
    actual: Units,
) -> Result<()> {
    settle(db, &Attempt::new(attempt, estimate)?, states, amount(actual)?)
}

fn settle(
    db: &Connection,
    attempt: &Attempt<'_>,
    states: &AttemptStates,
    actual: i128,
) -> Result<()> {
    for state in &states.scopes {
        settle_scope(db, &state.scope.scope, attempt, actual, state.remaining, Some(&state.entry))?;
    }
    Ok(())
}

fn states(db: &Connection, attempt: &Attempt<'_>) -> Result<AttemptStates> {
    let (bound_estimate, binding) = read_binding(db, attempt.id)?.ok_or(LedgerError::Conflict)?;
    let estimate = attempt.estimate.to_string();
    let mut query = db.prepare_cached(
        "SELECT a.scope, s.cap, s.balance, a.estimate, a.actual \
         FROM budget_attempts AS a LEFT JOIN budget_scopes AS s USING (scope) \
         WHERE a.attempt = ? LIMIT 5",
    )?;
    let mut rows = query.query([attempt.id])?;
    let mut found = Vec::new();
    while let Some(row) = rows.next()? {
        // A blob where text belongs is one bad record, not a broken ledger.
        let invalid = |_| LedgerError::Invalid("Invalid budget balance");
        let conflict = |_| LedgerError::Conflict;
        found.push((
            column_text(row, 0)?.to_owned(),
            column_optional(row, 1).map_err(invalid),
            column_optional(row, 2).map_err(invalid),
            column_text(row, 3).map_err(conflict)?.to_owned(),
            column_optional(row, 4).map_err(conflict)?,
        ));
    }
    let names = || found.iter().map(|row| row.0.as_str());
    let owned = binding == group_binding(names(), true);
    if !(1..=4).contains(&found.len())
        || bound_estimate != estimate
        || (!owned && binding != group_binding(names(), false))
    {
        return Err(LedgerError::Conflict);
    }
    check_group_kind(db, attempt.id, owned)?;

    let mut seen: Vec<ScopeParts> = Vec::new();
    let mut scopes = Vec::new();
    for (scope, cap, balance, held, actual) in found {
        let parts = parse_scope(&scope).ok_or(LedgerError::Conflict)?;
        let clash = seen.iter().any(|other| {
            let same_owner = other.namespace == parts.namespace;
            let same_period = other.period == parts.period;
            (same_owner && (other.owner != parts.owner || same_period))
                || (same_period && other.label != parts.label)
        });
        if clash || held != estimate {
            return Err(LedgerError::Conflict);
        }
        seen.push(parts);
        let amount_of = |text: &str| {
            let value = u128::try_from(number(text)?);
            value.map(Units).map_err(|_| LedgerError::Invalid("Invalid budget amount"))
        };
        let settled = match &actual {
            Some(text) => {
                let value = amount_of(text)?;
                if value.0.to_string() != *text {
                    return Err(LedgerError::Conflict);
                }
                Some(value)
            }
            None => None,
        };
        let (Some(cap), Some(balance)) = (cap?, balance?) else { return Err(LedgerError::Corrupt) };
        let limit = amount_of(&cap)?;
        scopes.push(ScopeState {
            remaining: valid_balance(amount(limit)?, &cap, &balance)?,
            scope: ScopeCap { scope, cap: limit },
            actual: settled,
            entry: Entry { estimate: held, actual },
        });
    }
    let label = |period| seen.iter().find(|p| p.period == period).map(|p| p.label.as_str());
    if let (Some(day), Some(month)) = (label(Period::Day), label(Period::Month))
        && day.get(..7) != Some(month)
    {
        return Err(LedgerError::Conflict);
    }
    Ok(AttemptStates { scopes, operation_owned: owned })
}

fn validated(db: &Connection, attempt: &Attempt<'_>) -> Result<(AttemptStates, Option<Units>)> {
    let states = states(db, attempt)?;
    let mut settled = states.scopes.iter().filter_map(|s| s.actual);
    let first = settled.next();
    if settled.any(|other| Some(other) != first) {
        return Err(LedgerError::Conflict);
    }
    drop(settled);
    Ok((states, first))
}

/// A ledger from before identities has neither the marker nor the table.
fn check_recorded_ledger(db: &Connection, path: &Path) -> Result<()> {
    match read_identity(&with_suffix(path, ".ledger-id")) {
        Ok(id) => check_ledger(db, &id),
        Err(LedgerError::Io(e)) if e.kind() == ErrorKind::NotFound => {
            if has_table(db, "budget_ledger")? {
                return Err(LedgerError::Invalid("Missing budget ledger identity"));
            }
            Ok(())
        }
        Err(e) => Err(e),
    }
}

fn transact<T>(
    path: &Path,
    write: bool,
    run: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    if !path.is_absolute() {
        return Err(LedgerError::Invalid("Expected an absolute local database path"));
    }
    let mut db = open(path, write, Duration::from_secs(5))?;
    let tx = db.transaction_with_behavior(if write {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    })?;
    check_recorded_ledger(&tx, path)?;
    let result = run(&tx)?;
    tx.commit()?;
    Ok(result)
}

/// Ordinary attempts that still hold money, 100 groups at a time. Start with an empty cursor.
pub fn pending(path: &Path, cursor: &str) -> Result<PendingPage> {
    if !cursor.is_empty() && !is_hex32(cursor) {
        return Err(LedgerError::Invalid("Invalid cursor"));
    }
    transact(path, false, |db| {
        let mut query = db.prepare(
            "SELECT g.attempt, g.estimate FROM budget_groups AS g
             WHERE g.attempt > ? AND substr(g.scopes, 1, 1) = '['
               AND EXISTS (SELECT 1 FROM budget_attempts AS a
                           WHERE a.attempt = g.attempt AND a.actual IS NULL)
             ORDER BY g.attempt LIMIT ?",
        )?;
        let mut rows = query.query(params![cursor, PAGE as i64 + 1])?;
        let mut page = PendingPage::default();
        let mut last = String::new();
        let mut seen = 0;
        while let Some(row) = rows.next()? {
            if seen == PAGE {
                page.cursor = Some(last);
                break;
            }
            seen += 1;
            let attempt = column_text(row, 0)?;
            if !is_hex32(attempt) {
                return Err(LedgerError::Conflict);
            }
            let record = column_text(row, 1).and_then(number).and_then(|estimate| {
                let estimate = u128::try_from(estimate).map(Units);
                let estimate = estimate.map_err(|_| LedgerError::Invalid("Invalid estimate"))?;
                let (states, _) = validated(db, &Attempt::new(attempt, estimate)?)?;
                if states.operation_owned { Err(LedgerError::Conflict) } else { Ok(estimate) }
            });
            match record {
                Ok(estimate) => {
                    page.records.push(Pending { attempt: attempt.to_owned(), estimate });
                }
                Err(LedgerError::Conflict | LedgerError::Invalid(_) | LedgerError::Overflow) => {
                    page.conflicts += 1;
                }
                Err(e) => return Err(e),
            }
            last = attempt.to_owned();
        }
        Ok(page)
    })
}

/// Look at one attempt without changing it.
pub fn inspect(path: &Path, attempt: &str, estimate: Units) -> Result<AttemptReport> {
    policy(path, attempt, estimate, None)
}

/// Settle one attempt in all its scopes. Repeating the same settlement succeeds.
pub fn apply(
    path: &Path,
    attempt: &str,
    estimate: Units,
    settlement: Settlement,
) -> Result<AttemptReport> {
    policy(path, attempt, estimate, Some(settlement))
}

fn policy(
    path: &Path,
    attempt: &str,
    estimate: Units,
    settlement: Option<Settlement>,
) -> Result<AttemptReport> {
    transact(path, settlement.is_some(), |db| {
        let attempt = Attempt::new(attempt, estimate)?;
        let (states, settled) = validated(db, &attempt)?;
        let owned = states.operation_owned;
        let mut pending = states.scopes.iter().filter(|s| s.actual.is_none()).count();
        if owned && (settlement.is_some() || (pending > 0 && settled.is_some())) {
            return Err(LedgerError::Conflict);
        }
        if let Some(Settlement(actual)) = settlement {
            // A scope settled with another amount makes this a conflict.
            settle(db, &attempt, &states, actual)?;
            pending = 0;
        }
        Ok(AttemptReport {
            scopes: states.scopes.len(),
            pending,
            provider_request: if pending > 0 { request_info(db, attempt.id) } else { None },
            operation_owned: owned,
        })
    })
}

/// The provider's request ID, unless it is missing, malformed or shared by two attempts.
fn request_info(db: &Connection, attempt: &str) -> Option<(String, String)> {
    let mut query =
        db.prepare("SELECT provider, request_id FROM budget_requests WHERE attempt = ?").ok()?;
    let (provider, id): (String, String) =
        query.query_row([attempt], |row| Ok((row.get(0)?, row.get(1)?))).ok()?;
    let shared = db
        .prepare(
            "SELECT 1 FROM budget_requests WHERE provider = ? AND request_id = ? \
             AND attempt != ? LIMIT 1",
        )
        .ok()?
        .exists([provider.as_str(), id.as_str(), attempt])
        .ok()?;
    (!shared && valid_request_id(&provider, &id)).then_some((provider, id))
}

/// Pending holds of one scope, for ledgers older than groups.
pub fn inspect_scope(path: &Path, scope: &ScopeCap) -> Result<ScopeReport> {
    in_scope(path, scope, |db| {
        let mut query =
            db.prepare("SELECT estimate FROM budget_attempts WHERE scope = ? AND actual IS NULL")?;
        let mut rows = query.query([&scope.scope])?;
        let (mut pending, mut held) = (0, 0i128);
        while let Some(row) = rows.next()? {
            pending += 1;
            held = held.checked_add(number(column_text(row, 0)?)?).ok_or(LedgerError::Overflow)?;
        }
        let held = u128::try_from(held).map(Units);
        Ok(ScopeReport { pending, held: held.map_err(|_| LedgerError::Invalid("Invalid hold"))? })
    })
}

/// True while this exact reservation is pending in the scope.
pub fn inspect_scope_attempt(
    path: &Path,
    scope: &ScopeCap,
    attempt: &str,
    estimate: Units,
) -> Result<bool> {
    let attempt = Attempt::new(attempt, estimate)?;
    in_scope(path, scope, |db| {
        let mut query = db.prepare(
            "SELECT actual IS NULL FROM budget_attempts \
             WHERE scope = ? AND attempt = ? AND estimate = ?",
        )?;
        let mut rows = query.query([&scope.scope, attempt.id, &attempt.estimate.to_string()])?;
        match rows.next()? {
            Some(row) => Ok(row.get(0)?),
            None => Err(LedgerError::Invalid("Unknown reservation")),
        }
    })
}

/// Settle a reservation that never belonged to a group.
pub fn apply_scope(
    path: &Path,
    scope: &ScopeCap,
    attempt: &str,
    estimate: Units,
    settlement: Settlement,
) -> Result<()> {
    let attempt = Attempt::new(attempt, estimate)?;
    if is_blank(&scope.scope) {
        return Err(LedgerError::Invalid("Expected a nonempty budget scope"));
    }
    transact(path, true, |db| {
        check_single_scope(db, &scope.scope, attempt.id)?;
        let (balance, entry) = read_scope(db, scope, &attempt, false)?;
        settle_scope(db, &scope.scope, &attempt, settlement.0, balance, entry.as_ref())
    })
}

fn in_scope<T>(
    path: &Path,
    scope: &ScopeCap,
    run: impl FnOnce(&Transaction<'_>) -> Result<T>,
) -> Result<T> {
    if is_blank(&scope.scope) {
        return Err(LedgerError::Invalid("Expected a nonempty budget scope"));
    }
    transact(path, false, |db| {
        let mut query = db.prepare("SELECT cap, balance FROM budget_scopes WHERE scope = ?")?;
        let mut rows = query.query([&scope.scope])?;
        let row = rows.next()?.ok_or(LedgerError::Invalid("Unknown budget scope"))?;
        valid_balance(amount(scope.cap)?, column_text(row, 0)?, column_text(row, 1)?)?;
        run(db)
    })
}
