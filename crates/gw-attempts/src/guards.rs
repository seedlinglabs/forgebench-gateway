//! The other things a request holds: its place at a replica, its slot and its idempotency claim.
//! Each gives itself back if it is dropped.

use crate::late::PATIENCE;
use crate::tasks::{Log, Tasks};
use gw_policy_rules::Lease;
use gw_types::{AttemptCx, Claim, ClaimEnd, ReplayStore, Sent, SlotStore, SlotTicket};
use std::sync::{Arc, Mutex, PoisonError};

/// Every send of one client request.
#[derive(Clone, Default)]
pub(crate) struct Sends(Arc<Mutex<Vec<Arc<AttemptCx>>>>);

impl Sends {
    pub fn add(&self, cx: Arc<AttemptCx>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(cx);
    }

    /// Whether a provider can have done any work for this request. One that was too busy for it
    /// did none, so the client may send it again.
    pub fn any(&self) -> bool {
        let sends = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        sends.iter().any(|cx| cx.sent() == Sent::Maybe && !cx.turned_away())
    }

    /// Whether a provider can have seen any part of this request, in the sends after the first `skip`.
    pub fn any_since(&self, skip: usize) -> bool {
        let sends = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        sends.iter().skip(skip).any(|cx| cx.sent() == Sent::Maybe)
    }

    /// The provider's name for the newest send after the first `skip`.
    pub fn upstream_id(&self, skip: usize) -> Option<String> {
        let sends = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        sends.iter().skip(skip).next_back()?.upstream_id()
    }

    /// Admitted sends so far.
    pub fn admitted(&self) -> usize {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).len()
    }
}

/// One concurrency slot.
pub(crate) struct Slot {
    store: Arc<dyn SlotStore>,
    ticket: Option<SlotTicket>,
    tasks: Tasks,
}

impl Slot {
    pub fn new(store: Arc<dyn SlotStore>, ticket: SlotTicket, tasks: Tasks) -> Self {
        Self { store, ticket: Some(ticket), tasks }
    }

    pub async fn release(mut self) {
        if let Some(ticket) = self.ticket.take() {
            let store = self.store.clone();
            let _ = self.tasks.run(async move { store.release(ticket).await }).await;
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            let store = self.store.clone();
            self.tasks.spawn(async move { store.release(ticket).await });
        }
    }
}

/// One idempotency key. If it is dropped, the key is free again only when nothing was done.
pub(crate) struct OpenClaim {
    store: Arc<dyn ReplayStore>,
    claim: Option<Claim>,
    sends: Sends,
    tasks: Tasks,
    log: Log,
}

impl OpenClaim {
    pub fn new(
        store: Arc<dyn ReplayStore>,
        claim: Claim,
        sends: Sends,
        tasks: Tasks,
        log: Log,
    ) -> Self {
        Self { store, claim: Some(claim), sends, tasks, log }
    }

    /// How a request ends that has no reply to keep.
    fn open_end(&self) -> ClaimEnd {
        if self.sends.any() { ClaimEnd::Uncertain } else { ClaimEnd::Release }
    }

    fn work(&mut self, end: ClaimEnd) -> Option<impl Future<Output = ()> + Send + 'static> {
        let (claim, store, log) = (self.claim.take()?, self.store.clone(), self.log.clone());
        Some(async move {
            // The client keeps its answer, and the key stays blocked.
            if store.end(claim, end).await.is_err() {
                log("Replay settlement failed. Reconcile the active claim.");
            }
        })
    }

    /// `None` ends it as if the request had failed.
    pub async fn end(mut self, end: Option<ClaimEnd>) {
        let end = end.unwrap_or_else(|| self.open_end());
        if let Some(work) = self.work(end) {
            let _ = self.tasks.run(work).await;
        }
    }
}

impl Drop for OpenClaim {
    fn drop(&mut self) {
        let end = self.open_end();
        if let Some(work) = self.work(end) {
            self.tasks.spawn(work);
        }
    }
}

/// What a request still holds while its reply is on the way. Fields drop in this order.
#[derive(Default)]
pub(crate) struct Rest {
    pub lease: Option<Lease>,
    pub slot: Option<Slot>,
    pub claim: Option<OpenClaim>,
}

impl Rest {
    pub fn is_empty(&self) -> bool {
        self.lease.is_none() && self.slot.is_none() && self.claim.is_none()
    }

    /// Replica, slot, claim. A slow store holds the client for a moment only, and a client that
    /// leaves meanwhile changes nothing.
    pub async fn release(self, tasks: &Tasks, end: Option<ClaimEnd>) {
        let Self { lease, slot, claim } = self;
        drop(lease);
        if slot.is_none() && claim.is_none() {
            return;
        }
        let work = async move {
            if let Some(slot) = slot {
                slot.release().await;
            }
            if let Some(claim) = claim {
                claim.end(end).await;
            }
        };
        tasks.run_for(PATIENCE, work).await;
    }
}
