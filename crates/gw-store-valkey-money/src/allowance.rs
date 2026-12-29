//! Admit buffered requests from a short-lived shared reservation, as `valkey_allowance.py` does.
//!
//! A process reserves an *allowance* in the shared ledger as an ordinary hold. While it is
//! open, buffered requests reserve and settle against it in memory. It closes within a second
//! and settles once with their total spend, so money admitted here is always already held in
//! Valkey under every limit.
//!
//! - Requests never wait for an allowance. Without a suitable one they reserve individually.
//! - A split ends an allowance early. One atomic step settles its known spend and gives every
//!   unresolved request a hold of its own. No limit can refuse it, because those estimates
//!   never exceed what is already held.
//! - An allowance splits as soon as its known spend and unresolved estimates exceed it, so an
//!   overrun reaches the ledger as fast as an individual settlement would. It also splits for
//!   unknown usage, at shutdown, and `GRACE` after closing.
//! - No allowance is used in the last `MARGIN` seconds of a UTC day. A split moves money that
//!   is already held, so it also works after midnight.
//! - After a crash the allowance stays pending. Its opaque ID starts with [`TAG`].
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::sync::watch;
use tokio::task::AbortHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout, timeout_at};

use crate::date::UtcDay;
use crate::ledger::{Attempt, CalendarBudget, MAX, MoneyError, RequestId};
use crate::{Clock, Level, Log};

/// Marks an allowance in the ledger. Operator tools look for it.
pub const TAG: &str = "a110ca7e";
const LIFE: f64 = 1.0; // Also the period over which demand is measured.
const RENEW: f64 = 0.7;
const GRACE: Duration = Duration::from_secs(5);
const MARGIN: f64 = 30.0;
const SHARE: i64 = 100; // Take at most 1/SHARE of the smallest remaining limit.
const BUSY: u128 = 4; // Fewer requests per LIFE would cost more round trips than they save.
const PAUSE: Duration = Duration::from_secs(1);
const RETRY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(5));
const PATIENCE: Duration = Duration::from_secs(4); // How long a caller waits for its own hold.
const LATECOMER: usize = 20; // Tries to mark an unused allowance that has not arrived yet.
const OPEN: usize = 1000; // Unresolved requests per allowance. Bounds the split script.

struct Allowance {
    hold: Attempt,
    label: String,
    until: Instant,
    /// Estimate minus known spend minus unresolved estimates. Negative after an overrun.
    free: i128,
    low: i128,
    spent: u64,
    count: usize,
    closed: bool,
    timer: Option<AbortHandle>,
    /// Once set, `spent` and the unresolved requests are fixed. Tells whether the split worked.
    split: Option<Outcome>,
}

type Outcome = watch::Receiver<Option<bool>>;

struct State {
    current: Option<u64>,
    next: u64,
    allowances: HashMap<u64, Allowance>,
    /// Requests admitted from an allowance: its key and their estimate.
    local: HashMap<String, (u64, u64)>,
    filling: bool,
    failing: bool,
    paused: Instant,
    asked: u128,
    calls: u128,
    rate: u128,
    call_rate: u128,
    since: Instant,
}

struct Pool {
    exact: Arc<CalendarBudget>,
    clock: Clock,
    log: Log,
    state: Mutex<State>,
    /// Background tasks still running.
    tasks: watch::Sender<usize>,
    closing: watch::Sender<bool>,
    stopped: watch::Sender<bool>,
}

/// Wraps one client's budget. Use it only for buffered requests.
pub struct AllowanceBudget(Arc<Pool>);

/// Runs unless disarmed. It reports work that was cut off.
struct OnDrop<F: FnOnce()>(Option<F>);
impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(run) = self.0.take() {
            run();
        }
    }
}

async fn worked(mut outcome: Outcome) -> bool {
    outcome.wait_for(Option::is_some).await.is_ok_and(|outcome| *outcome == Some(true))
}

impl AllowanceBudget {
    pub fn new(exact: Arc<CalendarBudget>, clock: Clock, log: Log) -> Self {
        // `reserve` starts the first period, so this needs no runtime yet.
        let now = Instant::now();
        let state = State {
            current: None,
            next: 0,
            allowances: HashMap::new(),
            local: HashMap::new(),
            filling: false,
            failing: false,
            paused: now,
            asked: 0,
            calls: 0,
            rate: 0,
            call_rate: 0,
            since: now,
        };
        Self(Arc::new(Pool {
            exact,
            clock,
            log,
            state: Mutex::new(state),
            tasks: watch::channel(0).0,
            closing: watch::channel(false).0,
            stopped: watch::channel(false).0,
        }))
    }

    /// The same contract as [`CalendarBudget::reserve`].
    pub async fn reserve(&self, attempt: &Attempt) -> Result<bool, MoneyError> {
        let pool = &self.0;
        {
            let mut guard = pool.lock();
            let state = &mut *guard;
            if let Some(&(_, estimate)) = state.local.get(&attempt.id) {
                return if estimate == attempt.estimate {
                    Ok(false)
                } else {
                    Err(MoneyError::Conflict)
                };
            }
            if let Some(key) = state.current
                && let Some(allowance) = state.allowances.get_mut(&key)
                && i128::from(attempt.estimate) <= allowance.free
                && allowance.count < OPEN
                && Instant::now() < allowance.until
                && attempt
                    .id
                    .strip_prefix(&*allowance.label)
                    .is_some_and(|rest| !gw_types::text::is_blank(rest))
            {
                allowance.free -= i128::from(attempt.estimate);
                allowance.count += 1;
                let low = allowance.free < allowance.low;
                state.local.insert(attempt.id.clone(), (key, attempt.estimate));
                state.asked += u128::from(attempt.estimate);
                state.calls += 1;
                if low {
                    pool.refill(state);
                }
                return Ok(true);
            }
            state.demand();
            state.asked += u128::from(attempt.estimate);
            state.calls += 1;
            pool.refill(state);
        }
        let reply = pool.exact.reserve(attempt).await;
        if matches!(reply, Err(MoneyError::Exceeded(_))) {
            // Near a limit, return idle money and stop competing for the rest.
            let mut state = pool.lock();
            state.paused = Instant::now() + PAUSE;
            if let Some(key) = state.current {
                pool.close(&mut state, key);
            }
        }
        reply
    }

    /// The same contract as [`CalendarBudget::settle`]. Call it with `None` when usage is
    /// unknown: the request then gets a hold of its own.
    pub async fn settle(&self, attempt: &Attempt, actual: Option<u64>) -> Result<(), MoneyError> {
        let pool = &self.0;
        let local = {
            let mut guard = pool.lock();
            let state = &mut *guard;
            match state.local.get(&attempt.id).copied() {
                None => false,
                Some((_, estimate)) if estimate != attempt.estimate => {
                    return Err(MoneyError::Conflict);
                }
                Some((key, _)) => {
                    if let Some(actual) = actual {
                        if state
                            .allowances
                            .get(&key)
                            .is_some_and(|a| a.spent.saturating_add(actual) > MAX)
                        {
                            pool.split(state, key);
                        }
                        match state
                            .allowances
                            .get(&key)
                            .and_then(|allowance| allowance.split.clone())
                        {
                            None => pool.settle_local(state, attempt, key, actual),
                            Some(_) if actual > MAX => {
                                return Err(MoneyError::Invalid(
                                    "Valkey budget amount exceeds exact integer range",
                                ));
                            }
                            Some(outcome) => {
                                let name = state
                                    .allowances
                                    .get(&key)
                                    .map(|a| a.hold.id.clone())
                                    .unwrap_or_default();
                                let work = pool.clone().settle_split(
                                    outcome,
                                    name,
                                    attempt.clone(),
                                    actual,
                                );
                                pool.spawn(work);
                            }
                        }
                        return Ok(());
                    }
                    true
                }
            }
        };
        if local {
            pool.separate(attempt, None).await
        } else {
            pool.exact.settle(attempt, actual).await
        }
    }

    /// Like [`CalendarBudget::correlate`]. The request gets a hold of its own first.
    pub async fn correlate(
        &self,
        attempt: &Attempt,
        request: &RequestId,
    ) -> Result<(), MoneyError> {
        if self.0.lock().local.contains_key(&attempt.id) {
            return self.0.separate(attempt, Some(request.clone())).await;
        }
        self.0.exact.correlate(attempt, request).await
    }

    /// Stop using allowances and begin to settle them. Later requests reserve individually.
    pub fn begin_close(&self) {
        let pool = &self.0;
        pool.closing.send_replace(true);
        let mut state = pool.lock();
        if let Some(key) = state.current {
            pool.close(&mut state, key);
        }
        for key in state.allowances.keys().copied().collect::<Vec<_>>() {
            pool.split(&mut state, key);
        }
    }

    /// Wait for what `begin_close` started. Whatever is left keeps its hold and is logged.
    pub async fn finish_close(&self, deadline: Instant) {
        let pool = &self.0;
        let idle = async || {
            let _ = pool.tasks.subscribe().wait_for(|count| *count == 0).await;
        };
        let stopped = timeout_at(deadline, idle()).await.is_err();
        if stopped {
            pool.stopped.send_replace(true);
            idle().await;
        }
        let state = pool.lock();
        for (id, (key, estimate)) in &state.local {
            if let Some(allowance) = state.allowances.get(key) {
                (pool.log)(
                    Level::Error,
                    &format!(
                        "Budget allowance {} left pending at shutdown. Its known spend {} does not include request {id}, \
                         estimate {estimate}",
                        allowance.hold.id, allowance.spent
                    ),
                );
            }
        }
        if stopped || !state.local.is_empty() {
            (pool.log)(
                Level::Warning,
                "Budget allowances left pending at shutdown. Reconcile the ledger.",
            );
        }
    }

    pub async fn close(&self, limit: Duration) {
        self.begin_close();
        self.finish_close(Instant::now() + limit).await;
    }

    /// Whether an open or unsettled allowance holds this request.
    pub fn holds(&self, attempt: &str) -> bool {
        self.0.lock().local.contains_key(attempt)
    }
}

impl State {
    /// Money and requests per LIFE, from this period or the one before.
    fn demand(&mut self) -> (u128, u128) {
        let now = Instant::now();
        let periods = (now - self.since).as_secs_f64() / LIFE;
        if periods >= 1.0 {
            self.rate = (self.asked as f64 / periods) as u128;
            self.call_rate = (self.calls as f64 / periods) as u128;
            (self.asked, self.calls) = (0, 0);
            self.since = now;
        }
        (self.asked.max(self.rate), self.calls.max(self.call_rate))
    }

    /// Stop admitting from this allowance and forget its timer.
    fn retire(&mut self, key: u64) {
        if self.current == Some(key) {
            self.current = None;
        }
        if let Some(allowance) = self.allowances.get_mut(&key) {
            allowance.closed = true;
            if let Some(timer) = allowance.timer.take() {
                timer.abort();
            }
        }
    }
}

impl Pool {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_closing(&self) -> bool {
        *self.closing.borrow()
    }

    /// Run in the background until done, or until shutdown gives up on it.
    fn spawn(self: &Arc<Self>, work: impl Future<Output = ()> + Send + 'static) {
        self.tasks.send_modify(|count| *count += 1);
        let own = self.clone();
        let done = OnDrop(Some(move || own.tasks.send_modify(|count| *count -= 1)));
        let mut stopped = self.stopped.subscribe();
        tokio::spawn(async move {
            let _done = done;
            tokio::select! {
                biased;
                () = work => {}
                _ = stopped.wait_for(|stopped| *stopped) => {}
            }
        });
    }

    fn after(
        self: &Arc<Self>,
        when: Instant,
        run: impl FnOnce(&Arc<Self>, &mut State) + Send + 'static,
    ) -> Option<AbortHandle> {
        let own = self.clone();
        let task = tokio::spawn(async move {
            sleep_until(when).await;
            run(&own, &mut own.lock());
        });
        Some(task.abort_handle())
    }

    fn refill(self: &Arc<Self>, state: &mut State) {
        let now = Instant::now();
        if state.filling || self.is_closing() || now < state.paused || state.demand().1 < BUSY {
            return;
        }
        if 86400.0 - (self.clock)().rem_euclid(86400.0) <= MARGIN {
            state.paused = now + PAUSE;
            return;
        }
        state.filling = true;
        let own = self.clone();
        self.spawn(async move {
            // Even a panic in a caller's log or clock must not end allowances for good.
            let pool = own.clone();
            let mut stuck = OnDrop(Some(move || pool.lock().filling = false));
            let opened = own.fill().await;
            stuck.0 = None;
            let mut state = own.lock();
            state.filling = false;
            if !opened {
                state.paused = state.paused.max(Instant::now() + PAUSE);
            }
        });
    }

    async fn fill(self: &Arc<Self>) -> bool {
        let now = (self.clock)();
        let day = UtcDay::at(now);
        let left = LIFE.min(86400.0 - now.rem_euclid(86400.0) - MARGIN).max(0.0);
        let until = Instant::now() + Duration::from_secs_f64(left);
        let room = match self.exact.snapshots(day).await {
            Ok(balances) => balances.iter().map(|balance| balance.remaining()).min().unwrap_or(0),
            Err(error) => {
                self.failed(error, None);
                return false;
            }
        };
        let (money, calls) = self.lock().demand();
        let size = (2 * money).min(u128::try_from(room / SHARE).unwrap_or(0));
        if room <= 0 || calls < BUSY || size * calls < BUSY * money || self.is_closing() {
            return false;
        }
        let Ok(estimate) = u64::try_from(size) else { return false };
        let hold = Attempt { id: CalendarBudget::attempt_on(day, TAG), estimate };
        let mut cut = self.unsettled(&hold, 0);
        let reply = self.exact.reserve(&hold).await;
        cut.0 = None;
        match reply {
            Ok(_) => {}
            // Certain, both. With another day, requests reserve individually until the clocks agree.
            Err(MoneyError::Exceeded(_) | MoneyError::WrongDay(_)) => return false,
            Err(error) => {
                // It may have committed. Never use it, only release it.
                self.failed(error, Some(&hold));
                self.finish(hold, 0);
                return false;
            }
        }
        let mut guard = self.lock();
        let state = &mut *guard;
        if state.failing {
            state.failing = false;
            (self.log)(Level::Info, "Budget allowances work again");
        }
        let key = state.next;
        state.next += 1;
        let start = Instant::now();
        let usable = start < until && !self.is_closing() && start >= state.paused;
        let free = i128::from(estimate);
        state.allowances.insert(
            key,
            Allowance {
                label: day.label(),
                hold,
                until,
                free,
                low: free / 2,
                spent: 0,
                count: 0,
                closed: false,
                timer: None,
                split: None,
            },
        );
        if let Some(previous) = state.current.replace(key) {
            self.close(state, previous);
        }
        if !usable {
            self.close(state, key);
            return false;
        }
        let timer = self
            .after(start + (until - start).mul_f64(RENEW), move |own, state| own.renew(state, key));
        if let Some(allowance) = state.allowances.get_mut(&key) {
            allowance.timer = timer;
        }
        true
    }

    fn failed(&self, error: MoneyError, hold: Option<&Attempt>) {
        let first = !std::mem::replace(&mut self.lock().failing, true);
        match hold {
            Some(hold) => (self.log)(
                Level::Warning,
                &format!(
                    "Budget allowance {} for {} has no confirmed reservation ({error}). Releasing it if it exists",
                    hold.id, hold.estimate
                ),
            ),
            // Once per outage and client, not once per attempt.
            None if first => (self.log)(
                Level::Warning,
                &format!(
                    "Cannot read balances for a budget allowance ({error}). Calls reserve individually until this recovers"
                ),
            ),
            None => {}
        }
    }

    fn renew(self: &Arc<Self>, state: &mut State, key: u64) {
        let Some(allowance) = state.allowances.get_mut(&key).filter(|allowance| !allowance.closed)
        else {
            return;
        };
        allowance.timer = self.after(allowance.until, move |own, state| own.close(state, key));
        self.refill(state);
    }

    /// Stop admitting. Settle now, or once the last request finishes or GRACE runs out.
    fn close(self: &Arc<Self>, state: &mut State, key: u64) {
        if state.allowances.get(&key).is_none_or(|allowance| allowance.closed) {
            return;
        }
        state.retire(key);
        let Some(allowance) = state.allowances.get_mut(&key) else { return };
        if allowance.count > 0 {
            allowance.timer =
                self.after(Instant::now() + GRACE, move |own, state| own.split(state, key));
        } else {
            self.settle_allowance(state, key);
        }
    }

    /// Settle an allowance that no request uses any more.
    fn settle_allowance(self: &Arc<Self>, state: &mut State, key: u64) {
        state.retire(key);
        if let Some(allowance) = state.allowances.remove(&key) {
            self.finish(allowance.hold, allowance.spent);
        }
    }

    fn finish(self: &Arc<Self>, hold: Attempt, actual: u64) {
        let own = self.clone();
        self.spawn(async move {
            own.settle_until_certain(&hold, actual, &[]).await;
        });
    }

    fn settle_local(self: &Arc<Self>, state: &mut State, attempt: &Attempt, key: u64, actual: u64) {
        let Some(allowance) = state.allowances.get_mut(&key) else { return };
        state.local.remove(&attempt.id);
        allowance.spent += actual; // The caller checked that the sum fits.
        allowance.free += i128::from(attempt.estimate) - i128::from(actual);
        allowance.count -= 1;
        let (over, last) = (allowance.free < 0, allowance.count == 0);
        if last && (allowance.closed || over) {
            self.settle_allowance(state, key);
        } else if over {
            // The ledger holds less than this allowance owes. Show it before admitting more.
            self.split(state, key);
        }
    }

    /// Give every unresolved request its own hold. From here on they settle individually.
    fn split(self: &Arc<Self>, state: &mut State, key: u64) {
        if state.allowances.get(&key).is_none_or(|allowance| allowance.split.is_some()) {
            return;
        }
        state.retire(key);
        let requests: Vec<Attempt> = (state.local.iter())
            .filter(|(_, (owner, _))| *owner == key)
            .map(|(id, (_, estimate))| Attempt { id: id.clone(), estimate: *estimate })
            .collect();
        let Some(allowance) = state.allowances.get_mut(&key) else { return };
        let (done, outcome) = watch::channel(None);
        allowance.split = Some(outcome);
        let (own, hold, spent) = (self.clone(), allowance.hold.clone(), allowance.spent);
        self.spawn(async move {
            let worked = own.settle_until_certain(&hold, spent, &requests).await;
            if worked {
                let mut state = own.lock();
                for request in &requests {
                    state.local.remove(&request.id);
                }
                state.allowances.remove(&key);
            }
            done.send_replace(Some(worked));
        });
    }

    /// What to log if a settlement is cut off.
    fn unsettled(&self, hold: &Attempt, spent: u64) -> OnDrop<impl FnOnce() + Send + use<>> {
        let (log, id) = (self.log.clone(), hold.id.clone());
        OnDrop(Some(move || {
            log(
                Level::Error,
                &format!("Budget hold {id} may still be pending. Known spend: {spent}"),
            );
        }))
    }

    /// Repeat one settlement or split until it is certain. The scripts ignore replays.
    async fn settle_until_certain(&self, hold: &Attempt, spent: u64, requests: &[Attempt]) -> bool {
        let (mut delay, longest) = RETRY;
        let (mut slow, mut marks) = (false, 0);
        let mut cut = self.unsettled(hold, spent);
        let mut closing = self.closing.subscribe();
        let error = loop {
            let reply = if requests.is_empty() {
                self.exact.settle(hold, Some(spent)).await
            } else {
                self.exact.split(hold, spent, requests).await
            };
            match reply {
                Ok(()) => {
                    cut.0 = None;
                    return true;
                }
                Err(MoneyError::Unavailable) => {}
                // A reservation without an answer can still arrive. Make it now and end it, so that
                // the ledger answers the late one with "replay" and holds nothing for it.
                Err(MoneyError::Missing)
                    if spent == 0 && requests.is_empty() && marks < LATECOMER =>
                {
                    marks += 1;
                    if self.exact.reserve(hold).await.is_ok() {
                        continue;
                    }
                }
                Err(error) => break error,
            }
            if delay == longest && !slow {
                slow = true;
                (self.log)(
                    Level::Warning,
                    &format!(
                        "Budget hold {} is still waiting to settle. Known spend: {spent}",
                        hold.id
                    ),
                );
            }
            // Shutdown skips the longer wait for good, so keep a floor between attempts.
            sleep(RETRY.0).await;
            let _ = timeout(delay, closing.wait_for(|closing| *closing)).await;
            delay = (2 * delay).min(longest);
        };
        cut.0 = None;
        if error != MoneyError::Missing {
            (self.log)(
                Level::Error,
                &format!(
                    "Budget hold {} needs reconciliation ({error}). Known spend: {spent}",
                    hold.id
                ),
            );
        } else if spent > 0 || !requests.is_empty() {
            (self.log)(
                Level::Error,
                &format!(
                    "Budget hold {} is missing from the ledger. Known spend: {spent}",
                    hold.id
                ),
            );
        }
        false
    }

    /// Usage arrived while the request was moving to a hold of its own.
    async fn settle_split(
        self: Arc<Self>,
        outcome: Outcome,
        allowance: String,
        attempt: Attempt,
        actual: u64,
    ) {
        let (own, id) = (self.clone(), attempt.id.clone());
        let mut cut = OnDrop(Some(move || {
            let mut state = own.lock();
            if let Some((key, _)) = state.local.remove(&id) {
                // Its allowance never split. Forget it with its last request.
                let last = state.allowances.get_mut(&key).is_some_and(|allowance| {
                    allowance.count -= 1;
                    allowance.count == 0
                });
                if last {
                    state.allowances.remove(&key);
                }
            }
            (own.log)(
                Level::Error,
                &format!(
                    "Request {id} was not settled. Budget allowance {allowance} does not include its spend: {actual}"
                ),
            );
        }));
        if worked(outcome).await {
            cut.0 = None;
            self.settle_until_certain(&attempt, actual, &[]).await;
        }
    }

    async fn separate(
        self: &Arc<Self>,
        attempt: &Attempt,
        request: Option<RequestId>,
    ) -> Result<(), MoneyError> {
        let split = {
            let mut state = self.lock();
            match state.local.get(&attempt.id).copied() {
                Some((_, estimate)) if estimate != attempt.estimate => {
                    return Err(MoneyError::Conflict);
                }
                Some((key, _)) => {
                    self.split(&mut state, key);
                    state.allowances.get(&key).and_then(|allowance| allowance.split.clone())
                }
                None => None,
            }
        };
        let done = match (split, request) {
            (split, Some(request)) => {
                let (done, outcome) = watch::channel(None);
                let (own, attempt) = (self.clone(), attempt.clone());
                self.spawn(async move {
                    let (log, id, name) = (own.log.clone(), attempt.id.clone(), request.clone());
                    let mut cut = OnDrop(Some(move || {
                        let RequestId { provider, id: request } = name;
                        log(
                            Level::Error,
                            &format!("Request {id} keeps its budget hold without its provider ID {provider}:{request}"),
                        );
                    }));
                    // Without a split, one that just finished gave it a hold already.
                    let held = match split {
                        Some(split) => worked(split).await,
                        None => true,
                    };
                    let recorded = held && own.exact.correlate(&attempt, &request).await.is_ok();
                    if recorded {
                        cut.0 = None;
                    }
                    drop(cut);
                    done.send_replace(Some(recorded));
                });
                outcome
            }
            (Some(split), None) => split,
            (None, None) => return self.exact.settle(attempt, None).await,
        };
        match timeout(PATIENCE, worked(done)).await {
            Ok(true) => Ok(()),
            _ => Err(MoneyError::Unavailable),
        }
    }
}

#[cfg(test)]
mod tests;
