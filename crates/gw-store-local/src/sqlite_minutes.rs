//! Rolling minutes in one SQLite file. Port of `sqlite_rate_limit.py`. Python and native
//! may use the file at the same time.
//!
//! A row with no deadline is a hold. After a crash, holds stay until an operator removes
//! them, as in Python.

use crate::Report;
use crate::database::{Database, Fault, UNAVAILABLE, hex, random};
use crate::limits::{ByModel, Member, MinuteLimits, error, members};
use crate::memory::Verdict;
use crate::worker::Worker;
use gw_types::{
    Bounds, BoxFuture, Clock, ConfigError, MinuteAnswer, MinuteReceipt, MinuteStore, StoreError,
    Window,
};
use rusqlite::{Transaction, params};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const LOST: &str = "Cancelled minute hold could not be removed. Reconcile the pending row.";

/// Rolling minutes shared by every process that opens the same file.
pub struct SqliteMinutes {
    worker: Worker<State>,
    report: Report,
}

struct State {
    database: Database,
    windows: Windows,
    policy: String,
}

struct Windows {
    clock: Arc<dyn Clock>,
    members: HashMap<String, Member<Bounds>>,
    team_models: ByModel<Bounds>,
}

impl Windows {
    fn now(&self) -> Result<f64, Fault> {
        // SQLite stores NaN as NULL, which would be a hold that never ends.
        Some(self.clock.wall()).filter(|now| now.is_finite()).ok_or(UNAVAILABLE)
    }
}

struct Ask {
    id: String,
    client: String,
    alias: String,
    tokens: u64,
    pending: bool,
}

impl SqliteMinutes {
    /// Open or create the file and check that it holds the same limits. Blocks briefly.
    ///
    /// Call it last during startup, because it can create the file.
    pub fn open(
        path: &Path,
        limits: &MinuteLimits,
        clock: Arc<dyn Clock>,
        report: Report,
    ) -> Result<Self, ConfigError> {
        limits.validate()?;
        let none = |map: &Option<std::collections::BTreeMap<String, Bounds>>| {
            map.as_ref().is_none_or(|map| map.is_empty())
        };
        if !path.is_absolute() || (none(&limits.clients) && none(&limits.teams)) {
            return Err(error("Expected absolute database path and client IDs"));
        }
        let (members, team_models) = members(limits, |bounds| bounds);
        let mut state = State {
            database: Database::new(path, Duration::from_secs(2)),
            windows: Windows { clock, members, team_models },
            policy: limits.stored_text()?,
        };
        let failed = || {
            error(
                "Unable to open client_limits_db. Check file permissions and the saved minute \
                 limits.",
            )
        };
        state.start(limits.teams.is_some()).map_err(|_| failed())?;
        let worker = Worker::spawn("gw-minutes", state).map_err(|_| failed())?;
        Ok(Self { worker, report })
    }

    /// Charge at once, in one transaction. Use this when no budget has to agree first.
    pub async fn charge(
        &self,
        client: &str,
        alias: &str,
        tokens: u64,
    ) -> Result<MinuteAnswer, StoreError> {
        self.reserve(client, alias, tokens, false).await
    }

    /// Wait for every write queued so far. Call it once at shutdown.
    pub async fn drain(&self) {
        let _ = self.worker.run(|_| Ok(())).await;
    }

    async fn reserve(
        &self,
        client: &str,
        alias: &str,
        tokens: u64,
        pending: bool,
    ) -> Result<MinuteAnswer, StoreError> {
        let id = hex(&random::<16>()?);
        let ask = Ask {
            id: id.clone(),
            client: client.to_owned(),
            alias: alias.to_owned(),
            tokens,
            pending,
        };
        let report = self.report.clone();
        let undo = move |state: &mut State, answer: MinuteAnswer| {
            if matches!(answer, MinuteAnswer::Held { .. }) && state.remove(&id).is_err() {
                report(LOST);
            }
        };
        self.worker.acquire(move |state| state.reserve(&ask), undo).await
    }
}

impl MinuteStore for SqliteMinutes {
    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(self.reserve(client, alias, tokens, true))
    }

    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(SqliteMinutes::charge(self, client, alias, tokens))
    }

    /// A failed or abandoned commit also removes the row, because the call won't be sent.
    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        let id = receipt.0.clone();
        let undo_id = id.clone();
        let report = self.report.clone();
        let undo = move |state: &mut State| {
            if state.remove(&undo_id).is_err() {
                report(LOST);
            }
        };
        Box::pin(self.worker.confirm(move |state| state.commit(&id), undo))
    }

    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        let id = receipt.0.clone();
        self.worker.run(move |state| state.remove(&id))
    }

    fn settle<'a>(
        &'a self,
        receipt: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        let id = receipt.0.clone();
        self.worker.run(move |state| state.settle(&id, actual))
    }
}

impl State {
    fn start(&mut self, teams: bool) -> Result<(), StoreError> {
        let policy = &self.policy;
        self.database.transaction(true, |db| {
            let used = db.prepare("SELECT 1 FROM sqlite_master LIMIT 1")?.exists([])?;
            if !used {
                create(db, policy, teams)?;
            }
            same_policy(db, policy)
        })
    }

    /// Every call checks the saved limits again, so a replaced file is noticed.
    fn transaction<T>(
        &mut self,
        work: impl FnOnce(&Transaction<'_>, &Windows) -> Result<T, Fault>,
    ) -> Result<T, StoreError> {
        let Self { database, windows, policy } = self;
        database.transaction(false, |db| {
            same_policy(db, policy)?;
            work(db, windows)
        })
    }

    fn reserve(&mut self, ask: &Ask) -> Result<MinuteAnswer, StoreError> {
        if !self.windows.members.contains_key(&ask.client) {
            return Err(StoreError::Missing);
        }
        self.transaction(|db, all| {
            let member = all.members.get(&ask.client).ok_or(Fault(StoreError::Missing))?;
            let team = member.team.as_ref();
            let team_model =
                team.and_then(|(id, _)| all.team_models.get(id)?.get(&ask.alias)).copied();
            let now = all.now()?;
            db.prepare_cached("DELETE FROM minute_calls WHERE deadline <= ?")?.execute([now])?;
            let (sql, owner) = match team {
                Some((id, _)) => (
                    "SELECT client, model, tokens, deadline FROM minute_calls WHERE team=? ORDER BY deadline",
                    id,
                ),
                None => (
                    "SELECT client, model, tokens, deadline FROM minute_calls WHERE client=? ORDER BY deadline",
                    &ask.client,
                ),
            };
            // Rows that count for the team, team and model, client, client and model.
            let mut counted: [Vec<(Option<f64>, i128)>; 4] = Default::default();
            let mut statement = db.prepare_cached(sql)?;
            let mut rows = statement.query([owner])?;
            while let Some(row) = rows.next()? {
                let text = |index| {
                    row.get_ref(index)?.as_str().map_err(|_| UNAVAILABLE)
                };
                let entry = (row.get(3)?, stored_tokens(text(2)?).ok_or(UNAVAILABLE)?);
                let own = text(0)? == ask.client;
                let same_model = text(1)? == ask.alias;
                for (list, applies) in
                    counted.iter_mut().zip([true, same_model, own, own && same_model])
                {
                    if applies {
                        list.push(entry);
                    }
                }
            }
            let bounds = [
                team.map(|(_, bounds)| *bounds),
                team_model,
                member.client,
                member.models.get(&ask.alias).copied(),
            ];
            let mut windows = Vec::with_capacity(4);
            let mut verdict = Verdict::Accepted;
            for (rows, bounds) in counted.iter().zip(bounds) {
                if let Some(bounds) = bounds {
                    let (window, own) = check(rows, bounds, ask.tokens, now);
                    windows.push(window);
                    verdict = verdict.and(own);
                }
            }
            if let Verdict::Refused(retry_after) = verdict {
                return Ok(MinuteAnswer::Refused { retry_after, windows });
            }
            let deadline = (!ask.pending).then_some(now + 60.0);
            let tokens = ask.tokens.to_string();
            match team {
                Some((team, _)) => db
                    .prepare_cached("INSERT INTO minute_calls VALUES (?, ?, ?, ?, ?, ?)")?
                    .execute(params![ask.id, ask.client, ask.alias, tokens, deadline, team])?,
                None => db
                    .prepare_cached("INSERT INTO minute_calls VALUES (?, ?, ?, ?, ?)")?
                    .execute(params![ask.id, ask.client, ask.alias, tokens, deadline])?,
            };
            Ok(MinuteAnswer::Held { receipt: Some(MinuteReceipt(ask.id.clone())), windows })
        })
    }

    fn commit(&mut self, id: &str) -> Result<(), StoreError> {
        self.transaction(|db, all| {
            let end = all.now()? + 60.0;
            let changed = db
                .prepare_cached(
                    "UPDATE minute_calls SET deadline=? WHERE id=? AND deadline IS NULL",
                )?
                .execute(params![end, id])?;
            if changed == 1 { Ok(()) } else { Err(Fault(StoreError::Missing)) }
        })
    }

    fn remove(&mut self, id: &str) -> Result<(), StoreError> {
        self.transaction(|db, _| {
            db.prepare_cached("DELETE FROM minute_calls WHERE id=?")?.execute([id])?;
            Ok(())
        })
    }

    fn settle(&mut self, id: &str, actual: u64) -> Result<(), StoreError> {
        // The row may have expired already. Its minute is never started again.
        self.transaction(|db, _| {
            db.prepare_cached("UPDATE minute_calls SET tokens=? WHERE id=?")?
                .execute(params![actual.to_string(), id])?;
            Ok(())
        })
    }
}

fn create(db: &Transaction<'_>, policy: &str, teams: bool) -> Result<(), Fault> {
    // The text is Python's, spaces included, so both create the same schema.
    db.execute("CREATE TABLE minute_policy (policy TEXT NOT NULL)", [])?;
    db.execute("INSERT INTO minute_policy VALUES (?)", [policy])?;
    db.execute(
        "CREATE TABLE minute_calls (
                        id TEXT PRIMARY KEY, client TEXT NOT NULL, model TEXT NOT NULL,
                        tokens TEXT NOT NULL, deadline REAL
                    )",
        [],
    )?;
    db.execute("CREATE INDEX expiry ON minute_calls(deadline)", [])?;
    db.execute("CREATE INDEX windows ON minute_calls(client, deadline)", [])?;
    if teams {
        db.execute("ALTER TABLE minute_calls ADD COLUMN team TEXT NOT NULL", [])?;
        db.execute("CREATE INDEX team_windows ON minute_calls(team, deadline)", [])?;
    }
    Ok(())
}

fn same_policy(db: &Transaction<'_>, policy: &str) -> Result<(), Fault> {
    let mut statement = db.prepare_cached("SELECT policy FROM minute_policy LIMIT 2")?;
    let mut rows = statement.query([])?;
    let mut matching = 0;
    while let Some(row) = rows.next()? {
        if row.get_ref(0)?.as_str() != Ok(policy) {
            return Err(UNAVAILABLE);
        }
        matching += 1;
    }
    if matching == 1 { Ok(()) } else { Err(UNAVAILABLE) }
}

/// Python writes integers of any size. One beyond this range fills any window anyway.
fn stored_tokens(text: &str) -> Option<i128> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    const HUGE: i128 = 1 << 100;
    Some(text.parse().unwrap_or(HUGE).min(HUGE))
}

/// Rows are in deadline order, holds first.
fn check(rows: &[(Option<f64>, i128)], bounds: Bounds, tokens: u64, now: f64) -> (Window, Verdict) {
    let used = match bounds.tpm {
        Some(_) => rows.iter().map(|(_, charge)| charge).sum(),
        None => 0,
    };
    let window = Window {
        bounds,
        requests: rows.len() as u64,
        tokens: u64::try_from(used).unwrap_or(u64::MAX),
    };
    let mut slots = bounds.rpm.map_or(0, |rpm| rows.len() as i128 + 1 - i128::from(rpm));
    let mut excess = bounds.tpm.map_or(0, |tpm| used + i128::from(tokens) - i128::from(tpm));
    if slots <= 0 && excess <= 0 {
        return (window, Verdict::Accepted);
    }
    for (deadline, charge) in rows {
        let Some(deadline) = deadline else { continue };
        slots -= 1;
        excess -= charge;
        if slots <= 0 && excess <= 0 {
            return (window, Verdict::Refused(Some((deadline - now).ceil() as u64)));
        }
    }
    (window, Verdict::Refused(None))
}
