//! Tells running requests from holds that nobody will free, for the reason of a refusal.
//!
//! Nothing extra is stored. The ledger itself says which holds are open, and there are two ways
//! to know about each of them:
//! - This process knows its own. An open hold that it made and doesn't run any more has an
//!   unknown cost and waits for an operator.
//! - Others are judged by their age: after [`OLD`] nobody waits for them. The attempt ID holds
//!   the time, see [`Maker`]. Python's IDs don't, so theirs counts from the first look.
//!
//! Requests that fit never come here. A refusal that this process's own requests explain needs
//! no query either. Any other one reads the open holds of a scope, but at most once a second and
//! for at most a twentieth of the time, because the ledger is locked meanwhile. In between, the
//! last result stands. It errs towards "wait", since spent money doesn't come back.

use crate::ledger::{LedgerError, ScopeCap, amount, column_optional, column_text, number};
use gw_types::{Shortage, Units};
use rand::RngCore;
use rusqlite::Connection;
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Longer than nearly every request. A longer one in another process counts as spent.
const OLD: Duration = Duration::from_secs(600);
/// The shortest time between two looks at one scope, and the part of the time that looks take.
const PAUSE: Duration = Duration::from_secs(1);
const PART: u32 = 20;
/// When a scope that nobody asks about is forgotten, if there are many.
const FORGET: Duration = Duration::from_secs(3600);

fn unix_ms() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_millis()).unwrap_or(u64::MAX)
}

/// Makes the attempt IDs of one store: UUIDs of version 7, with a mark of this store in the
/// random part. For Python and for the ledger they are 32 hex digits like any other.
#[derive(Clone, Copy)]
pub(crate) struct Maker(u32);

const MARK: u32 = 0x3fff_ffff;

impl Maker {
    pub fn new() -> Self {
        Self(rand::rng().next_u32() & MARK)
    }

    pub fn attempt(self) -> String {
        self.attempt_at(unix_ms())
    }

    fn attempt_at(self, ms: u64) -> String {
        let mut rng = rand::rng();
        let time = u128::from(ms & 0xffff_ffff_ffff) << 80;
        let chance = u128::from(rng.next_u32() & 0xfff) << 64 | u128::from(rng.next_u32());
        let own = u128::from(self.0) << 32;
        format!("{:032x}", time | 0x7 << 76 | 0x2 << 62 | own | chance)
    }

    /// The time in an ID and whether this store made it. `None` for an ID of another kind.
    fn read(self, attempt: &str) -> Option<(u64, bool)> {
        if attempt.len() != 32 || !attempt.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let id = u128::from_str_radix(attempt, 16).ok()?;
        let version = id >> 76 & 0xf == 0x7 && id >> 62 & 0x3 == 0x2;
        let mark = (id >> 32) as u32 & MARK;
        version.then_some(((id >> 80) as u64, mark == self.0))
    }
}

struct Entry {
    estimate: i128,
    scopes: Vec<ScopeCap>,
    /// The commit failed, so the hold may not exist.
    doubtful: bool,
}

/// What the last query about a scope found.
struct Look {
    /// Spent, or held for nobody.
    gone: i128,
    /// It stands so long.
    until: Instant,
    /// Open holds without a time in their ID, and when they were first seen.
    seen: HashMap<String, Instant>,
}

/// The requests that this process runs, and what it learned about the others.
pub(crate) struct Running {
    maker: Maker,
    own: HashMap<String, Entry>,
    /// Changes of the open transaction: an attempt, and its entry if it ended.
    changes: Vec<(String, Option<Entry>)>,
    looks: HashMap<String, Look>,
}

impl Running {
    pub fn new(maker: Maker) -> Self {
        Self { maker, own: HashMap::new(), changes: Vec::new(), looks: HashMap::new() }
    }

    pub fn began(&mut self, attempt: &str, estimate: i128, scopes: Vec<ScopeCap>) {
        self.changes.push((attempt.to_owned(), None));
        self.own.insert(attempt.to_owned(), Entry { estimate, scopes, doubtful: false });
    }

    pub fn ended(&mut self, attempt: &str) {
        if let Some((attempt, entry)) = self.own.remove_entry(attempt) {
            self.changes.push((attempt, Some(entry)));
        }
    }

    /// The transaction was committed.
    pub fn keep(&mut self) {
        self.changes.clear();
    }

    /// The transaction failed, perhaps after its commit.
    pub fn undo(&mut self) {
        for (attempt, entry) in self.changes.drain(..).rev() {
            match entry {
                Some(entry) => {
                    self.own.insert(attempt, entry);
                }
                None => {
                    if let Some(entry) = self.own.get_mut(&attempt) {
                        entry.doubtful = true;
                    }
                }
            }
        }
        let now = Instant::now();
        self.looks.values_mut().for_each(|look| look.until = now);
    }

    /// Why `estimate` doesn't fit. `balances` belong to `scopes`.
    pub fn shortage(
        &mut self,
        db: &Connection,
        scopes: &[ScopeCap],
        estimate: i128,
        balances: &[i128],
    ) -> Result<Shortage, LedgerError> {
        let client = |s: &ScopeCap| s.scope.starts_with(CLIENT) && scopes.contains(s);
        let mut worst: Option<Shortage> = None;
        for (scope, balance) in scopes.iter().zip(balances) {
            if estimate <= *balance {
                continue;
            }
            let cap = amount(scope.cap)?;
            let (mut all, mut mine) = (0i128, 0i128);
            for entry in self.own.values().filter(|entry| !entry.doubtful) {
                if entry.scopes.iter().any(|s| s.scope == scope.scope) {
                    all = all.saturating_add(entry.estimate);
                    if entry.scopes.iter().any(client) {
                        mine = mine.saturating_add(entry.estimate);
                    }
                }
            }
            let spare = |running: i128| estimate <= balance.saturating_add(running);
            let gone =
                if estimate > cap || spare(all) { 0 } else { self.gone(db, scope, cap, *balance)? };
            let own = scope.scope.starts_with(CLIENT) || spare(mine);
            let units = |n: i128| Units(u128::try_from(n).unwrap_or(0));
            let gone = u128::try_from(gone).unwrap_or(0);
            let why = Shortage::of(units(estimate), scope.cap, gone, own);
            worst = Some(worst.map_or(why, |worst| worst.worst(why)));
        }
        Ok(worst.unwrap_or(Shortage::Spent))
    }

    /// What is spent in this scope, or held for nobody.
    fn gone(
        &mut self,
        db: &Connection,
        scope: &ScopeCap,
        cap: i128,
        balance: i128,
    ) -> Result<i128, LedgerError> {
        let start = Instant::now();
        let before = self.looks.get(&scope.scope);
        if let Some(look) = before.filter(|look| start < look.until) {
            return Ok(look.gone);
        }
        let mut seen = HashMap::new();
        let mut query = db.prepare_cached(
            "SELECT attempt, estimate, kind FROM budget_attempts WHERE scope = ? AND actual IS NULL",
        )?;
        let mut rows = query.query([&scope.scope])?;
        let mut running = 0i128;
        while let Some(row) = rows.next()? {
            let attempt = column_text(row, 0)?;
            let operation = column_optional(row, 2)?.as_deref() == Some("operation");
            let runs = self.runs(attempt, operation).unwrap_or_else(|| {
                let first = before.and_then(|look| look.seen.get(attempt)).copied();
                let first = first.unwrap_or(start);
                seen.insert(attempt.to_owned(), first);
                start.duration_since(first) < OLD
            });
            if runs {
                running = running.saturating_add(number(column_text(row, 1)?)?);
            }
        }
        let gone = cap.saturating_sub(balance).saturating_sub(running);
        let pause = PAUSE.max(start.elapsed() * PART);
        if self.looks.len() >= 4096 {
            self.looks.retain(|_, look| start < look.until + FORGET);
        }
        self.looks.insert(scope.scope.clone(), Look { gone, until: start + pause, seen });
        Ok(gone)
    }

    /// Whether an open hold belongs to a running request. `None` if its ID doesn't tell.
    fn runs(&self, attempt: &str, operation: bool) -> Option<bool> {
        if self.own.contains_key(attempt) {
            return Some(true);
        }
        let (ms, own) = self.maker.read(attempt)?;
        // This process doesn't follow stored responses and batches, so their age counts.
        let left = own && !operation;
        Some(!left && u128::from(unix_ms().saturating_sub(ms)) < OLD.as_millis())
    }
}

/// How the scopes of clients start. See `calendar::scope_name`.
const CLIENT: &str = r#"["calendar-v1","standalone-policy-client","#;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calendar::{CLIENT_NAMESPACE, Period, scope_name};

    #[test]
    fn ids_tell_their_maker_and_time() {
        let (maker, other) = (Maker(5), Maker(6));
        let id = maker.attempt_at(1_800_000_000_123);
        assert!(id.len() == 32 && &id[12..13] == "7" && "89ab".contains(&id[16..17]), "{id}");
        assert_eq!(maker.read(&id), Some((1_800_000_000_123, true)));
        assert_eq!(other.read(&id), Some((1_800_000_000_123, false)));
        assert_ne!(id, maker.attempt_at(1_800_000_000_123));
        for foreign in [&crate::text::uuid4_hex(), "", "x", &id[1..], &format!("+{}", &id[1..])] {
            assert_eq!(maker.read(foreign), None, "{foreign}");
        }
    }

    #[test]
    fn client_scopes_are_known_by_their_start() {
        assert!(scope_name(CLIENT_NAMESPACE, "x", Period::Day, "2027-01-01").starts_with(CLIENT));
    }

    #[test]
    fn a_failed_commit_changes_nothing() {
        let mut running = Running::new(Maker(1));
        running.began("a", 1, vec![]);
        running.keep();
        running.began("b", 1, vec![]);
        running.ended("a");
        running.ended("b");
        running.undo();
        assert!(!running.own["a"].doubtful && running.own["b"].doubtful);
        running.ended("a");
        running.keep();
        running.undo();
        assert_eq!(running.own.len(), 1);
    }

    /// Python's IDs have no time, so theirs starts with the first look. A day later nothing of
    /// yesterday counts, because its scopes have other names.
    #[test]
    fn holds_without_a_time_age_from_the_first_look() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE budget_attempts (scope TEXT, attempt TEXT, estimate TEXT, actual TEXT, kind TEXT);
             INSERT INTO budget_attempts VALUES ('monday', 'x', '60', NULL, 'group');
             INSERT INTO budget_attempts VALUES ('monday', 'y', '20', '20', 'group');",
        )
        .unwrap();
        let mut running = Running::new(Maker(1));
        let scope = |name: &str| [ScopeCap { scope: name.into(), cap: Units(100) }];
        let why = |running: &mut Running, day: &str, balance| {
            running.shortage(&db, &scope(day), 50, &[balance]).unwrap()
        };
        let busy = Shortage::Busy { own: false };
        assert_eq!(why(&mut running, "monday", 20), busy);
        let look = running.looks.get_mut("monday").unwrap();
        *look.seen.get_mut("x").unwrap() -= OLD;
        assert_eq!(why(&mut running, "monday", 20), busy, "the last look stands for a while");
        running.looks.get_mut("monday").unwrap().until = Instant::now();
        assert_eq!(why(&mut running, "monday", 20), Shortage::Spent);
        assert_eq!(why(&mut running, "tuesday", 40), Shortage::Spent);
        assert_eq!(running.looks["tuesday"].gone, 60);
    }
}
