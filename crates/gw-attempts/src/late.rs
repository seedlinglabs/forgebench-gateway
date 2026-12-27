//! Deliver a paid reply even when its settlement has to wait for the ledger. The same rule as
//! Python's `gateway_core/settlement.py`.
//!
//! When a call settles, the provider has answered and will charge for it. The hold is durable and
//! covers the call. Losing the answer would protect nothing, and a client that tries again pays
//! twice. So the reply waits for its settlement for [`PATIENCE`], or until the store says that it
//! is unavailable. Then a line with the attempt and its exact spend goes to the log, the reply
//! goes out, and the settlement repeats until the store accepts it. If the process ends first,
//! the hold stays pending and an operator can settle it with that amount.
//!
//! Repeating is safe, because stores ignore an identical settlement. Nothing is kept on disk.
//!
//! Creating a stored response is the exception: its handle becomes active in the settling
//! transaction. It uses `SqliteBudget::settle_operation` and never comes here.

use crate::stores::{Ledger, SettleFailure};
use crate::tasks::{Log, Tasks};
use gw_types::{Hold, StoreError, Units};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

/// Longest wait of a reply for its settlement.
pub(crate) const PATIENCE: Duration = Duration::from_secs(2);
/// The shortest and the longest wait between two attempts.
const RETRY: (Duration, Duration) = (Duration::from_millis(50), Duration::from_secs(5));

#[derive(Clone, Copy)]
enum State {
    Waiting,
    /// The reply may go. Its spend is in the log.
    Late,
    Done(Result<(), StoreError>),
}

struct Settling {
    state: Mutex<State>,
    changed: Notify,
    log: Log,
    attempt: String,
    actual: Units,
}

impl Settling {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record the spend, then let the reply go. Once per settlement, and never after its end.
    fn late(&self) {
        let mut state = self.lock();
        if matches!(*state, State::Waiting) {
            (self.log)(&format!(
                "Budget hold {} is still waiting to settle. Known spend: {}",
                self.attempt, self.actual
            ));
            *state = State::Late;
            drop(state);
            self.changed.notify_one();
        }
    }

    /// True if the reply had already gone.
    fn done(&self, result: Result<(), StoreError>) -> bool {
        let before = std::mem::replace(&mut *self.lock(), State::Done(result));
        self.changed.notify_one();
        matches!(before, State::Late)
    }
}

/// A line for the operator about a hold that nobody will settle any more.
pub(crate) fn reconcile(log: &Log, hold: &Hold, actual: Units, why: &str) {
    log(&format!(
        "Budget hold {} may still be pending ({why}). Known spend: {actual}",
        hold.attempt.0
    ));
}

/// `Ok(true)` once settled, `Ok(false)` if it goes on in the background. An error means that the
/// ledger contradicts the hold. Dropping this future doesn't stop the settlement.
pub(crate) async fn settle(
    tasks: &Tasks,
    log: &Log,
    store: Arc<dyn Ledger>,
    hold: Hold,
    actual: Units,
) -> Result<bool, StoreError> {
    let settling = Arc::new(Settling {
        state: Mutex::new(State::Waiting),
        changed: Notify::new(),
        log: log.clone(),
        attempt: hold.attempt.0.clone(),
        actual,
    });
    tasks.spawn_settlement(repeat(tasks.clone(), store, hold, settling.clone()));
    if timeout(PATIENCE, settling.changed.notified()).await.is_err() {
        // If it ended at this very moment, this does nothing.
        settling.late();
    }
    let state = *settling.lock();
    match state {
        State::Done(result) => result.map(|()| true),
        State::Waiting | State::Late => Ok(false),
    }
}

async fn repeat(tasks: Tasks, store: Arc<dyn Ledger>, hold: Hold, settling: Arc<Settling>) {
    let actual = settling.actual;
    let attempts = async {
        let (mut wait, longest) = RETRY;
        loop {
            match store.try_settle(&hold, actual).await {
                Ok(()) => return Ok(()),
                Err(SettleFailure::Refused(error)) => return Err(error),
                Err(SettleFailure::Retry) => settling.late(),
            }
            // A shutdown ends the longer wait, so keep a floor.
            sleep(RETRY.0).await;
            let _ = timeout(wait, tasks.stopped()).await;
            wait = longest.min(wait * 2);
        }
    };
    let result = tokio::select! {
        biased;
        result = attempts => result,
        () = tasks.ended() => {
            reconcile(&settling.log, &hold, actual, "stopped");
            return;
        }
    };
    let late = settling.done(result);
    match result {
        Ok(()) if late => {
            (settling.log)(&format!("Budget hold {} has settled", hold.attempt.0));
        }
        Ok(()) => {}
        Err(_) => reconcile(&settling.log, &hold, actual, "refused"),
    }
}
