//! Reservations for one client, optionally drawn from a short-lived shared allowance.
//!
//! This follows valkey_allowance.py. An allowance is an ordinary hold in the ledger. While
//! it is open, buffered requests reserve and settle against it in memory. It closes within
//! a second and settles once with their total. A request with unknown usage, or one that
//! outlives its allowance by GRACE, first gets a hold of its own. Only then does the
//! allowance let go of it, so money admitted here is always held in Valkey.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore, watch};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::task::TaskTracker;

use crate::ledger::{Hold, Ledger, MAX, Refusal, now};

const TAG: &str = "a110ca7e";
const LIFE: f64 = 1.0;
const RENEW: f64 = 0.7;
const GRACE: Duration = Duration::from_secs(5);
const MARGIN: f64 = 30.0;
const SHARE: i64 = 100;
const BUSY: u64 = 4;
const PAUSE: Duration = Duration::from_secs(1);
const RETRY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(5));
const PATIENCE: Duration = Duration::from_secs(4);

struct Allowance {
    hold: Hold,
    until: Instant,
    free: i64,
    low: i64,
    spent: u64,
    count: u64,
    closed: bool,
}

/// One request on its way from an allowance to a hold of its own.
struct Move {
    wake: Notify,
    tried: watch::Sender<u64>,
    error: AtomicBool,
}

struct Local {
    allowance: u64,
    hold: Hold,
    moving: Option<Arc<Move>>,
    running: bool,
    actual: Option<u64>,
    /// A reservation may have committed without a reply.
    unsure: bool,
}

struct State {
    current: Option<u64>,
    next: u64,
    allowances: HashMap<u64, Allowance>,
    local: HashMap<String, Local>,
    closing: bool,
    filling: bool,
    paused: Instant,
    asked: u64,
    calls: u64,
    rate: u64,
    call_rate: u64,
    since: Instant,
}

pub struct Budget {
    ledger: Ledger,
    allow: bool,
    tasks: TaskTracker,
    gate: Semaphore,
    state: Mutex<State>,
}

type Outcome = Result<(), Refusal>;

impl Budget {
    pub fn new(ledger: Ledger, allow: bool, tasks: TaskTracker) -> Arc<Self> {
        let now = Instant::now();
        let state = State {
            current: None,
            next: 0,
            allowances: HashMap::new(),
            local: HashMap::new(),
            closing: false,
            filling: false,
            paused: now,
            asked: 0,
            calls: 0,
            rate: 0,
            call_rate: 0,
            since: now,
        };
        Arc::new(Self { ledger, allow, tasks, gate: Semaphore::new(16), state: Mutex::new(state) })
    }

    pub async fn reserve(self: &Arc<Self>, estimate: u64, buffered: bool) -> Result<Hold, Refusal> {
        if estimate > MAX {
            return Err(Refusal::Exceeded);
        }
        let hold = self.ledger.hold("", estimate);
        let allow = self.allow && buffered;
        if allow {
            let mut s = self.state.lock().unwrap();
            if self.draw(&mut s, &hold) {
                return Ok(hold);
            }
            self.demand(&mut s);
            s.asked += estimate;
            s.calls += 1;
            self.refill(&mut s);
        }
        match self.ledger.reserve(&hold).await {
            Ok(true) => Ok(hold),
            Ok(false) => Err(Refusal::Conflict),
            Err(e) => {
                if allow && e == Refusal::Exceeded {
                    // Near a limit, return idle money and stop competing for the rest.
                    let mut s = self.state.lock().unwrap();
                    s.paused = Instant::now() + PAUSE;
                    if let Some(id) = s.current {
                        self.close(&mut s, id, true);
                    }
                }
                Err(e)
            }
        }
    }

    fn draw(self: &Arc<Self>, s: &mut State, hold: &Hold) -> bool {
        let Some(id) = s.current else { return false };
        let a = s.allowances.get_mut(&id).unwrap();
        if hold.estimate as i64 > a.free
            || Instant::now() >= a.until
            || a.hold.day.number != hold.day.number
        {
            return false;
        }
        a.free -= hold.estimate as i64;
        a.count += 1;
        let low = a.free < a.low;
        s.asked += hold.estimate;
        s.calls += 1;
        let local = Local {
            allowance: id,
            hold: hold.clone(),
            moving: None,
            running: false,
            actual: None,
            unsure: false,
        };
        s.local.insert(hold.attempt.clone(), local);
        if low {
            self.refill(s);
        }
        true
    }

    /// None leaves the hold pending. On failure a known amount is retried in the background.
    pub async fn settle(self: &Arc<Self>, hold: &Hold, actual: Option<u64>) -> Outcome {
        if self.allow {
            let moving = {
                let mut s = self.state.lock().unwrap();
                match (s.local.contains_key(&hold.attempt), actual) {
                    (false, _) => None,
                    (true, None) => {
                        let moving = self.start(&mut s, &hold.attempt);
                        Some((moving.tried.subscribe(), moving))
                    }
                    (true, Some(actual)) => {
                        return self.settle_drawn(&mut s, &hold.attempt, actual);
                    }
                }
            };
            if let Some((mut tried, moving)) = moving {
                let done = timeout(PATIENCE, tried.changed()).await.is_ok();
                return if done && !moving.error.load(SeqCst) {
                    Ok(())
                } else {
                    Err(Refusal::Unavailable)
                };
            }
        }
        let Some(actual) = actual else { return Ok(()) };
        let result = self.ledger.settle(hold, actual).await;
        if result == Err(Refusal::Unavailable) {
            self.finish(hold.clone(), actual);
        }
        result
    }

    fn settle_drawn(self: &Arc<Self>, s: &mut State, attempt: &str, actual: u64) -> Outcome {
        let local = s.local.get_mut(attempt).unwrap();
        if s.allowances[&local.allowance].spent + actual > MAX {
            self.start(s, attempt);
            return Err(Refusal::Conflict);
        }
        if local.moving.is_some() {
            // Its own hold may exist already. The task finds out and settles once.
            local.actual = Some(actual);
            self.start(s, attempt);
        } else {
            self.settle_local(s, attempt, actual);
        }
        Ok(())
    }

    /// Settle everything finished. Anything else keeps a hold in the ledger.
    pub fn shut(self: &Arc<Self>) {
        let mut s = self.state.lock().unwrap();
        s.closing = true;
        if let Some(id) = s.current {
            self.close(&mut s, id, true);
        }
        for id in s.allowances.keys().copied().collect::<Vec<_>>() {
            self.eject(&mut s, id);
        }
    }

    pub fn report(&self) {
        let s = self.state.lock().unwrap();
        for l in s.local.values() {
            let a = &s.allowances[&l.allowance];
            eprintln!(
                "budget allowance {} left pending for request {}, estimate {}, known spend {}",
                a.hold.attempt, l.hold.attempt, l.hold.estimate, a.spent
            );
        }
    }

    /// Money and requests per LIFE, from this period or the one before.
    fn demand(&self, s: &mut State) -> (u64, u64) {
        let periods = s.since.elapsed().as_secs_f64() / LIFE;
        if periods >= 1.0 {
            (s.rate, s.call_rate) =
                ((s.asked as f64 / periods) as u64, (s.calls as f64 / periods) as u64);
            (s.asked, s.calls) = (0, 0);
            s.since = Instant::now();
        }
        (s.asked.max(s.rate), s.calls.max(s.call_rate))
    }

    fn refill(self: &Arc<Self>, s: &mut State) {
        if s.filling || s.closing || Instant::now() < s.paused || self.demand(s).1 < BUSY {
            return;
        }
        if 86400.0 - now() % 86400.0 <= MARGIN {
            s.paused = Instant::now() + PAUSE;
            return;
        }
        s.filling = true;
        let own = self.clone();
        self.tasks.spawn(async move {
            let opened = own.fill().await;
            let mut s = own.state.lock().unwrap();
            s.filling = false;
            if opened.is_none() {
                s.paused = s.paused.max(Instant::now() + PAUSE);
            }
        });
    }

    async fn fill(self: &Arc<Self>) -> Option<()> {
        let left = LIFE.min(86400.0 - now() % 86400.0 - MARGIN);
        let until = Instant::now() + Duration::try_from_secs_f64(left).ok()?;
        let room = self.ledger.room(&self.ledger.today()).await.ok()?;
        let size = {
            let mut s = self.state.lock().unwrap();
            let (money, calls) = self.demand(&mut s);
            let size = (money.saturating_mul(2)).min((room / SHARE).max(0) as u64);
            if room <= 0
                || calls < BUSY
                || size.saturating_mul(calls) < BUSY.saturating_mul(money)
                || s.closing
            {
                return None;
            }
            size
        };
        let hold = self.ledger.hold(TAG, size);
        match self.ledger.reserve(&hold).await {
            Ok(_) => {}
            Err(Refusal::Exceeded) => return None,
            Err(_) => {
                // It may have committed. Never use it, only release it.
                self.finish(hold, 0);
                return None;
            }
        }
        let mut s = self.state.lock().unwrap();
        let id = s.next;
        s.next += 1;
        let free = size as i64;
        s.allowances.insert(
            id,
            Allowance { hold, until, free, low: free / 2, spent: 0, count: 0, closed: false },
        );
        if let Some(old) = s.current.replace(id) {
            self.close(&mut s, old, true);
        }
        let start = Instant::now();
        if start >= until || s.closing || start < s.paused {
            self.close(&mut s, id, true);
            return None;
        }
        let own = self.clone();
        tokio::spawn(async move {
            sleep((until - start).mul_f64(RENEW)).await;
            let refill = {
                let mut s = own.state.lock().unwrap();
                let live = s.current == Some(id);
                if live {
                    own.refill(&mut s);
                }
                live
            };
            if refill {
                sleep_until(until).await;
                own.close(&mut own.state.lock().unwrap(), id, true);
            }
        });
        Some(())
    }

    fn close(self: &Arc<Self>, s: &mut State, id: u64, grace: bool) {
        let Some(a) = s.allowances.get_mut(&id) else { return };
        if !a.closed {
            a.closed = true;
            if s.current == Some(id) {
                s.current = None;
            }
            if a.count == 0 {
                let a = s.allowances.remove(&id).unwrap();
                self.finish(a.hold, a.spent);
                return;
            }
            if grace {
                let own = self.clone();
                tokio::spawn(async move {
                    sleep(GRACE).await;
                    own.eject(&mut own.state.lock().unwrap(), id);
                });
                return;
            }
        }
        if !grace {
            self.eject(s, id);
        }
    }

    fn eject(self: &Arc<Self>, s: &mut State, id: u64) {
        let owned: Vec<String> =
            s.local.iter().filter(|(_, l)| l.allowance == id).map(|(k, _)| k.clone()).collect();
        for attempt in owned {
            self.start(s, &attempt);
        }
    }

    fn settle_local(self: &Arc<Self>, s: &mut State, attempt: &str, actual: u64) {
        let id = s.local[attempt].allowance;
        s.allowances.get_mut(&id).unwrap().spent += actual;
        self.release(s, attempt, actual);
        if s.allowances.get(&id).is_some_and(|a| a.free < 0) {
            // Other processes cannot see this overage until the allowance settles.
            self.close(s, id, false);
        }
    }

    fn release(self: &Arc<Self>, s: &mut State, attempt: &str, actual: u64) {
        let l = s.local.remove(attempt).unwrap();
        let a = s.allowances.get_mut(&l.allowance).unwrap();
        a.free += l.hold.estimate as i64 - actual as i64;
        a.count -= 1;
        if a.closed && a.count == 0 {
            let a = s.allowances.remove(&l.allowance).unwrap();
            self.finish(a.hold, a.spent);
        }
    }

    /// Repeat one exact settlement until it is certain. The script ignores replays.
    fn finish(self: &Arc<Self>, hold: Hold, actual: u64) {
        let own = self.clone();
        self.tasks.spawn(async move {
            let mut delay = RETRY.0;
            loop {
                match own.ledger.settle(&hold, actual).await {
                    Ok(()) => return,
                    Err(Refusal::Missing) if actual == 0 => return,
                    Err(Refusal::Unavailable) => {}
                    Err(e) => {
                        eprintln!(
                            "budget hold {} needs reconciliation ({e:?}), known spend {actual}",
                            hold.attempt
                        );
                        return;
                    }
                }
                let closing = own.state.lock().unwrap().closing;
                sleep(if closing { RETRY.0 } else { delay }).await;
                delay = (2 * delay).min(RETRY.1);
            }
        });
    }

    fn start(self: &Arc<Self>, s: &mut State, attempt: &str) -> Arc<Move> {
        let l = s.local.get_mut(attempt).unwrap();
        let moving = l
            .moving
            .get_or_insert_with(|| {
                Arc::new(Move {
                    wake: Notify::new(),
                    tried: watch::channel(0).0,
                    error: AtomicBool::new(false),
                })
            })
            .clone();
        if l.running {
            moving.wake.notify_one();
        } else {
            l.running = true;
            let (own, attempt, task) = (self.clone(), attempt.to_string(), moving.clone());
            self.tasks.spawn(async move {
                own.relocate(&attempt, &task).await;
                task.tried.send_modify(|n| *n += 1);
            });
        }
        moving
    }

    /// Give a request its own hold, or settle it exactly once if its usage arrives first.
    async fn relocate(self: &Arc<Self>, attempt: &str, moving: &Move) {
        let mut delay = RETRY.0;
        loop {
            let result = {
                let _permit = self.gate.acquire().await;
                let (hold, actual, unsure) = {
                    let mut s = self.state.lock().unwrap();
                    let Some(l) = s.local.get_mut(attempt) else { return };
                    let seen = (l.hold.clone(), l.actual, l.unsure);
                    l.unsure |= l.actual.is_none();
                    seen
                };
                match (actual, unsure) {
                    // A replay means an earlier attempt committed. The ID is ours alone.
                    (None, _) => match self.ledger.reserve(&hold).await {
                        Ok(_) => Ok(true),
                        Err(Refusal::Exceeded) => Ok(false), // The allowance still holds this money.
                        Err(e) => Err(e),
                    },
                    (Some(_), true) => self.ledger.exists(&hold).await,
                    (Some(_), false) => Ok(false),
                }
            };
            {
                let mut s = self.state.lock().unwrap();
                let Some(l) = s.local.get_mut(attempt) else { return };
                moving.error.store(result.is_err(), SeqCst);
                if result.is_ok() {
                    l.unsure = false;
                }
                let (actual, hold) = (l.actual, l.hold.clone());
                if result == Ok(true) {
                    self.release(&mut s, attempt, 0);
                    if let Some(actual) = actual {
                        self.finish(hold, actual);
                    }
                    return;
                }
                if let (Some(actual), false) = (actual, l.unsure) {
                    self.settle_local(&mut s, attempt, actual);
                    return;
                }
                if result.is_err() && actual.is_none() && hold.day.number != now() as u64 / 86400 {
                    // The primary no longer accepts this day. Keep the whole allowance.
                    l.running = false;
                    eprintln!(
                        "budget allowance stays pending for request {attempt}, estimate {}",
                        hold.estimate
                    );
                    return;
                }
            }
            moving.tried.send_modify(|n| *n += 1);
            tokio::select! {
                _ = moving.wake.notified() => {}
                _ = sleep(delay) => {}
            }
            delay = (2 * delay).min(RETRY.1);
        }
    }
}
