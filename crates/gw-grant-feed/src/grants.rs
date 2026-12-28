//! The grants in use, their lease, and the rules for replacing them.

use crate::table::{self, Sets, Table};
use crate::wire::{Change, Snapshot, read_change};
use gw_types::{BoxFuture, Caller, Clock, KeyStore, StoreError};
use serde::Serialize;
use sha2::{Digest as _, Sha256};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockWriteGuard, TryLockError};
use std::time::Duration;

/// Why a message was not applied. Nothing of it was.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Refusal {
    /// The HTTP status.
    pub status: u16,
    /// For programs.
    pub code: &'static str,
    /// For people. Never repeats anything from the message.
    pub text: String,
    /// Only a full snapshot helps, from a read that began after the current `state` was known.
    pub snapshot_needed: bool,
}

impl Refusal {
    pub(crate) fn new(status: u16, code: &'static str, text: impl Into<String>) -> Self {
        Self { status, code, text: text.into(), snapshot_needed: false }
    }
    pub(crate) fn invalid(text: String) -> Self {
        Self::new(400, "invalid", text)
    }
    pub(crate) fn with_status(self, status: u16) -> Self {
        Self { status, ..self }
    }
    pub(crate) fn apart(code: &'static str, text: &str) -> Self {
        Self { snapshot_needed: true, ..Self::new(409, code, text) }
    }
}

/// What the control plane may read. No digest, client or alias.
#[derive(Clone, PartialEq, Debug, Serialize)]
pub struct Status {
    /// Names this process and every message it has applied. The next message has to name it.
    pub state: String,
    /// `None` until the first snapshot.
    pub revision: Option<u64>,
    /// Of the newest message. Unix seconds.
    pub issued_at: Option<u64>,
    /// When the lease ends. Unix seconds.
    pub expires_at: Option<u64>,
    /// Seconds since `issued_at`.
    pub age_seconds: Option<f64>,
    /// Keys with a grant.
    pub count: usize,
    /// The lease holds, so requests are answered from these grants.
    pub fresh: bool,
    /// The length of a lease.
    pub lease_seconds: u64,
    /// This gateway's clock.
    pub now: f64,
}

/// A message that is in force: every later lookup sees it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
pub struct Applied {
    /// False if this very message had been applied before, as its last one.
    pub applied: bool,
    /// Revoked digests that had no grant.
    pub absent: usize,
}

struct Live {
    table: Table,
    /// On the clock that never goes back.
    deadline: Duration,
    expires_at: f64,
}

struct Writer {
    revision: Option<u64>,
    issued_at: u64,
    count: usize,
    /// Messages applied so far.
    step: u64,
    /// The state before the newest message, and the hash of that message if it was a change.
    last: Option<(String, [u8; 32])>,
    sets: Sets,
}

/// Leased grants. Refuses everything until the first snapshot and after the end of a lease.
pub struct Grants {
    clock: Arc<dyn Clock>,
    lease: u64,
    most: usize,
    /// Random, so that nothing meant for another process, or for this one before a restart, fits.
    instance: String,
    live: RwLock<Live>,
    /// Held for a whole message. Requests never take it.
    writer: Mutex<Writer>,
}

impl Grants {
    /// Without grants. A lease ends `lease_seconds` after the publisher's `issued_at`.
    pub fn new(lease_seconds: u64, most: usize, clock: Arc<dyn Clock>) -> Self {
        let live = Live { table: Table::empty(), deadline: Duration::ZERO, expires_at: 0.0 };
        let writer = Writer {
            revision: None,
            issued_at: 0,
            count: 0,
            step: 0,
            last: None,
            sets: Sets::default(),
        };
        Self {
            clock,
            lease: lease_seconds,
            most,
            instance: format!("{:032x}", rand::random::<u128>()),
            live: RwLock::new(live),
            writer: Mutex::new(writer),
        }
    }

    /// The most grants it takes.
    pub fn most(&self) -> usize {
        self.most
    }

    fn state(&self, writer: &Writer) -> String {
        format!("{}.{}", self.instance, writer.step)
    }

    /// Whether requests are answered now.
    pub fn fresh(&self) -> bool {
        self.holds(&self.live.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// A writer that sleeps for this lock makes every request behind it wait until it wakes up.
    /// Readers hold it for a fraction of a microsecond, so try again first.
    fn exclusive(&self) -> RwLockWriteGuard<'_, Live> {
        for _ in 0..10_000 {
            match self.live.try_write() {
                Ok(live) => return live,
                Err(TryLockError::Poisoned(broken)) => return broken.into_inner(),
                Err(TryLockError::WouldBlock) => std::hint::spin_loop(),
            }
        }
        self.live.write().unwrap_or_else(PoisonError::into_inner)
    }

    fn holds(&self, live: &Live) -> bool {
        self.clock.mono() < live.deadline && self.clock.wall() < live.expires_at
    }

    /// What is in force now.
    pub fn status(&self) -> Status {
        let writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let issued_at = writer.revision.map(|_| writer.issued_at);
        let now = self.clock.wall();
        Status {
            state: self.state(&writer),
            revision: writer.revision,
            issued_at,
            expires_at: issued_at.map(|at| at.saturating_add(self.lease)),
            age_seconds: issued_at.map(|at| now - at as f64),
            count: writer.count,
            fresh: self.fresh(),
            lease_seconds: self.lease,
            now,
        }
    }

    /// Whether a message built on `state` can still be applied. Asked again when it is.
    pub fn expects(&self, state: &str) -> bool {
        self.state(&self.writer.lock().unwrap_or_else(PoisonError::into_inner)) == state
    }

    /// The end of a lease that starts at `issued_at`, on both clocks.
    fn term(&self, issued_at: u64) -> Result<(Duration, f64), Refusal> {
        let (started, now) = (self.clock.mono(), self.clock.wall());
        let issued = issued_at as f64;
        if issued > now {
            return Err(Refusal::new(409, "future", "issued_at is in the future"));
        }
        let expires_at = issued + self.lease as f64;
        let left = expires_at - now;
        if left <= 0.0 {
            // Python takes it and answers 503 from then on. A good lease may still be running here.
            return Err(Refusal::apart("too_old", "The lease of this message has ended already"));
        }
        let deadline = Duration::try_from_secs_f64(left).ok().and_then(|d| started.checked_add(d));
        let deadline = deadline.ok_or_else(|| Refusal::invalid("Invalid issued_at".to_owned()))?;
        Ok((deadline, expires_at))
    }

    pub(crate) fn moved() -> Refusal {
        let text = "This message was not built on the current state";
        Refusal { status: 412, ..Refusal::apart("state", text) }
    }

    /// Replace everything. `state` was current before the publisher began to read the grants.
    ///
    /// When this returns, every later [`lookup`](KeyStore::lookup) sees the result. What it
    /// replaced comes back, so that the caller decides which thread frees it.
    pub fn replace(
        &self,
        state: &str,
        snapshot: Snapshot,
    ) -> Result<(Applied, impl Send + use<>), Refusal> {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        if self.state(&writer) != state {
            return Err(Self::moved());
        }
        let Snapshot { revision, issued_at, grants } = snapshot;
        if writer.revision.is_some_and(|current| revision <= current) {
            return Err(Refusal::apart("revision", "The revision must rise"));
        }
        let (deadline, expires_at) = self.term(issued_at)?;
        let mut live = Live { table: grants.table, deadline, expires_at };
        std::mem::swap(&mut *self.exclusive(), &mut live);
        writer.revision = Some(revision);
        writer.issued_at = issued_at;
        writer.count = grants.count;
        writer.step += 1;
        writer.last = None;
        let sets = std::mem::replace(&mut writer.sets, grants.sets);
        Ok((Applied { applied: true, absent: 0 }, (live, sets)))
    }

    /// Apply a change message. It goes in whole or not at all, and like [`replace`](Self::replace)
    /// is in force when this returns.
    pub fn change(&self, state: &str, body: &[u8]) -> Result<Applied, Refusal> {
        let hash: [u8; 32] = Sha256::digest(body).into();
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        if self.state(&writer) != state {
            // The answer to the first try got lost. Nothing came after it.
            if writer.last.as_ref().is_some_and(|last| last.0 == state && last.1 == hash) {
                return Ok(Applied { applied: false, absent: 0 });
            }
            return Err(Self::moved());
        }
        let change: Change = read_change(body).map_err(Refusal::invalid)?;
        let Some(current) = writer.revision else {
            return Err(Refusal::apart("empty", "There is no snapshot to change"));
        };
        if change.base != current {
            return Err(Refusal::apart("gap", "base is not the current revision"));
        }
        let (revision, issued_at) = (change.revision, change.issued_at);
        if revision <= current {
            return Err(Refusal::apart("revision", "The revision must rise"));
        }
        self.term(issued_at)?;
        let Writer { count, sets, .. } = &mut *writer;
        let mut ready = {
            let live = self.live.read().unwrap_or_else(PoisonError::into_inner);
            table::prepare(&live.table, *count, self.most, change, sets)?
        };
        // Again, because that took a moment.
        let (deadline, expires_at) = self.term(issued_at)?;
        {
            let mut live = self.exclusive();
            live.table.exchange(&mut ready.parts);
            live.deadline = deadline;
            live.expires_at = expires_at;
        }
        writer.last = Some((self.state(&writer), hash));
        writer.revision = Some(revision);
        writer.issued_at = issued_at;
        writer.count = ready.count;
        writer.step += 1;
        Ok(Applied { applied: true, absent: ready.absent })
    }
}

impl KeyStore for Grants {
    fn lookup<'a>(
        &'a self,
        digest: &'a [u8; 32],
    ) -> BoxFuture<'a, Result<Option<Caller>, StoreError>> {
        // Copying the few pointers of one grant under the lock leaves no request with a share in a
        // table, so none ever has to free one.
        let live = self.live.read().unwrap_or_else(PoisonError::into_inner);
        let answer = match self.holds(&live) {
            true => Ok(live.table.caller(digest)),
            false => Err(StoreError::Unavailable),
        };
        drop(live);
        Box::pin(std::future::ready(answer))
    }
    fn recheck_after_upload(&self) -> bool {
        true
    }
}
