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
//! [`release`] is the other half: a reservation whose reply was lost, for a request that was then
//! refused and never sent.
//!
//! Creating a stored response is the exception: its handle becomes active in the settling
//! transaction. It uses `SqliteBudget::settle_operation` and never comes here.

use crate::tasks::{Log, Tasks};
use gw_types::{BudgetStore, Hold, SettleFailure, StoreError, Units};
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
    store: Arc<dyn BudgetStore>,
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

async fn repeat(tasks: Tasks, store: Arc<dyn BudgetStore>, hold: Hold, settling: Arc<Settling>) {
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
        Err(_) => {
            reconcile(&settling.log, &hold, actual, "refused");
            let _ = store.leave_pending(&hold).await;
        }
    }
}

/// Releases that may wait at once. A longer outage leaves the rest to the operator.
const RELEASES: usize = 10_000;
/// How long a release is tried, and the longest wait between two tries. Ten thousand of them then
/// ask 330 times a second at most.
const RELEASE: (Duration, Duration) = (Duration::from_secs(600), Duration::from_secs(30));

/// Give back a hold that may exist, for a request that was refused and never sent. Without this it
/// would block the customer's budget until somebody reconciles it.
///
/// The reservation can still be on its way: a store that was stopped reads what its closed
/// connections had sent once it goes on. So "missing" is no end. The same reservation is made again, by
/// the same rules and under the same limits, and then settled at zero. After that the ledger knows
/// the attempt, and answers every later copy with "replay" without holding anything. An attempt ID
/// is random and used for one request, so nobody else's hold can be meant. Every step can be
/// repeated if its reply is lost.
///
/// The caller has already logged the attempt. If this ends without success, that line stands.
pub(crate) fn release(tasks: &Tasks, log: &Log, store: Arc<dyn BudgetStore>, hold: Hold) {
    let Some(place) = tasks.release_place(RELEASES) else {
        tasks.spawn(async move {
            let _ = store.leave_pending(&hold).await;
        });
        return;
    };
    let (own, log) = (tasks.clone(), log.clone());
    tasks.spawn_settlement(async move {
        let _place = place;
        let work = tokio::time::timeout(RELEASE.0, give_back(&own, &*store, &hold));
        let given = tokio::select! {
            biased;
            given = work => given.unwrap_or(false),
            () = own.ended() => false,
        };
        if given {
            log(&format!("Budget reservation {} was released", hold.attempt.0));
        } else {
            let _ = store.leave_pending(&hold).await;
        }
    });
}

/// False if the ledger contradicts the hold. Then only a person can tell.
async fn give_back(tasks: &Tasks, store: &dyn BudgetStore, hold: &Hold) -> bool {
    let mut wait = RETRY.0;
    loop {
        {
            let _turn = tasks.release_turn().await;
            match store.try_settle(hold, Units::ZERO).await {
                Ok(()) => return true,
                Err(SettleFailure::Refused(StoreError::Missing)) => match store.reserve(hold).await
                {
                    // It is there now, from this call or from the first one.
                    Ok(_) if store.try_settle(hold, Units::ZERO).await.is_ok() => return true,
                    // It holds nothing now, and there is no time to wait for a latecomer.
                    Err(StoreError::Exceeded(_)) if tasks.stopping() => return false,
                    // No room for it now. The first one would be refused too, but not later.
                    Ok(_) | Err(StoreError::Exceeded(_) | StoreError::Unavailable) => {}
                    // The store's day is another one now. The first one may still come in its own.
                    Err(StoreError::WrongDay(_)) => {}
                    Err(_) => return false,
                },
                Err(SettleFailure::Refused(_)) => return false,
                Err(SettleFailure::Retry) => {}
            }
        }
        sleep(RETRY.0).await;
        let _ = timeout(wait, tasks.stopped()).await;
        wait = RELEASE.1.min(wait * 2);
    }
}
