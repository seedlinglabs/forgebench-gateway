//! Why a request about a file or batch failed. The client only ever sees a status and its code.

use gw_store_sqlite::{LedgerError, SettleError};
use gw_types::{ErrorKind, GatewayError, StoreError};

/// A failure. It never holds an ID, a path or the provider's words.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Error {
    /// Absent, someone else's, expired or deleted meanwhile. 404 for all of them.
    Unavailable,
    /// Someone was faster, or the file was used before. 409.
    Conflict,
    /// The budget is too small. 429.
    BudgetExceeded,
    /// The budget has no room now, or never has. 429 with the reason.
    Budget(Box<GatewayError>),
    /// The gateway refuses, with this status and perhaps seconds to wait.
    Refused(u16, Option<String>),
    /// The provider answered with an error, or with something that proves nothing.
    Provider(u16),
    /// A store, setting or connection failed. 503. What was written before stays.
    Failed,
}

pub(crate) type Result<T> = std::result::Result<T, Error>;

/// The provider's evidence is missing or contradicts itself. Holds stay.
pub(crate) const EVIDENCE: Error = Error::Refused(502, None);
pub(crate) const INVALID: Error = Error::Refused(400, None);

impl Error {
    /// The status the client gets.
    pub fn status(&self) -> u16 {
        match self {
            Self::Unavailable | Self::Provider(404) => 404,
            Self::Conflict => 409,
            Self::BudgetExceeded | Self::Budget(_) => 429,
            Self::Refused(status, _) => *status,
            Self::Provider(_) => 502,
            Self::Failed => 503,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "batch request failed with {}", self.status())
    }
}
impl std::error::Error for Error {}

pub(crate) fn evidence(valid: bool) -> Result<()> {
    if valid { Ok(()) } else { Err(EVIDENCE) }
}

pub(crate) fn valid(valid: bool) -> Result<()> {
    if valid { Ok(()) } else { Err(INVALID) }
}

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Failed
    }
}
impl From<LedgerError> for Error {
    fn from(_: LedgerError) -> Self {
        // In a batch's own transaction every ledger error is a broken promise, not a decision.
        Self::Failed
    }
}
impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        if matches!(error, StoreError::Exceeded(_)) { Self::BudgetExceeded } else { Self::Failed }
    }
}
impl From<SettleError> for Error {
    fn from(error: SettleError) -> Self {
        StoreError::from(error).into()
    }
}
impl From<GatewayError> for Error {
    /// For errors of the provider client.
    fn from(error: GatewayError) -> Self {
        match (error.kind, error.status) {
            (ErrorKind::Provider, Some(status)) if status >= 400 => Self::Provider(status),
            (ErrorKind::Provider | ErrorKind::ReplyRejected, _) => Self::Provider(502),
            _ => Self::Failed,
        }
    }
}
