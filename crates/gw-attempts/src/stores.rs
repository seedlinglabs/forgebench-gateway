//! Calls that the shared store traits don't have yet. INTERFACE_NOTES.md proposes them for
//! `gw-types`. This file then goes away and nothing else changes.

use gw_store_local::{MemoryMinutes, SqliteMinutes};
use gw_store_sqlite::{SettleError, SqliteBudget};
use gw_store_valkey_money::ValkeyBudgets;
use gw_types::{BoxFuture, BudgetStore, Hold, MinuteAnswer, MinuteStore, StoreError, Units};

/// Minute limits with a direct charge.
pub trait MinuteLimits: MinuteStore {
    /// Hold and commit in one write, for a call that no budget has to accept.
    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>>;
}

impl MinuteLimits for MemoryMinutes {
    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(std::future::ready(MemoryMinutes::charge(self, client, alias, tokens)))
    }
}

impl MinuteLimits for SqliteMinutes {
    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(SqliteMinutes::charge(self, client, alias, tokens))
    }
}

/// Why a settlement has no result.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettleFailure {
    /// Unavailable or busy. The hold is still there, or this very settlement was already
    /// recorded. Repeating it is safe.
    Retry,
    /// The ledger answered and contradicts the hold. Repeating it can't help.
    Refused(StoreError),
}

/// A ledger that is told when the usage of a send is unknown.
pub trait Ledger: BudgetStore {
    /// The hold stays pending and will not be settled by this gateway. Never changes a balance.
    fn leave_pending<'a>(&'a self, _hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// [`BudgetStore::settle`], with an error that says whether to try again.
    fn try_settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), SettleFailure>> {
        Box::pin(async move {
            self.settle(hold, actual).await.map_err(|error| match error {
                StoreError::Unavailable => SettleFailure::Retry,
                error => SettleFailure::Refused(error),
            })
        })
    }
}

impl Ledger for SqliteBudget {
    fn try_settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), SettleFailure>> {
        Box::pin(async move {
            SqliteBudget::try_settle(self, hold, actual).await.map_err(|error| match error {
                SettleError::Refused(error) => SettleFailure::Refused(error),
                SettleError::Busy | SettleError::Unknown => SettleFailure::Retry,
            })
        })
    }
}

impl Ledger for ValkeyBudgets {
    fn leave_pending<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(ValkeyBudgets::leave_pending(self, hold))
    }
}
