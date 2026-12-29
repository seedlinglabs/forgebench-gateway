//! Client keys and budgets in SQLite. Same schema and files as the Python gateway,
//! so both can run on one host at once. See README.md.
#![forbid(unsafe_code)]

mod budget;
pub mod calendar;
mod files;
mod grants;
mod keys;
mod ledger;
pub mod reconcile;
mod running;
mod text;

pub use budget::{OperationWrite, SettleError, SqliteBudget};
pub use files::{prepare_budget_db, provision_budget_db};
pub use grants::{ClientAccess, KeyInfo, LeasedKeys, MemoryKeys, digest, registration_digest};
pub use keys::{KeyRegistry, SqliteKeys};
pub use ledger::{LedgerError, ScopeCap, check_ledger};

/// Why a key or registry operation failed. The text never contains a key, client or path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyError {
    /// The caller asked for something that is not allowed.
    Invalid(&'static str),
    /// The registry can't be read or written now. A write may or may not have happened.
    Unavailable,
}
impl std::fmt::Display for KeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(why) => f.write_str(why),
            Self::Unavailable => f.write_str("Client key registry unavailable"),
        }
    }
}
impl std::error::Error for KeyError {}
impl From<rusqlite::Error> for KeyError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Unavailable
    }
}
impl From<std::io::Error> for KeyError {
    fn from(_: std::io::Error) -> Self {
        Self::Unavailable
    }
}
