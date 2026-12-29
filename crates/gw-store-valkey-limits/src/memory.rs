//! The same rules inside one process: the memory halves of `idempotency.py` and
//! `standalone_concurrency.py`. A restart forgets everything.
use crate::{replay::*, slots::SlotConfig, types::*};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

/// No code panics while holding these locks, so a poisoned one is still consistent.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct MemorySlots {
    config: SlotConfig,
    state: Mutex<SlotState>,
}

#[derive(Default)]
struct SlotState {
    issued: u64,
    /// Occupants by (is a team, name).
    used: HashMap<(bool, String), u64>,
    held: HashMap<String, Vec<(bool, String)>>,
}

impl MemorySlots {
    pub fn new(config: SlotConfig) -> Result<Self, ConfigError> {
        config.check()?;
        Ok(Self { config, state: Mutex::default() })
    }

    fn take(&self, client: &str) -> Result<Option<SlotTicket>, StoreError> {
        let mut state = lock(&self.state);
        let mut scopes = Vec::with_capacity(2);
        // A full client cap answers before an unknown team does.
        for team in [false, true] {
            let cap = if team { self.config.team(client)? } else { self.config.client(client)? };
            let Some((name, cap)) = cap else { continue };
            let scope = (team, name.to_owned());
            if state.used.get(&scope).is_some_and(|used| *used >= cap) {
                return Ok(None);
            }
            scopes.push(scope);
        }
        for scope in &scopes {
            *state.used.entry(scope.clone()).or_default() += 1;
        }
        state.issued += 1;
        let ticket = state.issued.to_string();
        state.held.insert(ticket.clone(), scopes);
        Ok(Some(SlotTicket(ticket)))
    }

    fn give_back(&self, ticket: &SlotTicket) {
        let mut state = lock(&self.state);
        for scope in state.held.remove(&ticket.0).unwrap_or_default() {
            if let Some(used) = state.used.get_mut(&scope) {
                *used = used.saturating_sub(1);
            }
        }
    }
}

impl SlotStore for MemorySlots {
    fn acquire<'a>(
        &'a self,
        client: &'a str,
    ) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>> {
        Box::pin(async move { self.take(client) })
    }

    fn release<'a>(&'a self, ticket: SlotTicket) -> BoxFuture<'a, ()> {
        Box::pin(async move { self.give_back(&ticket) })
    }
}

struct Marker {
    fingerprint: [u8; 32],
    /// `None` once settled.
    owner: Option<[u8; 32]>,
    completed: bool,
}

#[derive(Default)]
struct Markers {
    issued: u128,
    replay_bytes: usize,
    markers: HashMap<[u8; 64], Marker>,
    /// Settled markers and replies, each in order of deadline because lifetimes are fixed.
    expiry: VecDeque<(Duration, [u8; 64])>,
    reply_expiry: VecDeque<(Duration, [u8; 64])>,
    replies: HashMap<[u8; 64], StoredReply>,
}

impl Markers {
    fn expire(&mut self, now: Duration) {
        while let Some((_, key)) = self.reply_expiry.pop_front_if(|(at, _)| *at <= now) {
            if let Some(reply) = self.replies.remove(&key) {
                self.replay_bytes -= reply.body.len();
            }
        }
        while let Some((_, key)) = self.expiry.pop_front_if(|(at, _)| *at <= now) {
            self.markers.remove(&key);
        }
    }
}

pub struct MemoryReplay {
    clock: Arc<dyn Clock>,
    max_entries: usize,
    max_replay_bytes: usize,
    state: Mutex<Markers>,
}

impl MemoryReplay {
    pub const DEFAULT_MAX_ENTRIES: usize = 10_000;

    pub fn new(
        clock: Arc<dyn Clock>,
        max_entries: usize,
        max_replay_bytes: usize,
    ) -> Result<Self, ConfigError> {
        if max_entries == 0 {
            return Err(ConfigError("Expected positive marker capacity"));
        }
        Ok(Self { clock, max_entries, max_replay_bytes, state: Mutex::default() })
    }

    fn begin(&self, scope: &str, key: &str, fingerprint: &str) -> ClaimAnswer {
        let Some((key, fingerprint)) = identity(scope, key, fingerprint) else {
            return INVALID_KEY;
        };
        let mut state = lock(&self.state);
        state.expire(self.clock.mono());
        if let Some(marker) = state.markers.get(&key) {
            return match (
                marker.fingerprint == fingerprint,
                marker.completed,
                state.replies.get(&key),
            ) {
                (false, ..) => REUSED,
                (_, false, _) => IN_FLIGHT,
                (_, _, None) => COMPLETED,
                (_, _, Some(reply)) => ClaimAnswer::Replay(reply.clone()),
            };
        }
        if state.markers.len() >= self.max_entries {
            return FULL;
        }
        state.issued += 1;
        let mut owner = [0; 32];
        owner[..16].copy_from_slice(&state.issued.to_be_bytes());
        state.markers.insert(key, Marker { fingerprint, owner: Some(owner), completed: false });
        ClaimAnswer::Claimed(Claim { key, owner, fingerprint })
    }

    fn settle(&self, claim: &Claim, end: ClaimEnd) {
        let mut state = lock(&self.state);
        let now = self.clock.mono();
        state.expire(now);
        let Some(marker) = state.markers.get_mut(&claim.key) else { return };
        if marker.owner != Some(claim.owner) {
            return;
        }
        if end == ClaimEnd::Release {
            state.markers.remove(&claim.key);
            return;
        }
        marker.owner = None;
        marker.completed = end != ClaimEnd::Uncertain;
        // Only settled markers expire. A live owner must never race a duplicate.
        state.expiry.push_back((now + MARKER_TTL, claim.key));
        let ClaimEnd::Complete(reply) = end else { return };
        let size = reply.body.len();
        if size <= MAX_BODY
            && state.replay_bytes + size <= self.max_replay_bytes
            && reply.mime.chars().count() <= 1024
        {
            state.reply_expiry.push_back((now + REPLAY_TTL, claim.key));
            state.replies.insert(claim.key, reply);
            state.replay_bytes += size;
        }
    }
}

impl ReplayStore for MemoryReplay {
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        fingerprint: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
        Box::pin(async move { Ok(self.begin(scope, key, fingerprint)) })
    }

    fn end<'a>(&'a self, claim: Claim, end: ClaimEnd) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            self.settle(&claim, end);
            Ok(())
        })
    }
}
