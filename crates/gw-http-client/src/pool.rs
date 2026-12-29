//! Keep-alive connections, one pool per origin. A connection serves one credential only.

use crate::client::{Limits, LostEvents};
use crate::dial::Io;
use crate::errors::{Fail, Kind};
use gw_types::Secret;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;

#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct Key {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub pin: Option<IpAddr>,
}

struct Idle {
    io: Io,
    secret: Secret,
    since: Instant,
}

#[derive(Default)]
struct State {
    active: usize,
    /// Oldest first.
    idle: VecDeque<Idle>,
    reaping: bool,
}

/// Name lookups at a time per origin. An abandoned lookup keeps its thread until the resolver
/// gives up, so without a limit one dead name could take every blocking thread of the process.
const LOOKUPS: usize = 8;

struct Origin {
    permits: Arc<Semaphore>,
    lookups: Arc<Semaphore>,
    state: Mutex<State>,
}

struct Entry {
    origin: Arc<Origin>,
    used: Instant,
}

pub(crate) struct Pool {
    pub lost: LostEvents,
    limits: Limits,
    origins: Mutex<HashMap<Key, Entry>>,
    /// A pinned origin may have become free.
    changed: Notify,
    closed: AtomicBool,
}

/// The right to use one connection of an origin. Dropping it gives the place back.
pub(crate) struct Lease {
    pool: Arc<Pool>,
    /// `Some` until dropped.
    origin: Option<Arc<Origin>>,
    lookups: Arc<Semaphore>,
    secret: Secret,
    kept: usize,
    _permit: OwnedSemaphorePermit,
}

/// The data stays consistent, because no code that holds a lock can panic half way.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Pool {
    pub fn new(limits: Limits, lost: LostEvents) -> Arc<Self> {
        let (origins, changed) = (Mutex::default(), Notify::new());
        Arc::new(Self { lost, limits, origins, changed, closed: AtomicBool::new(false) })
    }

    /// Wait for a place, and take an idle connection of the same credential if there is one.
    pub async fn acquire(
        self: &Arc<Self>,
        key: &Key,
        secret: &Secret,
    ) -> Result<(Lease, Option<Io>), Fail> {
        let origin = self.origin(key).await?;
        let closed = || Fail::new(Kind::PoolTimeout, "Provider pool closed");
        let permit = origin.permits.clone().acquire_owned().await.map_err(|_| closed())?;
        lock(&origin.state).active += 1;
        let kept = if key.pin.is_some() { self.limits.pinned_idle } else { self.limits.idle };
        let (pool, secret) = (self.clone(), secret.clone());
        let lookups = origin.lookups.clone();
        let lease =
            Lease { pool, origin: Some(origin.clone()), lookups, secret, kept, _permit: permit };
        loop {
            let mut state = lock(&origin.state);
            let stale = expired(&mut state.idle, self.limits.keep_alive);
            // The newest first. The provider closes the oldest first, perhaps just as a request
            // is written to it, and that request can't be sent again.
            let found = state.idle.iter().rposition(|i| i.secret == lease.secret);
            let found = found.and_then(|at| state.idle.remove(at));
            // Idle connections of other credentials also count towards the limit.
            let over = found.is_none() && state.active + state.idle.len() > self.limits.connections;
            let extra = if over { state.idle.pop_front() } else { None };
            drop(state);
            drop((stale, extra)); // Close sockets outside the lock.
            match found {
                Some(mut idle) => {
                    if idle.io.quiet() {
                        return Ok((lease, Some(idle.io)));
                    }
                }
                None => return Ok((lease, None)),
            }
        }
    }

    async fn origin(&self, key: &Key) -> Result<Arc<Origin>, Fail> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable(); // Before looking, so that no change is missed.
            {
                let mut origins = lock(&self.origins);
                if self.closed.load(Ordering::SeqCst) {
                    return Err(Fail::new(Kind::PoolTimeout, "Provider pool closed"));
                }
                if let Some(entry) = origins.get_mut(key) {
                    entry.used = Instant::now();
                    return Ok(entry.origin.clone());
                }
                // Operators configure the other origins, so only pinned ones need a limit.
                let pinned = origins.keys().filter(|k| k.pin.is_some()).count();
                let mut room = key.pin.is_none() || pinned < self.limits.pinned_origins;
                if !room {
                    // New references are only made under this lock, so a count of one is final.
                    let unused = origins
                        .iter()
                        .filter(|(k, e)| k.pin.is_some() && Arc::strong_count(&e.origin) == 1)
                        .min_by_key(|(_, e)| e.used)
                        .map(|(k, _)| k.clone());
                    room = unused.is_some_and(|k| origins.remove(&k).is_some());
                }
                if room {
                    let permits = Arc::new(Semaphore::new(self.limits.connections));
                    let lookups = Arc::new(Semaphore::new(LOOKUPS));
                    let origin = Arc::new(Origin { permits, lookups, state: Mutex::default() });
                    origins.insert(
                        key.clone(),
                        Entry { origin: origin.clone(), used: Instant::now() },
                    );
                    return Ok(origin);
                }
            }
            // Look again now and then: a notice can come just before the last reference goes.
            let _ = tokio::time::timeout(Duration::from_millis(50), changed).await;
        }
    }

    /// Refuse new requests and close idle connections. Replies in progress may finish.
    pub fn close(&self) {
        let mut origins = lock(&self.origins);
        self.closed.store(true, Ordering::SeqCst);
        for entry in origins.values() {
            entry.origin.permits.close();
            lock(&entry.origin.state).idle.clear();
        }
        origins.clear();
        self.changed.notify_waiters();
    }

    /// (busy, idle) connections of all origins.
    pub fn counts(&self) -> (usize, usize) {
        lock(&self.origins).values().fold((0, 0), |(busy, idle), entry| {
            let state = lock(&entry.origin.state);
            (busy + state.active, idle + state.idle.len())
        })
    }
}

fn expired(idle: &mut VecDeque<Idle>, keep_alive: Duration) -> Vec<Idle> {
    let n = idle.iter().take_while(|i| i.since.elapsed() >= keep_alive).count();
    idle.drain(..n).collect()
}

impl Lease {
    pub fn lost(&self) -> &LostEvents {
        &self.pool.lost
    }

    pub fn lookups(&self) -> &Arc<Semaphore> {
        &self.lookups
    }

    /// Keep the connection. Its last reply must have ended exactly.
    pub fn keep(self, mut io: Io) {
        let Some(origin) = &self.origin else { return };
        if self.pool.closed.load(Ordering::SeqCst) || !io.quiet() {
            return;
        }
        let mut state = lock(&origin.state);
        state.idle.push_back(Idle { io, secret: self.secret.clone(), since: Instant::now() });
        let extra = if state.idle.len() > self.kept { state.idle.pop_front() } else { None };
        let reap = !std::mem::replace(&mut state.reaping, true);
        drop(state);
        drop(extra);
        if reap {
            tokio::spawn(reap_idle(Arc::downgrade(origin), self.pool.limits.keep_alive));
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(origin) = self.origin.take() {
            lock(&origin.state).active -= 1;
            drop(origin); // Before the notice, so that a waiter sees the origin as unused.
            self.pool.changed.notify_waiters();
        }
    }
}

/// Close connections that nobody used in time, even if the origin is never used again.
async fn reap_idle(origin: Weak<Origin>, keep_alive: Duration) {
    loop {
        let next = {
            let Some(origin) = origin.upgrade() else { return };
            let mut state = lock(&origin.state);
            let stale = expired(&mut state.idle, keep_alive);
            let next = state.idle.front().map(|i| i.since + keep_alive);
            state.reaping = next.is_some();
            drop(state);
            drop(stale);
            next
        };
        let Some(next) = next else { return };
        tokio::time::sleep_until(next).await;
    }
}
