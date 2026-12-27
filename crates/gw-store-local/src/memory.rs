//! Rolling minutes in this process. Port of `rate_limit.py` and of the in-process half
//! of `standalone_minute_limits.py`.

use crate::limits::{ByModel, Member, MinuteLimits, members};
use gw_types::{
    Bounds, BoxFuture, Clock, ConfigError, MinuteAnswer, MinuteReceipt, MinuteStore, StoreError,
    Window,
};
use std::collections::{HashMap, VecDeque};
use std::future::ready;
use std::sync::Arc;

#[cfg(gw_loom)]
use loom::sync::{Mutex, MutexGuard};
#[cfg(not(gw_loom))]
use std::sync::{Mutex, MutexGuard};

/// Client, client and model, team, team and model.
const MOST_WINDOWS: usize = 4;

/// Whether a call fits all its windows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verdict {
    /// It fits.
    Accepted,
    /// It does not. Seconds until it can, or `None` if waiting may not help.
    Refused(Option<u64>),
}

impl Verdict {
    /// The longest wait of all refusals, or none if one of them is unknown.
    pub(crate) fn and(self, other: Self) -> Self {
        match (self, other) {
            (Self::Accepted, other) => other,
            (own, Self::Accepted) => own,
            (Self::Refused(a), Self::Refused(b)) => Self::Refused(a.zip(b).map(|(a, b)| a.max(b))),
        }
    }
}

#[derive(Debug, Default)]
struct Minute {
    /// Cumulative tokens and deadline of each charge, oldest first.
    entries: VecDeque<(u128, f64)>,
    /// Cumulative tokens of the charges already removed.
    expired: u128,
    /// Tokens in the window, holds included.
    tokens: u128,
    /// Holds without a deadline yet.
    pending: u64,
}

impl Minute {
    fn check(&mut self, bounds: Bounds, now: f64, tokens: u64) -> (Window, Verdict) {
        while let Some(&(total, deadline)) = self.entries.front()
            && deadline <= now
        {
            self.tokens = self.tokens.saturating_sub(total - self.expired);
            self.expired = total;
            self.entries.pop_front();
        }
        if self.entries.is_empty() {
            self.expired = 0;
        }
        let active = self.entries.len() as u64 + self.pending;
        let used = u64::try_from(self.tokens).unwrap_or(u64::MAX);
        (
            Window { bounds, requests: active, tokens: used },
            self.verdict(bounds, now, tokens, active),
        )
    }

    fn verdict(&self, bounds: Bounds, now: f64, tokens: u64, active: u64) -> Verdict {
        let full = bounds.rpm.is_some_and(|rpm| active >= rpm);
        let wanted = self.tokens + u128::from(tokens);
        let excess = bounds.tpm.map_or(0, |tpm| wanted.saturating_sub(u128::from(tpm)));
        if !full && excess == 0 {
            return Verdict::Accepted;
        }
        if bounds.tpm.is_some_and(|tpm| tokens > tpm) {
            return Verdict::Refused(None);
        }
        // One expiry frees a request. Tokens may need several. Holds have no deadline.
        let index = match excess {
            0 => 0,
            _ => self.entries.partition_point(|&(total, _)| total < self.expired + excess),
        };
        // The cast saturates, so a clock that went backwards gives zero.
        Verdict::Refused(self.entries.get(index).map(|&(_, end)| (end - now).ceil() as u64))
    }

    fn charge(&mut self, now: f64, tokens: u64) {
        let total = self.entries.back().map_or(self.expired, |&(total, _)| total);
        self.entries.push_back((total + u128::from(tokens), now + 60.0));
    }
}

#[derive(Debug)]
struct Limit {
    bounds: Bounds,
    minute: Mutex<Minute>,
}

impl Limit {
    fn tracks(&self, tokens: u64) -> bool {
        self.bounds.rpm.is_some() || (self.bounds.tpm.is_some() && tokens > 0)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // No code that can panic runs under these locks.
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Indexes into `MemoryMinutes::limits`, ascending and distinct. Locks are always taken
/// in this order, so two calls can't deadlock.
#[derive(Clone, Copy, Debug, Default)]
struct Chosen {
    indexes: [usize; MOST_WINDOWS],
    count: usize,
}

impl Chosen {
    fn of(windows: [Option<usize>; MOST_WINDOWS]) -> Self {
        let mut chosen = Self::default();
        for index in windows.into_iter().flatten() {
            chosen.indexes[chosen.count] = index;
            chosen.count += 1;
        }
        chosen.indexes[..chosen.count].sort_unstable();
        chosen
    }

    fn as_slice(&self) -> &[usize] {
        &self.indexes[..self.count]
    }
}

#[derive(Debug)]
enum Scope {
    App,
    Clients { members: HashMap<String, Member<usize>>, team_models: ByModel<usize> },
}

#[derive(Debug, Default)]
struct Receipts {
    next: u64,
    open: HashMap<u64, (Chosen, u64)>,
}

/// Rolling minutes that this process alone enforces.
pub struct MemoryMinutes {
    clock: Arc<dyn Clock>,
    limits: Vec<Limit>,
    scope: Scope,
    receipts: Mutex<Receipts>,
}

impl MemoryMinutes {
    /// One window for the whole app: `FORGEBENCH_GATEWAY_RPM` and `_TPM`.
    pub fn app(bounds: Bounds, clock: Arc<dyn Clock>) -> Result<Self, ConfigError> {
        if bounds.rpm == Some(0) || bounds.tpm == Some(0) {
            return Err(crate::limits::error("rpm and tpm must be positive integers"));
        }
        Ok(Self::build(vec![bounds], Scope::App, clock))
    }

    /// Windows per client and team.
    pub fn clients(limits: &MinuteLimits, clock: Arc<dyn Clock>) -> Result<Self, ConfigError> {
        limits.validate()?;
        let mut all = Vec::new();
        let (members, team_models) = members(limits, |bounds| {
            all.push(bounds);
            all.len() - 1
        });
        Ok(Self::build(all, Scope::Clients { members, team_models }, clock))
    }

    fn build(bounds: Vec<Bounds>, scope: Scope, clock: Arc<dyn Clock>) -> Self {
        let limits =
            bounds.into_iter().map(|bounds| Limit { bounds, minute: Mutex::default() }).collect();
        Self { clock, limits, scope, receipts: Mutex::default() }
    }

    /// `None` is Python's 403: this client has no minute limit.
    fn choose(&self, client: &str, alias: &str) -> Option<Chosen> {
        let Scope::Clients { members, team_models } = &self.scope else {
            return Some(Chosen::of([Some(0), None, None, None]));
        };
        let member = members.get(client)?;
        let team = member.team.as_ref();
        let team_model = team.and_then(|(id, _)| team_models.get(id)?.get(alias));
        Some(Chosen::of([
            member.client,
            member.models.get(alias).copied(),
            team.map(|(_, index)| *index),
            team_model.copied(),
        ]))
    }

    /// Check every window and, if all have room, record the call in all of them.
    fn enter(&self, chosen: &Chosen, tokens: u64, pending: bool) -> (Verdict, Vec<Window>) {
        let mut windows = Vec::with_capacity(chosen.count);
        let mut guards: [Option<MutexGuard<'_, Minute>>; MOST_WINDOWS] = [const { None }; 4];
        for (slot, &index) in guards.iter_mut().zip(chosen.as_slice()) {
            *slot = Some(lock(&self.limits[index].minute));
        }
        // Read the clock under the locks, so deadlines stay in order.
        let now = self.clock.mono().as_secs_f64();
        let mut verdict = Verdict::Accepted;
        for (guard, &index) in guards.iter_mut().flatten().zip(chosen.as_slice()) {
            let (window, own) = guard.check(self.limits[index].bounds, now, tokens);
            windows.push(window);
            verdict = verdict.and(own);
        }
        if verdict == Verdict::Accepted {
            for (guard, &index) in guards.iter_mut().flatten().zip(chosen.as_slice()) {
                if self.limits[index].tracks(tokens) {
                    guard.tokens += u128::from(tokens);
                    if pending {
                        guard.pending += 1;
                    } else {
                        guard.charge(now, tokens);
                    }
                }
            }
        }
        (verdict, windows)
    }

    /// Turn a hold into a charge whose minute starts now, or give it back.
    fn leave(&self, chosen: &Chosen, tokens: u64, commit: bool) {
        let mut guards: [Option<MutexGuard<'_, Minute>>; MOST_WINDOWS] = [const { None }; 4];
        for (slot, &index) in guards.iter_mut().zip(chosen.as_slice()) {
            *slot = Some(lock(&self.limits[index].minute));
        }
        let now = self.clock.mono().as_secs_f64();
        for (guard, &index) in guards.iter_mut().flatten().zip(chosen.as_slice()) {
            if self.limits[index].tracks(tokens) {
                guard.pending = guard.pending.saturating_sub(1);
                if commit {
                    guard.charge(now, tokens);
                } else {
                    guard.tokens = guard.tokens.saturating_sub(u128::from(tokens));
                }
            }
        }
    }

    /// Charge at once. Use this when no budget has to agree first.
    pub fn charge(
        &self,
        client: &str,
        alias: &str,
        tokens: u64,
    ) -> Result<MinuteAnswer, StoreError> {
        let chosen = self.choose(client, alias).ok_or(StoreError::Missing)?;
        let (verdict, windows) = self.enter(&chosen, tokens, false);
        Ok(match verdict {
            Verdict::Accepted => MinuteAnswer::Held { receipt: None, windows },
            Verdict::Refused(retry_after) => MinuteAnswer::Refused { retry_after, windows },
        })
    }

    /// Hold room until the returned guard is committed. Dropping it gives the room back.
    /// The guard is `None` if the call was refused.
    pub fn try_hold(
        &self,
        client: &str,
        alias: &str,
        tokens: u64,
    ) -> Result<(Verdict, Vec<Window>, Option<MemoryHold<'_>>), StoreError> {
        let chosen = self.choose(client, alias).ok_or(StoreError::Missing)?;
        let (verdict, windows) = self.enter(&chosen, tokens, true);
        // Built only when accepted: dropping one gives room back.
        let hold = (verdict == Verdict::Accepted).then(|| MemoryHold {
            store: self,
            chosen,
            tokens,
            open: true,
        });
        Ok((verdict, windows, hold))
    }

    fn close_receipt(&self, receipt: &MinuteReceipt, commit: bool) -> Result<(), StoreError> {
        let id: u64 = receipt.0.parse().map_err(|_| StoreError::Missing)?;
        let held = lock(&self.receipts).open.remove(&id);
        let (chosen, tokens) = held.ok_or(StoreError::Missing)?;
        self.leave(&chosen, tokens, commit);
        Ok(())
    }
}

/// Room held in every window of one call.
#[must_use = "dropping it gives the room back"]
pub struct MemoryHold<'a> {
    store: &'a MemoryMinutes,
    chosen: Chosen,
    tokens: u64,
    open: bool,
}

impl MemoryHold<'_> {
    /// The budget accepted the call. Its minute starts now.
    pub fn commit(mut self) {
        self.open = false;
        self.store.leave(&self.chosen, self.tokens, true);
    }

    /// Keep the hold past this borrow, under a name.
    fn into_receipt(mut self) -> MinuteReceipt {
        self.open = false;
        let mut receipts = lock(&self.store.receipts);
        let id = receipts.next;
        receipts.next += 1;
        receipts.open.insert(id, (self.chosen, self.tokens));
        MinuteReceipt(id.to_string())
    }
}

impl Drop for MemoryHold<'_> {
    fn drop(&mut self) {
        if self.open {
            self.store.leave(&self.chosen, self.tokens, false);
        }
    }
}

impl MinuteStore for MemoryMinutes {
    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(std::future::ready(MemoryMinutes::charge(self, client, alias, tokens)))
    }

    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        // Nothing here waits, so a dropped future has either not started or finished.
        Box::pin(async move {
            let (verdict, windows, hold) = self.try_hold(client, alias, tokens)?;
            let retry_after = match verdict {
                Verdict::Accepted => None,
                Verdict::Refused(retry_after) => retry_after,
            };
            Ok(match hold {
                Some(hold) => MinuteAnswer::Held { receipt: Some(hold.into_receipt()), windows },
                None => MinuteAnswer::Refused { retry_after, windows },
            })
        })
    }

    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(ready(self.close_receipt(receipt, true)))
    }

    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(ready(self.close_receipt(receipt, false)))
    }

    /// Does nothing. Python keeps the estimate in process-local windows.
    fn settle<'a>(
        &'a self,
        _receipt: &'a MinuteReceipt,
        _actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(ready(Ok(())))
    }
}
