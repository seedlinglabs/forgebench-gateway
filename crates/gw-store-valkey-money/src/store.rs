//! One [`BudgetStore`] for every client of a shared namespace.
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, Hasher, RandomState};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use tokio::time::Instant;

use crate::allowance::AllowanceBudget;
use crate::client::Transport;
use crate::ledger::{Attempt, CalendarBudget, Limits, MoneyError, RequestId, Snapshot};
use crate::running::{Running, WINDOW};
use crate::{Clock, Log, stderr_log, system_clock};
use gw_types::{AttemptId, Balance, BoxFuture, BudgetStore, Cap, Hold, StoreError, Units};

#[derive(Clone)]
pub struct Options {
    /// `valkey_budget_allowances` in the policy. Off by default.
    pub allowances: bool,
    pub clock: Clock,
    pub log: Log,
    /// How long a hold may stay without a gateway before it counts as spent. Shorter in tests.
    #[doc(hidden)]
    pub window: Duration,
}
impl Default for Options {
    fn default() -> Self {
        Self { allowances: false, clock: system_clock(), log: stderr_log(), window: WINDOW }
    }
}

struct Entry {
    exact: Arc<CalendarBudget>,
    allowance: Option<AllowanceBudget>,
}

struct Shared {
    transport: Arc<dyn Transport>,
    namespace: String,
    options: Options,
    /// One per distinct set of caps, which is one per client. Caps come from configuration.
    budgets: RwLock<HashMap<u64, Vec<Known>>>,
    /// Changes only under the write lock of `budgets`. No allowance opens after that.
    closed: AtomicBool,
    hasher: RandomState,
    running: Arc<Running>,
}

type Known = (Arc<[Cap]>, Arc<Entry>);

impl Shared {
    fn hash(&self, caps: &[Cap]) -> u64 {
        let mut state = self.hasher.build_hasher();
        for cap in caps {
            (&cap.scope, cap.daily.map(|n| n.0), cap.monthly.map(|n| n.0)).hash(&mut state);
        }
        state.finish()
    }
}

fn find<'a>(
    budgets: &'a HashMap<u64, Vec<Known>>,
    hash: u64,
    caps: &[Cap],
) -> Option<&'a Arc<Entry>> {
    budgets.get(&hash)?.iter().find(|(known, _)| **known == *caps).map(|(_, entry)| entry)
}

/// Two views of one store. `new` returns the exact one, for streams, speech and everything
/// else. [`ValkeyBudgets::buffered`] may admit from allowances. Settle with the view that
/// reserved.
#[derive(Clone)]
pub struct ValkeyBudgets {
    shared: Arc<Shared>,
    buffered: bool,
}

impl From<MoneyError> for StoreError {
    fn from(error: MoneyError) -> Self {
        match error {
            MoneyError::Exceeded(why) => Self::Exceeded(why),
            MoneyError::Conflict => Self::Conflict,
            MoneyError::Missing => Self::Missing,
            MoneyError::Overflow => Self::Overflow,
            MoneyError::Unavailable | MoneyError::Invalid(_) => Self::Unavailable,
            MoneyError::WrongDay(now) => Self::WrongDay(now),
        }
    }
}

fn amount(units: Units) -> Result<u64, StoreError> {
    u64::try_from(units.0).ok().filter(|n| *n <= crate::MAX).ok_or(StoreError::Overflow)
}

impl ValkeyBudgets {
    pub fn new(transport: Arc<dyn Transport>, namespace: &str, options: Options) -> Self {
        let running =
            Running::new(transport.clone(), namespace, options.clock.clone(), options.window);
        let shared = Shared {
            running,
            transport,
            namespace: namespace.into(),
            options,
            budgets: RwLock::default(),
            closed: AtomicBool::new(false),
            hasher: RandomState::new(),
        };
        Self { shared: Arc::new(shared), buffered: false }
    }

    /// For buffered text and embeddings only. The same as the exact view unless allowances are on.
    pub fn buffered(&self) -> Self {
        Self { shared: self.shared.clone(), buffered: true }
    }

    /// Build a client's budget at startup, so that invalid caps stop it then.
    pub fn prepare(&self, caps: &[Cap]) -> Result<(), MoneyError> {
        self.entry(caps).map(|_| ())
    }

    fn entry(&self, caps: &[Cap]) -> Result<Arc<Entry>, MoneyError> {
        let shared = &self.shared;
        let hash = shared.hash(caps);
        if let Some(entry) =
            find(&shared.budgets.read().unwrap_or_else(PoisonError::into_inner), hash, caps)
        {
            return Ok(entry.clone());
        }
        let mut limits = Limits::default();
        for cap in caps {
            for (period, limit) in
                [(&mut limits.daily, cap.daily), (&mut limits.monthly, cap.monthly)]
            {
                if let Some(limit) = limit {
                    // Anything too large is refused with the other checks.
                    period.push((cap.scope.clone(), u64::try_from(limit.0).unwrap_or(u64::MAX)));
                }
            }
        }
        let clock = shared.options.clock.clone();
        let exact = CalendarBudget::new(
            shared.transport.clone(),
            &shared.namespace,
            limits,
            clock.clone(),
        )?;
        let exact = Arc::new(exact.sharing(shared.running.clone()));
        let mut budgets = shared.budgets.write().unwrap_or_else(PoisonError::into_inner);
        // Another request may have been faster. Its allowances must stay the only ones.
        if let Some(entry) = find(&budgets, hash, caps) {
            return Ok(entry.clone());
        }
        let pooled = || AllowanceBudget::new(exact.clone(), clock, shared.options.log.clone());
        // Nobody would settle an allowance that a first request opens after `close`.
        let allowed = shared.options.allowances && !shared.closed.load(SeqCst);
        let entry = Arc::new(Entry { allowance: allowed.then(pooled), exact });
        budgets.entry(hash).or_default().push((caps.into(), entry.clone()));
        Ok(entry)
    }

    fn attempt(hold: &Hold) -> Result<Attempt, StoreError> {
        Ok(Attempt { id: hold.attempt.0.clone(), estimate: amount(hold.estimate)? })
    }

    /// Usage is unknown. The hold stays, and a request inside an allowance gets its own.
    pub async fn leave_pending(&self, hold: &Hold) -> Result<(), StoreError> {
        let (entry, attempt) = (self.entry(&hold.caps)?, Self::attempt(hold)?);
        if let Some(allowance) = &entry.allowance
            && self.buffered
            && allowance.holds(&attempt.id)
        {
            allowance.settle(&attempt, None).await?;
        }
        entry.exact.give_up(&attempt).await;
        Ok(())
    }
}

impl From<Snapshot> for Balance {
    fn from(s: Snapshot) -> Self {
        Self {
            cap: Units(s.limit.into()),
            committed: Units(s.committed.into()),
            pending: Units(s.held.into()),
            remaining: s.remaining().into(),
        }
    }
}

impl BudgetStore for ValkeyBudgets {
    fn new_attempt(&self) -> AttemptId {
        AttemptId(CalendarBudget::attempt_on(crate::UtcDay::at((self.shared.options.clock)()), ""))
    }

    fn new_attempt_at(&self, now: u64) -> AttemptId {
        AttemptId(CalendarBudget::attempt_on(crate::UtcDay::at(now as f64), ""))
    }

    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            let (entry, attempt) = (self.entry(&hold.caps)?, Self::attempt(hold)?);
            Ok(match entry.allowance.as_ref().filter(|_| self.buffered) {
                Some(allowance) => allowance.reserve(&attempt).await?,
                None => entry.exact.reserve(&attempt).await?,
            })
        })
    }

    fn settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            let (entry, attempt) = (self.entry(&hold.caps)?, Self::attempt(hold)?);
            let actual = Some(amount(actual)?);
            match entry.allowance.as_ref().filter(|_| self.buffered) {
                Some(allowance) => allowance.settle(&attempt, actual).await,
                None => entry.exact.settle(&attempt, actual).await,
            }
            .map_err(StoreError::from)
        })
    }

    fn leave_pending<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(ValkeyBudgets::leave_pending(self, hold))
    }

    fn note_request<'a>(
        &'a self,
        hold: &'a Hold,
        provider: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let (Ok(entry), Ok(attempt)) = (self.entry(&hold.caps), Self::attempt(hold)) else {
                return;
            };
            let Some(request) = RequestId::new(provider, id) else { return };
            let _ = match entry.allowance.as_ref().filter(|_| self.buffered) {
                Some(allowance) => allowance.correlate(&attempt, &request).await,
                None => entry.exact.correlate(&attempt, &request).await,
            };
        })
    }

    fn balances<'a>(
        &'a self,
        caps: &'a [Cap],
    ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>> {
        Box::pin(async move {
            let exact = &self.entry(caps)?.exact;
            let days = exact.limits().daily.len();
            let balances = exact.snapshots(exact.today()).await?;
            let period = |i| if i < days { "daily" } else { "monthly" };
            Ok(balances
                .into_iter()
                .enumerate()
                .map(|(i, balance)| (period(i), balance.into()))
                .collect())
        })
    }

    /// Both views share their allowances, so closing either closes both. The client stays open
    /// for the other stores that use it.
    fn close(&self, limit: Duration) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let now = Instant::now();
            let deadline = now.checked_add(limit).unwrap_or(now + Duration::from_secs(86400 * 365));
            let entries: Vec<_> = {
                let budgets = self.shared.budgets.write().unwrap_or_else(PoisonError::into_inner);
                self.shared.closed.store(true, SeqCst);
                budgets.values().flatten().map(|(_, entry)| entry.clone()).collect()
            };
            for entry in &entries {
                entry.allowance.iter().for_each(AllowanceBudget::begin_close);
            }
            for entry in &entries {
                if let Some(allowance) = &entry.allowance {
                    allowance.finish_close(deadline).await;
                }
            }
            self.shared.running.close();
        })
    }
}
