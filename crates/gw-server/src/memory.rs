//! How much memory the request bodies of all customers may take together.
//!
//! Python has no such limit. A body is counted from before its first byte is read until its last
//! copy is gone, which for a stream is when the provider has accepted it. Nobody ever waits
//! for room: a request that doesn't fit is refused at once, before it is read, held or charged. So
//! two half-read bodies can't block each other. Only a body made of very small values can still be
//! refused once it is there, because its tree needs more than its text.

use bytes::Bytes;
use gw_types::{ErrorKind, GatewayError};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// What one JSON value can take in a parsed tree, with its name and its place in a list. A body
/// of small numbers needs far more memory than its text.
const VALUE: u64 = 64;
/// Requests up to this size may also use the last eighth of the total, so that a few customers
/// with huge bodies can't keep out everyone else.
const SMALL: u64 = 1 << 20;

/// Limits in bytes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limits {
    /// For all customers together.
    pub total: u64,
    /// For one customer.
    pub share: u64,
}

impl Limits {
    /// `total` and `share` as the operator set them. By default a quarter of the memory that this
    /// process may use, but enough for two of the longest bodies, and a quarter of that for each
    /// customer, but enough for one. So by default nobody can take all of it alone.
    ///
    /// # Errors
    /// A limit that would refuse a body which `max_body` allows, even with nobody else there.
    pub fn new(total: Option<u64>, share: Option<u64>, max_body: u64) -> Result<Self, String> {
        let two = max_body.saturating_mul(2);
        let total = total.unwrap_or_else(|| (available() / 4).max(two).max(share.unwrap_or(0)));
        let share = share.unwrap_or_else(|| (total / 4).max(max_body).min(total));
        if share < max_body || total < share {
            return Err("The memory for request bodies must hold the longest body, and the total \
                        at least one client's share"
                .to_owned());
        }
        Ok(Self { total, share })
    }
}

/// Memory of the machine or of this container, whichever is less.
fn available() -> u64 {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let group = ["/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"];
    let group = group.iter().find_map(|path| read(path)?.trim().parse().ok());
    let machine = read("/proc/meminfo").and_then(|text| {
        let line = text.lines().find_map(|line| line.strip_prefix("MemTotal:"))?;
        line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?.checked_mul(1024)
    });
    group.unwrap_or(u64::MAX).min(machine.unwrap_or(4 << 30))
}

#[derive(Default)]
struct Used {
    total: u64,
    /// Only customers that use some.
    clients: HashMap<Arc<str>, u64>,
}

/// Counts the bodies of one gateway.
pub(crate) struct Memory {
    limits: Limits,
    used: Mutex<Used>,
}

impl Memory {
    pub fn new(limits: Limits) -> Arc<Self> {
        Arc::new(Self { limits, used: Mutex::default() })
    }

    /// Nothing yet, for a request of `client`. Without a client registry there is one customer,
    /// who may use everything.
    pub fn open(self: &Arc<Self>, client: Option<&str>) -> Arc<Room> {
        let share = if client.is_some() { self.limits.share } else { self.limits.total };
        let client = client.unwrap_or_default().into();
        Arc::new(Room { of: self.clone(), client, share, bytes: AtomicU64::new(0) })
    }

    fn lock(&self) -> MutexGuard<'_, Used> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What one request takes. Dropping it gives the room back.
pub(crate) struct Room {
    of: Arc<Memory>,
    client: Arc<str>,
    share: u64,
    /// Changes only under the lock of `of`.
    bytes: AtomicU64,
}

impl Room {
    /// The most JSON values that a body may have, whatever else is going on.
    pub fn most_values(&self) -> usize {
        usize::try_from(self.share / VALUE).unwrap_or(usize::MAX)
    }

    /// Have room for a body of `length` bytes, or for its tree once it is read and turns out to
    /// have `values` JSON values. Ordinary requests have fewer than one in 64 bytes, so they never
    /// need more than they were let in with.
    pub fn hold(&self, length: u64, values: usize) -> Result<(), GatewayError> {
        let bytes = (values as u64).saturating_mul(VALUE).max(length);
        let again = |error: GatewayError| GatewayError { retry_after: Some("1".into()), ..error };
        let mut used = self.of.lock();
        let before = self.bytes.load(Relaxed);
        let more = bytes.saturating_sub(before);
        if more == 0 {
            return Ok(());
        }
        let own = used.clients.get(&self.client).copied().unwrap_or(0).saturating_add(more);
        if own > self.share {
            let text = "Too many request bytes in progress for this client";
            return Err(again(GatewayError::limit("rate_limit_exceeded", text)));
        }
        let total = used.total.saturating_add(more);
        let kept = if bytes > SMALL && values == 0 { self.of.limits.total / 8 } else { 0 };
        // Alone, even the longest body fits.
        if total > self.of.limits.total - kept && used.total > before {
            let text = "Gateway memory for request bodies is in use";
            return Err(again(GatewayError::local(ErrorKind::Unavailable, 503, text)));
        }
        used.total = total;
        used.clients.insert(self.client.clone(), own);
        self.bytes.store(bytes, Relaxed);
        Ok(())
    }

    /// The same bytes, which give the room back when their last copy is dropped.
    pub fn keep(self: &Arc<Self>, body: Bytes) -> Bytes {
        Bytes::from_owner(Kept { body, _room: self.clone() })
    }
}

struct Kept {
    body: Bytes,
    _room: Arc<Room>,
}

impl AsRef<[u8]> for Kept {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        let bytes = *self.bytes.get_mut();
        if bytes == 0 {
            return;
        }
        let mut used = self.of.lock();
        used.total = used.total.saturating_sub(bytes);
        if let Some(own) = used.clients.get_mut(&self.client) {
            *own = own.saturating_sub(bytes);
            if *own == 0 {
                used.clients.remove(&self.client);
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::unwrap_in_result)]
mod tests {
    use super::*;

    const MIB: u64 = 1 << 20;

    fn memory(total: u64, share: u64) -> Arc<Memory> {
        Memory::new(Limits::new(Some(total * MIB), Some(share * MIB), MIB).unwrap())
    }

    fn used(memory: &Memory) -> (u64, usize) {
        let used = memory.lock();
        (used.total, used.clients.len())
    }

    fn status(result: Result<(), GatewayError>) -> u16 {
        result.map_or_else(|error| error.http_status(), |()| 200)
    }

    #[test]
    fn every_byte_comes_back_with_the_last_copy() {
        let memory = memory(8, 4);
        let room = memory.open(Some("a"));
        assert_eq!(status(room.hold(3 * MIB, 0)), 200);
        let body = room.keep(Bytes::from_static(b"body"));
        let part = body.slice(1..2);
        drop((room, body));
        assert_eq!(used(&memory), (3 * MIB, 1));
        drop(part);
        assert_eq!(used(&memory), (0, 0));
        // A refusal takes nothing, and more for the same request counts only the difference.
        let room = memory.open(Some("a"));
        assert_eq!(status(room.hold(5 * MIB, 0)), 429);
        assert_eq!(used(&memory), (0, 0));
        for length in [MIB, 2 * MIB, MIB] {
            assert_eq!(status(room.hold(length, 0)), 200);
        }
        assert_eq!(used(&memory), (2 * MIB, 1));
        assert_eq!(status(room.hold(2 * MIB, 70_000)), 429);
        assert_eq!(status(room.hold(2 * MIB, 30_000)), 200);
        assert_eq!(used(&memory), (2 * MIB, 1));
        assert_eq!(status(room.hold(2 * MIB, 40_000)), 200);
        assert_eq!(used(&memory), (2_560_000, 1));
        assert_eq!(room.most_values(), 65_536);
    }

    #[test]
    fn customers_have_shares_and_small_requests_a_reserve() {
        let memory = memory(16, 4);
        let hold = |client: Option<&str>, length: u64| {
            let room = memory.open(client);
            let result = status(room.hold(length, 0));
            (result, room)
        };
        let names = ["a", "b", "c"];
        let mut rooms: Vec<_> = names.iter().map(|name| hold(Some(name), 4 * MIB)).collect();
        assert!(rooms.iter().all(|(status, _)| *status == 200));
        assert_eq!(hold(Some("a"), 1).0, 429);
        // 4 MiB are left, 2 of them for small requests only.
        assert_eq!(hold(Some("d"), 3 * MIB).0, 503);
        rooms.push(hold(Some("d"), 2 * MIB));
        rooms.push(hold(Some("e"), MIB));
        rooms.push(hold(Some("f"), MIB));
        assert!(rooms.iter().all(|(status, _)| *status == 200));
        assert_eq!(hold(Some("g"), 1).0, 503);
        rooms.clear();
        // Without a registry the one customer may use everything, also the reserve if it is alone.
        assert_eq!(hold(None, 16 * MIB).0, 200);
        assert_eq!(hold(None, 16 * MIB + 1).0, 429);
        assert_eq!(used(&memory), (0, 0));
    }

    #[test]
    fn by_default_one_customer_leaves_room_for_the_others() {
        // Whatever this machine has. The smallest total is that of a machine with 512 MiB.
        for total in [None, Some(128 * MIB)] {
            let memory = Memory::new(Limits::new(total, None, 64 * MIB).unwrap());
            let mut held = Vec::new();
            for length in [64 * MIB, 32 * MIB, MIB, 1 << 16] {
                for _ in 0..5000 {
                    let room = memory.open(Some("a"));
                    if room.hold(length, 0).is_err() {
                        break;
                    }
                    held.push(room);
                }
            }
            assert_eq!(status(memory.open(Some("b")).hold(1000, 0)), 200);
        }
    }

    #[test]
    fn limits_always_let_one_longest_body_in() {
        let body = 64 * MIB;
        let limits = Limits::new(None, None, body).unwrap();
        assert!(limits.share >= body && limits.total >= 2 * limits.share);
        let one = Limits::new(Some(body), None, body).unwrap();
        assert_eq!(one, Limits { total: body, share: body });
        assert!(Limits::new(None, Some(1 << 50), body).is_ok_and(|l| l.total == 1 << 50));
        assert!(Limits::new(Some(body - 1), None, body).is_err());
        assert!(Limits::new(None, Some(body - 1), body).is_err());
        assert!(Limits::new(Some(body), Some(2 * body), body).is_err());
    }
}
