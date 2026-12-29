//! How much one client, and all of them together, may have at work at the same time.
//!
//! Python lets two requests of all clients work at once, from the first byte of the body to the
//! last of the answer. So two slow ones stop everybody. Here each client has two of its own, which
//! is what a client that is alone has in Python, and nobody waits for the others until many of
//! them are slow at once. Every holder of a place is itself limited in time: a body by the server's
//! rule for slow uploads, the rest by the provider's timeout.

use crate::error::{Error, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

/// Uploads that may arrive at once, of one client and of all. Each can hold 4 MiB.
const UPLOADS: (usize, usize) = (4, 32);
/// Requests at work at once.
const WORK: (usize, usize) = (2, 16);
/// KiB of result files. The larger number is a download of 50 MiB for each of a client's places.
const MEMORY: (usize, usize) = (2 * (50 << 10) + 2, 384 << 10);
/// The shortest limit for waiting. With a longer provider timeout it is that.
const PATIENCE: Duration = Duration::from_secs(60);

/// What a place is for.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Upload,
    Work,
}

/// A place, or memory. Dropping it gives it back.
#[derive(Debug)]
pub(crate) struct Held {
    _all: OwnedSemaphorePermit,
    _own: OwnedSemaphorePermit,
}

#[derive(Clone)]
struct Set {
    uploads: Arc<Semaphore>,
    work: Arc<Semaphore>,
    memory: Arc<Semaphore>,
}

impl Set {
    fn new(uploads: usize, work: usize, memory: usize) -> Self {
        let new = |n| Arc::new(Semaphore::new(n));
        Self { uploads: new(uploads), work: new(work), memory: new(memory) }
    }

    fn of(&self, kind: Kind) -> Arc<Semaphore> {
        match kind {
            Kind::Upload => self.uploads.clone(),
            Kind::Work => self.work.clone(),
        }
    }
}

/// One client's share.
#[derive(Clone)]
pub(crate) struct Room {
    own: Set,
    all: Set,
    patience: Duration,
}

impl Room {
    /// Wait for a place. The own one comes first, so that a client in its own queue takes nothing
    /// from others.
    ///
    /// # Errors
    /// 429 if the client's own requests took too long, 503 if everybody's did. Nothing was sent.
    pub async fn enter(&self, kind: Kind) -> Result<Held> {
        self.take(self.own.of(kind), self.all.of(kind), 1).await
    }

    /// Wait for memory.
    pub async fn wait(&self, kib: u32) -> Result<Held> {
        self.take(self.own.memory.clone(), self.all.memory.clone(), kib).await
    }

    async fn take(&self, own: Arc<Semaphore>, all: Arc<Semaphore>, n: u32) -> Result<Held> {
        let own = timeout(self.patience, own.acquire_many_owned(n)).await;
        let own = own.map_err(|_| Error::Refused(429, None))?.map_err(|_| Error::Failed)?;
        let all = timeout(self.patience, all.acquire_many_owned(n)).await;
        let all = all.map_err(|_| Error::Failed)?.map_err(|_| Error::Failed)?;
        Ok(Held { _all: all, _own: own })
    }

    /// Memory for an answer, now or not at all. It is held until the client has read the answer.
    pub fn hold(&self, kib: u32) -> Result<Held> {
        let own = self.own.memory.clone().try_acquire_many_owned(kib);
        let own = own.map_err(|_| Error::Refused(429, None))?;
        let all = self.all.memory.clone().try_acquire_many_owned(kib);
        Ok(Held { _all: all.map_err(|_| Error::Failed)?, _own: own })
    }
}

/// Everybody's.
pub(crate) struct Rooms(HashMap<String, Room>);

impl Rooms {
    /// Only clients with a budget can use these routes, so the policy bounds their number.
    pub fn new<'a>(clients: impl Iterator<Item = &'a String>, longest: Duration) -> Self {
        let all = Set::new(UPLOADS.1, WORK.1, MEMORY.1);
        let patience = longest.max(PATIENCE);
        let room =
            |_| Room { own: Set::new(UPLOADS.0, WORK.0, MEMORY.0), all: all.clone(), patience };
        Self(clients.map(|client| (client.clone(), room(client))).collect())
    }

    pub fn of(&self, client: &str) -> Option<&Room> {
        self.0.get(client)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn rooms(n: usize) -> (Vec<String>, Rooms) {
        let names: Vec<String> = (0..n).map(|n| format!("c{n}")).collect();
        let rooms = Rooms::new(names.iter(), Duration::from_secs(5));
        (names, rooms)
    }

    #[tokio::test(start_paused = true)]
    async fn one_client_never_stops_another() {
        let (_, rooms) = rooms(2);
        let (a, b) = (rooms.of("c0").unwrap(), rooms.of("c1").unwrap());
        let mut held = Vec::new();
        for (kind, own) in [(Kind::Upload, UPLOADS.0), (Kind::Work, WORK.0)] {
            for _ in 0..own {
                held.push(a.enter(kind).await.unwrap());
            }
            assert_eq!(a.enter(kind).await.unwrap_err(), Error::Refused(429, None));
            held.push(timeout(Duration::from_millis(1), b.enter(kind)).await.unwrap().unwrap());
        }
        let large = 50 << 10;
        held.push(a.hold(large).unwrap());
        held.push(a.hold(large).unwrap());
        assert_eq!(a.hold(large).unwrap_err(), Error::Refused(429, None));
        held.push(b.hold(large).unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_for_everybody_ends_too() {
        let (names, rooms) = rooms(WORK.1 / WORK.0 + 1);
        let mut held = Vec::new();
        for name in &names[..WORK.1 / WORK.0] {
            for _ in 0..WORK.0 {
                held.push(rooms.of(name).unwrap().enter(Kind::Work).await.unwrap());
            }
        }
        let last = rooms.of(names.last().unwrap()).unwrap();
        assert_eq!(last.enter(Kind::Work).await.unwrap_err(), Error::Failed);
        held.pop();
        assert!(last.enter(Kind::Work).await.is_ok());
    }
}
