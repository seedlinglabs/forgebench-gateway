//! What a client key allows, and the registries that keep grants only in memory.
//! Ported from `client_keys.py`.

use crate::KeyError;
use crate::text::is_blank;
use gw_types::{BoxFuture, Caller, KeyStore, StoreError};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// The grants of one client key.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ClientAccess {
    pub client_id: String,
    /// Exact public aliases. Empty allows none.
    pub models: BTreeSet<String>,
    /// Exact paths. None leaves endpoints unrestricted. Empty denies all of them.
    pub operations: Option<BTreeSet<String>>,
    /// Unix seconds. The registry reports it and the caller enforces it, as in Python.
    pub expires_at: Option<i64>,
}
impl ClientAccess {
    pub fn check(&self) -> Result<(), KeyError> {
        if is_blank(&self.client_id) {
            return Err(KeyError::Invalid("Expected a client identifier"));
        }
        if self.models.iter().any(String::is_empty) {
            return Err(KeyError::Invalid("Expected model aliases"));
        }
        let path = |path: &String| path.len() > 1 && path.starts_with('/');
        if !self.operations.iter().flatten().all(path) {
            return Err(KeyError::Invalid("Expected gateway operation paths"));
        }
        Ok(())
    }

    pub(crate) fn caller(self, digest: [u8; 32]) -> Caller {
        Caller {
            client: Some(self.client_id.into()),
            // Teams come from the policy, not from the key.
            team: None,
            models: Arc::new(self.models.into_iter().collect::<HashSet<_>>()),
            operations: self.operations.map(|paths| Arc::new(paths.into_iter().collect())),
            expires_at: self.expires_at,
            digest,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct KeyInfo {
    pub key_id: String,
    pub access: ClientAccess,
    pub blocked: bool,
}

/// SHA-256 of a presented credential.
pub fn digest(key: &str) -> [u8; 32] {
    Sha256::digest(key.as_bytes()).into()
}

/// The digest of a new key, which must be printable ASCII without spaces.
pub fn registration_digest(key: &str) -> Result<[u8; 32], KeyError> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(KeyError::Invalid("Expected a printable ASCII key without spaces"));
    }
    Ok(digest(key))
}

const USED: KeyError = KeyError::Invalid("Client key already registered or retired");

#[derive(Default)]
struct Memory {
    keys: HashMap<[u8; 32], (Caller, bool)>,
    retired: HashSet<[u8; 32]>,
}

/// Keys that live as long as this process. A revoked or rotated key can't come back.
#[derive(Default)]
pub struct MemoryKeys(RwLock<Memory>);
impl MemoryKeys {
    fn change<T>(&self, run: impl FnOnce(&mut Memory) -> T) -> T {
        run(&mut self.0.write().unwrap_or_else(PoisonError::into_inner))
    }

    pub fn register(&self, key: &str, access: ClientAccess) -> Result<(), KeyError> {
        let digest = registration_digest(key)?;
        access.check()?;
        self.change(|memory| {
            if memory.keys.contains_key(&digest) || memory.retired.contains(&digest) {
                return Err(USED);
            }
            memory.keys.insert(digest, (access.caller(digest), false));
            Ok(())
        })
    }

    pub fn revoke(&self, key: &str) {
        let digest = digest(key);
        self.change(|memory| {
            if memory.keys.remove(&digest).is_some() {
                memory.retired.insert(digest);
            }
        });
    }

    /// False if the old key is unknown.
    pub fn rotate(&self, old_key: &str, new_key: &str) -> Result<bool, KeyError> {
        let new = registration_digest(new_key)?;
        let old = digest(old_key);
        self.change(|memory| {
            if !memory.keys.contains_key(&old) {
                return Ok(false);
            }
            if memory.keys.contains_key(&new) || memory.retired.contains(&new) {
                return Err(USED);
            }
            if let Some((mut caller, blocked)) = memory.keys.remove(&old) {
                caller.digest = new;
                memory.keys.insert(new, (caller, blocked));
                memory.retired.insert(old);
            }
            Ok(true)
        })
    }

    /// False if the key is unknown.
    pub fn set_blocked(&self, key: &str, blocked: bool) -> bool {
        let digest = digest(key);
        self.change(|memory| match memory.keys.get_mut(&digest) {
            Some(entry) => {
                entry.1 = blocked;
                true
            }
            None => false,
        })
    }
}
impl KeyStore for MemoryKeys {
    fn lookup<'a>(
        &'a self,
        digest: &'a [u8; 32],
    ) -> BoxFuture<'a, Result<Option<Caller>, StoreError>> {
        let memory = self.0.read().unwrap_or_else(PoisonError::into_inner);
        let found = memory.keys.get(digest).filter(|(_, blocked)| !blocked);
        let found = found.map(|(caller, _)| caller.clone());
        Box::pin(std::future::ready(Ok(found)))
    }
}

struct Snapshot {
    revision: u64,
    expires_at: Duration,
    deadline: Instant,
    grants: HashMap<[u8; 32], Caller>,
}

/// A complete set of grants from a trusted publisher, valid for a short lease.
/// A key missing from the newest snapshot is refused at the next lookup.
pub struct LeasedKeys {
    max_age: Duration,
    snapshot: RwLock<Option<Arc<Snapshot>>>,
}
impl LeasedKeys {
    pub fn new(max_age_seconds: u64) -> Result<Self, KeyError> {
        if max_age_seconds == 0 {
            return Err(KeyError::Invalid("Expected a positive lease duration in seconds"));
        }
        let max_age = Duration::from_secs(max_age_seconds);
        Ok(Self { max_age, snapshot: RwLock::new(None) })
    }

    /// Replace all grants. The lease starts at the publisher's `issued_at`, in Unix seconds.
    /// False means a snapshot with this revision or a later one is already in place.
    pub fn publish(
        &self,
        grants: Vec<([u8; 32], ClientAccess)>,
        revision: u64,
        issued_at: u64,
    ) -> Result<bool, KeyError> {
        const TIME: KeyError = KeyError::Invalid("Invalid grant issue time");
        for (_, access) in &grants {
            access.check()?;
            if access.operations.is_none() {
                return Err(KeyError::Invalid("Leased grants require explicit operations"));
            }
        }
        let grants =
            grants.into_iter().map(|(digest, access)| (digest, access.caller(digest))).collect();
        let mut current = self.snapshot.write().unwrap_or_else(PoisonError::into_inner);
        if current.as_ref().is_some_and(|snapshot| revision <= snapshot.revision) {
            return Ok(false);
        }
        let started = Instant::now();
        let now = wall();
        let issued = Duration::from_secs(issued_at);
        if issued > now {
            return Err(KeyError::Invalid("Grant issue time is in the future"));
        }
        let expires_at = issued.checked_add(self.max_age).ok_or(TIME)?;
        // An old snapshot is accepted and is expired from the start, as in Python.
        let left = expires_at.saturating_sub(now);
        let deadline = started.checked_add(left).ok_or(TIME)?;
        *current = Some(Arc::new(Snapshot { revision, expires_at, deadline, grants }));
        Ok(true)
    }
}
impl KeyStore for LeasedKeys {
    fn lookup<'a>(
        &'a self,
        digest: &'a [u8; 32],
    ) -> BoxFuture<'a, Result<Option<Caller>, StoreError>> {
        let snapshot = self.snapshot.read().unwrap_or_else(PoisonError::into_inner).clone();
        let current = snapshot.filter(|s| Instant::now() < s.deadline && wall() < s.expires_at);
        let answer = current.ok_or(StoreError::Unavailable);
        Box::pin(std::future::ready(answer.map(|s| s.grants.get(digest).cloned())))
    }
    fn recheck_after_upload(&self) -> bool {
        true
    }
}

fn wall() -> Duration {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default()
}
