//! `tests/budget_model.py` in Rust: the calendar budget script on plain maps, with a trace that
//! the Python original can replay.

use super::{Hooks, Point};
use gw_types::*;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

pub const DAY: i64 = 86_400;

/// How a store fails.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Trouble {
    None,
    /// The command never arrives.
    Down,
    /// The command runs, and its reply is lost.
    ReplyLost,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub estimate: u128,
    pub actual: Option<u128>,
    /// `DAY:client:ID` and so on, with their caps.
    pub scopes: Vec<(String, u128)>,
    pub note: Option<String>,
    /// Its gateway said that it won't settle this.
    pub left: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Sum {
    pub cap: u128,
    pub used: u128,
    pub held: u128,
}

#[derive(Default)]
pub struct Tables {
    pub attempts: BTreeMap<String, Entry>,
    pub scopes: BTreeMap<String, Sum>,
    /// `(time, operation, attempt, estimate, actual, scopes, answer)` of every command that ran.
    pub trace: Vec<serde_json::Value>,
}

#[derive(Clone)]
pub struct Model {
    pub tables: Arc<Mutex<Tables>>,
    pub base: Arc<AtomicI64>,
    /// Virtual time moves the clock.
    start: tokio::time::Instant,
    /// Reservations that the gateway heard about.
    pub confirmed: Arc<AtomicU64>,
    /// Those whose first try was lost. Later tries only make sure that they hold nothing.
    pub lost: Arc<Mutex<BTreeSet<String>>>,
    pub trouble: Arc<Mutex<Trouble>>,
    /// Fail only settlements.
    pub settle_fails: Arc<AtomicBool>,
    pub settle_refuses: Arc<AtomicBool>,
    /// Trouble and delay of settlements alone.
    settling: Arc<Mutex<(Trouble, std::time::Duration)>>,
    pub hooks: Hooks,
    next: Arc<AtomicU64>,
}

/// `YYYY-MM-DD` of a Unix time.
pub fn date(seconds: i64) -> String {
    let days = seconds.div_euclid(DAY) + 719_468;
    let era = days.div_euclid(146_097);
    let doe = days.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (day, month) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    format!("{:04}-{month:02}-{day:02}", yoe + era * 400 + i64::from(month <= 2))
}

impl Model {
    pub fn new(now: i64, hooks: Hooks) -> Self {
        Self {
            tables: Arc::default(),
            base: Arc::new(AtomicI64::new(now)),
            start: tokio::time::Instant::now(),
            confirmed: Arc::default(),
            lost: Arc::default(),
            trouble: Arc::new(Mutex::new(Trouble::None)),
            settle_fails: Arc::default(),
            settle_refuses: Arc::default(),
            settling: Arc::new(Mutex::new((Trouble::None, std::time::Duration::ZERO))),
            hooks,
            next: Arc::default(),
        }
    }

    pub fn settle_trouble(&self, trouble: Trouble) {
        self.settling.lock().unwrap().0 = trouble;
    }

    pub fn settle_delay(&self, delay: std::time::Duration) {
        self.settling.lock().unwrap().1 = delay;
    }

    pub fn now(&self) -> i64 {
        self.base.load(SeqCst) + self.start.elapsed().as_secs() as i64
    }

    fn run(&self, op: &str, hold: &Hold, actual: Option<u128>) -> Result<bool, StoreError> {
        let mut trouble = *self.trouble.lock().unwrap();
        if op == "settle" {
            if trouble == Trouble::None {
                trouble = self.settling.lock().unwrap().0;
            }
            if self.settle_refuses.load(SeqCst) {
                return Err(StoreError::Conflict);
            }
            if self.settle_fails.load(SeqCst) {
                return Err(StoreError::Unavailable);
            }
        }
        if op == "reserve" && trouble != Trouble::None {
            self.lost.lock().unwrap().insert(hold.attempt.0.clone());
        }
        if trouble == Trouble::Down {
            return Err(StoreError::Unavailable);
        }
        let mut tables = self.tables.lock().unwrap();
        let now = self.now();
        let day = hold.attempt.0[..10].to_owned();
        let estimate = hold.estimate.0;
        let mut scopes = Vec::new();
        for cap in hold.caps.iter() {
            for (period, limit) in [(&day[..], cap.daily), (&day[..7], cap.monthly)] {
                if let Some(limit) = limit {
                    scopes.push((format!("{period}:{}", cap.scope), limit.0));
                }
            }
        }
        let answer = tables.step(op, &hold.attempt.0, estimate, actual, &scopes, now);
        tables.trace.push(serde_json::json!([
            now,
            op,
            hold.attempt.0,
            estimate.to_string(),
            actual.map(|n| n.to_string()),
            scopes.iter().map(|(name, cap)| (name, cap.to_string())).collect::<Vec<_>>(),
            answer
        ]));
        if trouble == Trouble::ReplyLost {
            return Err(StoreError::Unavailable);
        }
        match answer {
            "fresh" | "settled" => {
                let first = op == "reserve" && !self.lost.lock().unwrap().contains(&hold.attempt.0);
                self.confirmed.fetch_add(u64::from(first), SeqCst);
                Ok(true)
            }
            "replay" => Ok(false),
            "exceeded" => Err(StoreError::Exceeded(tables.shortage(estimate, &scopes))),
            "conflict" => Err(StoreError::Conflict),
            "missing" => Err(StoreError::Missing),
            _ => Err(StoreError::Unavailable),
        }
    }

    /// (estimate, actual) in the order of admission.
    pub fn rows(&self) -> Vec<(u128, Option<u128>)> {
        let tables = self.tables.lock().unwrap();
        let mut rows: Vec<_> = tables.attempts.iter().collect();
        rows.sort_by_key(|(id, _)| id[11..].to_owned());
        rows.into_iter().map(|(_, e)| (e.estimate, e.actual)).collect()
    }
}

impl Tables {
    /// The reference for every store: each scope by itself, then the most final reason.
    fn shortage(&self, estimate: u128, scopes: &[(String, u128)]) -> Shortage {
        let client = |s: &(String, u128)| s.0.contains(":client:") && scopes.contains(s);
        let mut worst: Option<Shortage> = None;
        for (name, cap) in scopes {
            let sum = self.scopes.get(name).copied().unwrap_or_default();
            if estimate + sum.held + sum.used <= *cap {
                continue;
            }
            let (mut lost, mut own) = (0, 0);
            for entry in self.attempts.values().filter(|entry| entry.actual.is_none()) {
                if entry.scopes.iter().any(|(scope, _)| scope == name) {
                    lost += if entry.left { entry.estimate } else { 0 };
                    own += if !entry.left && entry.scopes.iter().any(client) {
                        entry.estimate
                    } else {
                        0
                    };
                }
            }
            let enough = estimate + sum.held + sum.used <= cap + own;
            let why = Shortage::of(Units(estimate), Units(*cap), sum.used + lost, enough);
            worst = Some(worst.map_or(why, |worst| worst.worst(why)));
        }
        worst.unwrap()
    }

    fn step(
        &mut self,
        op: &str,
        attempt: &str,
        estimate: u128,
        actual: Option<u128>,
        scopes: &[(String, u128)],
        now: i64,
    ) -> &'static str {
        let sums: Vec<Sum> = scopes
            .iter()
            .map(|(name, cap)| {
                self.scopes.get(name).copied().unwrap_or(Sum { cap: *cap, ..Sum::default() })
            })
            .collect();
        if sums.iter().zip(scopes).any(|(sum, (_, cap))| sum.cap != *cap) {
            return "unavailable";
        }
        if let Some(entry) = self.attempts.get(attempt) {
            if entry.estimate != estimate || entry.scopes != scopes {
                return "conflict";
            }
            match (op, entry.actual) {
                ("reserve", _) => return "replay",
                (_, Some(prior)) if Some(prior) == actual => return "settled",
                (_, Some(_)) => return "conflict",
                _ => {}
            }
        } else {
            if op != "reserve" {
                return "missing";
            }
            // The month's table only takes attempts of the current month.
            if date(now)[..7] != attempt[..7] {
                return "unavailable";
            }
            let full = |sum: &Sum| estimate + sum.held + sum.used > sum.cap;
            if sums.iter().any(full) {
                return "exceeded";
            }
        }
        for ((name, _), mut sum) in scopes.iter().zip(sums) {
            if op == "reserve" {
                sum.held += estimate;
            } else {
                sum.held -= estimate;
                sum.used += actual.unwrap();
            }
            self.scopes.insert(name.clone(), sum);
        }
        let entry = Entry { estimate, actual, scopes: scopes.to_vec(), note: None, left: false };
        self.attempts.insert(attempt.to_owned(), entry);
        if op == "reserve" { "fresh" } else { "settled" }
    }
}

impl BudgetStore for Model {
    fn new_attempt(&self) -> AttemptId {
        let day = date(self.now());
        AttemptId(format!("{day}:{:032x}", self.next.fetch_add(1, SeqCst)))
    }
    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            self.hooks.at(Point::Reserve).await;
            self.run("reserve", hold, None)
        })
    }
    fn settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.hooks.at(Point::Settle).await;
            let delay = self.settling.lock().unwrap().1;
            tokio::time::sleep(delay).await;
            self.run("settle", hold, Some(actual.0)).map(drop)
        })
    }
    fn note_request<'a>(
        &'a self,
        hold: &'a Hold,
        provider: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut tables = self.tables.lock().unwrap();
            if let Some(entry) = tables.attempts.get_mut(&hold.attempt.0) {
                entry.note = Some(format!("{provider}:{id}"));
            }
        })
    }
    fn leave_pending<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if let Some(entry) = self.tables.lock().unwrap().attempts.get_mut(&hold.attempt.0) {
                entry.left = true;
            }
            Ok(())
        })
    }
    fn balances<'a>(
        &'a self,
        caps: &'a [Cap],
    ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>> {
        let today = date(self.now());
        let tables = self.tables.lock().unwrap();
        let mut all = Vec::new();
        for cap in caps {
            for (period, start, limit) in
                [("day", &today[..], cap.daily), ("month", &today[..7], cap.monthly)]
            {
                let Some(limit) = limit else { continue };
                let name = format!("{start}:{}", cap.scope);
                let sum = tables.scopes.get(&name).copied().unwrap_or_default();
                let remaining = limit.0 as i128 - (sum.used + sum.held) as i128;
                let (committed, pending) = (Units(sum.used), Units(sum.held));
                all.push((period, Balance { cap: limit, committed, pending, remaining }));
            }
        }
        Box::pin(std::future::ready(Ok(all)))
    }
    fn close(&self, _: std::time::Duration) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}

pub fn caps(client: &str, daily: u64) -> Arc<[Cap]> {
    let scope = format!("client:{client}");
    Arc::new([Cap { scope, daily: Some(Units(daily.into())), monthly: None }])
}
