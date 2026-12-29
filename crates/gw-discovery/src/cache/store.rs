//! Bounded storage, and waiting for one fill (`BoundedResponseCache`).

use bytes::Bytes;
use gw_policy_config::CacheBounds;
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{Instant, timeout};

const MAX_FLIGHTS: usize = 256;
const MAX_WAITERS: usize = 128;
const MAX_WAIT: Duration = Duration::from_secs(5);

pub(super) type Key = [u8; 32];

/// A stored reply.
#[derive(Clone)]
pub(super) struct Entry {
    pub payload: Bytes,
    pub tokens: u64,
    expires: Instant,
    /// Position in `State::order`.
    used: u64,
}

/// One request that fetches a reply others may wait for. It carries no reply and no error.
struct Flight {
    refresh: bool,
    waiters: AtomicUsize,
    done: Notify,
}

#[derive(Default)]
struct State {
    items: HashMap<Key, Entry>,
    /// Least recently used first.
    order: BTreeMap<u64, Key>,
    clock: u64,
    size: usize,
    flights: HashMap<Key, Arc<Flight>>,
}

pub(super) struct Store {
    ttl: Duration,
    capacity: usize,
    pub max_bytes: usize,
    pub coalesce: bool,
    state: Mutex<State>,
}

/// The answer to [`Store::acquire`].
pub(super) enum Turn {
    Hit(Entry),
    /// Send, and write through the ticket.
    Fill(Ticket),
    /// Send without permission to write: another request's reply may be newer.
    Alone,
    /// The wait used up all the time.
    Late,
}

/// Permission to write one entry. It is lost if a refresh of the same request starts.
pub(super) struct Ticket {
    store: Arc<Store>,
    key: Key,
    flight: Arc<Flight>,
}

impl Ticket {
    /// Write, then wake the others. `None` removes an old entry.
    pub fn publish(self, entry: Option<(Bytes, u64)>) {
        let mut state = self.store.lock();
        if self.owns(&state) {
            self.store.put(&mut state, self.key, entry);
        }
        drop(state);
        // Dropping `self` ends the flight.
    }

    fn owns(&self, state: &State) -> bool {
        state.flights.get(&self.key).is_some_and(|flight| Arc::ptr_eq(flight, &self.flight))
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut state = self.store.lock();
        if self.owns(&state) {
            state.flights.remove(&self.key);
            self.flight.done.notify_waiters();
        }
    }
}

impl fmt::Debug for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Ticket")
    }
}

/// Counts a waiter until it stops waiting, by cancellation too.
struct Waiting<'a>(&'a Flight);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::AcqRel);
    }
}

impl State {
    fn remove(&mut self, key: &Key) {
        if let Some(old) = self.items.remove(key) {
            self.order.remove(&old.used);
            self.size = self.size.saturating_sub(old.payload.len());
        }
    }

    fn get(&mut self, key: &Key) -> Option<Entry> {
        let expires = self.items.get(key)?.expires;
        if Instant::now() >= expires {
            self.remove(key);
            return None;
        }
        self.clock += 1;
        let entry = self.items.get_mut(key)?;
        self.order.remove(&entry.used);
        entry.used = self.clock;
        self.order.insert(entry.used, *key);
        Some(entry.clone())
    }
}

impl Store {
    pub fn new(bounds: &CacheBounds) -> Arc<Self> {
        let size = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
        Arc::new(Self {
            ttl: Duration::from_secs(bounds.ttl_seconds.into()),
            capacity: size(bounds.max_entries),
            max_bytes: size(bounds.max_bytes),
            coalesce: bounds.coalesce,
            state: Mutex::default(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // Nothing below can panic between two changes that belong together.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn get(&self, key: &Key) -> Option<Entry> {
        self.lock().get(key)
    }

    /// Without a ticket. Only for a store that doesn't coalesce.
    pub fn set(&self, key: Key, entry: Option<(Bytes, u64)>) {
        self.put(&mut self.lock(), key, entry);
    }

    fn put(&self, state: &mut State, key: Key, entry: Option<(Bytes, u64)>) {
        state.remove(&key);
        let Some((payload, tokens)) = entry.filter(|(payload, _)| payload.len() <= self.max_bytes)
        else {
            return;
        };
        while state.items.len() >= self.capacity
            || state.size.saturating_add(payload.len()) > self.max_bytes
        {
            let Some((_, oldest)) = state.order.first_key_value() else { return };
            let oldest = *oldest;
            state.remove(&oldest);
        }
        state.clock += 1;
        let used = state.clock;
        state.size += payload.len();
        state.order.insert(used, key);
        let expires = Instant::now() + self.ttl;
        state.items.insert(key, Entry { payload, tokens, expires, used });
    }

    /// A stored reply, or permission to fetch one. Waits at most once.
    ///
    /// Dropping the future while it waits is safe.
    pub async fn acquire(self: &Arc<Self>, key: Key, refresh: bool, deadline: Instant) -> Turn {
        if !self.coalesce {
            let mut state = self.lock();
            if refresh {
                state.remove(&key);
                return Turn::Alone;
            }
            return state.get(&key).map_or(Turn::Alone, Turn::Hit);
        }
        let mut waited = false;
        loop {
            let flight;
            let done;
            {
                let mut state = self.lock();
                if refresh {
                    state.remove(&key);
                    if let Some(revoked) = state.flights.remove(&key) {
                        revoked.done.notify_waiters();
                    }
                } else if let Some(entry) = state.get(&key) {
                    return Turn::Hit(entry);
                }
                match state.flights.get(&key) {
                    None => {
                        if state.flights.len() >= self.capacity.min(MAX_FLIGHTS) {
                            return Turn::Alone;
                        }
                        let flight = Arc::new(Flight {
                            refresh,
                            waiters: AtomicUsize::new(0),
                            done: Notify::new(),
                        });
                        state.flights.insert(key, flight.clone());
                        return Turn::Fill(Ticket { store: self.clone(), key, flight });
                    }
                    Some(found) => {
                        if waited
                            || found.refresh
                            || found.waiters.load(Ordering::Acquire) >= MAX_WAITERS
                        {
                            return Turn::Alone;
                        }
                        flight = found.clone();
                    }
                }
                flight.waiters.fetch_add(1, Ordering::AcqRel);
                // Made under the lock, so it can't miss the end of the flight.
                done = flight.done.notified();
            }
            let waiting = Waiting(&flight);
            waited = true;
            // Leave time for a send of its own if the first request stalls.
            let left = deadline.saturating_duration_since(Instant::now());
            let _ = timeout(MAX_WAIT.min(left / 2), done).await;
            drop(waiting);
            if Instant::now() >= deadline {
                return Turn::Late;
            }
        }
    }
}
