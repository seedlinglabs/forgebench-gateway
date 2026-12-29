//! Section 8, first half: one owned object per hold.

use crate::{AttemptCx, BoxFuture, Call, Caller, GatewayError, Outcome, Units};
use std::fmt;

/// Holds money and minutes before a send.
pub trait Admission: Send + Sync {
    /// Minutes first, then the budget, then the minute charge.
    fn admit<'a>(
        &'a self,
        caller: &'a Caller,
        call: &'a Call,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<Reservation, GatewayError>>;
}

/// The store side of a [`Reservation`]. Only an [`Admission`] implements it.
pub trait Settlement: Send {
    /// Settle budget and minutes. It runs on its own task, so it must own all it needs.
    fn finish(
        self: Box<Self>,
        outcome: Outcome,
    ) -> BoxFuture<'static, Result<Receipt, GatewayError>>;

    /// The reservation was dropped without an outcome. Write one log line and change
    /// nothing: the hold stays pending.
    fn lost(&mut self);
}

/// Holds money and minute charges for one send.
///
/// Dropping it calls [`Settlement::lost`] once and leaves the hold pending.
#[must_use = "a lost reservation leaves its hold pending; call finish"]
pub struct Reservation {
    inner: Option<Box<dyn Settlement>>,
}

impl Reservation {
    /// Wrap a store's hold.
    pub fn new(inner: Box<dyn Settlement>) -> Self {
        Self { inner: Some(inner) }
    }

    /// Settle. Once this future was polled, the settlement runs to completion even if the
    /// caller is cancelled. Before that, dropping it is the same as losing the reservation.
    pub async fn finish(mut self, outcome: Outcome) -> Result<Receipt, GatewayError> {
        let Some(inner) = self.inner.take() else {
            return Err(GatewayError::unavailable("Budget settlement is unavailable"));
        };
        let work = inner.finish(outcome);
        // Outside a runtime there is no task to move to, so run in place.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return work.await;
        };
        match runtime.spawn(work).await {
            Ok(result) => result,
            Err(_) => Err(GatewayError::unavailable("Budget settlement is unavailable")),
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(inner) = &mut self.inner {
            inner.lost();
        }
    }
}

impl fmt::Debug for Reservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Reservation(..)")
    }
}

/// What the cost header may use.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Receipt {
    /// `None` whenever the hold stays pending.
    pub charged: Option<Units>,
    /// Sends counted so far for this request.
    pub sends: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Proof, State};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};
    use tokio::sync::Semaphore;

    #[derive(Default)]
    struct Log {
        done: AtomicU32,
        lost: AtomicU32,
    }
    struct Fake(Arc<Log>, Arc<Semaphore>);
    impl Settlement for Fake {
        fn finish(
            self: Box<Self>,
            _: Outcome,
        ) -> BoxFuture<'static, Result<Receipt, GatewayError>> {
            Box::pin(async move {
                let _permit = self.1.acquire().await;
                self.0.done.fetch_add(1, SeqCst);
                Ok(Receipt { charged: Some(Units(7)), sends: 1 })
            })
        }
        fn lost(&mut self) {
            self.0.lost.fetch_add(1, SeqCst);
        }
    }
    const OUTCOME: Outcome =
        Outcome { state: State::Complete, status: Some(200), proof: Proof::Unknown };

    fn fake(permits: usize) -> (Reservation, Arc<Log>, Arc<Semaphore>) {
        let (log, gate) = (Arc::new(Log::default()), Arc::new(Semaphore::new(permits)));
        (Reservation::new(Box::new(Fake(log.clone(), gate.clone()))), log, gate)
    }

    #[tokio::test]
    async fn finishes_once_and_is_not_lost() {
        let (held, log, _) = fake(1);
        assert_eq!(held.finish(OUTCOME).await.unwrap().charged, Some(Units(7)));
        assert_eq!((log.done.load(SeqCst), log.lost.load(SeqCst)), (1, 0));
    }

    #[tokio::test]
    async fn a_drop_is_reported_once() {
        let (held, log, _) = fake(1);
        drop(held);
        let (held, log2, _) = fake(1);
        drop(held.finish(OUTCOME)); // never polled
        assert_eq!((log.done.load(SeqCst), log.lost.load(SeqCst)), (0, 1));
        assert_eq!((log2.done.load(SeqCst), log2.lost.load(SeqCst)), (0, 1));
    }

    #[tokio::test]
    async fn a_cancelled_caller_does_not_stop_settlement() {
        let (held, log, gate) = fake(0);
        let caller = tokio::spawn(held.finish(OUTCOME));
        while tokio::runtime::Handle::current().metrics().num_alive_tasks() < 2 {
            tokio::task::yield_now().await;
        }
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert_eq!(log.done.load(SeqCst), 0);
        gate.add_permits(1);
        while log.done.load(SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
        assert_eq!(log.lost.load(SeqCst), 0);
    }
}
