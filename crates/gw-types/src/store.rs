//! Section 8, second half: what every store must offer.
//!
//! A store answers "certain" or "unavailable". A timeout is always
//! [`StoreError::Unavailable`], because the write may have happened. Callers never
//! compensate for an unavailable answer.

use crate::{BoxFuture, Caller, Shortage, Units};
use bytes::Bytes;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

/// Why a store did not do what was asked.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum StoreError {
    /// A cap would be passed. Nothing was held.
    Exceeded(Shortage),
    /// The same attempt exists with other terms.
    Conflict,
    /// The attempt or record does not exist.
    Missing,
    /// An amount is outside the store's range.
    Overflow,
    /// No certain answer. The write may have happened.
    Unavailable,
    /// Only from [`BudgetStore::reserve`]. Certain: nothing was held, only because the ID names
    /// another UTC day than the store's clock, which is here in seconds since 1970. An ID from
    /// [`BudgetStore::new_attempt_at`] fits.
    WrongDay(u64),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Exceeded(_) => "limit exceeded",
            Self::Conflict => "conflicting terms",
            Self::Missing => "record not found",
            Self::Overflow => "amount out of range",
            Self::Unavailable => "store unavailable",
            Self::WrongDay(_) => "attempt of another day",
        })
    }
}
impl std::error::Error for StoreError {}

/// `YYYY-MM:DD:HEX32` for Valkey, `HEX32` for SQLite. Unique per send.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct AttemptId(pub String);

/// The spending limits of one scope.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Cap {
    /// Exact stored scope name.
    pub scope: String,
    /// Limit per UTC day.
    pub daily: Option<Units>,
    /// Limit per UTC month.
    pub monthly: Option<Units>,
}

/// One amount held for one send.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Hold {
    /// The send.
    pub attempt: AttemptId,
    /// Amount held until settlement.
    pub estimate: Units,
    /// Every scope it counts against.
    pub caps: Arc<[Cap]>,
}

/// The state of one cap in one period.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Balance {
    /// The limit.
    pub cap: Units,
    /// Settled amounts.
    pub committed: Units,
    /// Amounts still held.
    pub pending: Units,
    /// `cap - committed - pending`. Negative after a settlement above its estimate.
    pub remaining: i128,
}

/// Why a settlement has no result. Unlike [`StoreError`], it says whether to try again.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SettleFailure {
    /// Unavailable or busy. The hold is still there, or this very settlement was already
    /// recorded. The same call can be repeated and can't charge twice.
    Retry,
    /// The ledger answered and contradicts the hold. Repeating the call can't help.
    Refused(StoreError),
}

/// Durable spending limits.
pub trait BudgetStore: Send + Sync {
    /// A fresh ID for one send.
    fn new_attempt(&self) -> AttemptId;
    /// The same by the store's own clock, after [`StoreError::WrongDay`]. Only for stores whose IDs
    /// name a day.
    fn new_attempt_at(&self, _now: u64) -> AttemptId {
        self.new_attempt()
    }
    /// `Ok(false)` is a replay of the same terms. Treat it as 409.
    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>>;
    /// Replace the hold with the actual amount.
    fn settle<'a>(&'a self, hold: &'a Hold, actual: Units)
    -> BoxFuture<'a, Result<(), StoreError>>;
    /// [`settle`](Self::settle), with an error that says whether to try again. Override it in a
    /// store whose [`StoreError::Unavailable`] can also be a contradiction.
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
    /// This gateway won't settle the hold, because its usage is unknown. Never changes a balance.
    /// From here on the hold isn't a running request any more, so nobody is told to wait for it.
    fn leave_pending<'a>(&'a self, _hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    /// Keep the provider's request ID beside a hold, which may still be running. Best effort.
    /// Never changes a balance.
    fn note_request<'a>(
        &'a self,
        hold: &'a Hold,
        provider: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, ()>;
    /// (period, balance) for the current UTC day and month.
    fn balances<'a>(
        &'a self,
        caps: &'a [Cap],
    ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>>;
    /// Settle what is known, report the rest. Called once at shutdown.
    fn close(&self, limit: Duration) -> BoxFuture<'_, ()>;
}

/// Requests and tokens per rolling minute.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, Default)]
pub struct Bounds {
    /// Requests per minute.
    pub rpm: Option<u64>,
    /// Tokens per minute.
    pub tpm: Option<u64>,
}

/// Current use of one minute limit.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Window {
    /// The limit.
    pub bounds: Bounds,
    /// Requests in the window.
    pub requests: u64,
    /// Tokens in the window.
    pub tokens: u64,
}

/// Names one minute hold in its store.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct MinuteReceipt(pub String);

/// The answer to [`MinuteStore::hold`].
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum MinuteAnswer {
    /// There is room.
    Held {
        /// `None` if no limit applies to this caller.
        receipt: Option<MinuteReceipt>,
        /// For the rate limit headers.
        windows: Vec<Window>,
    },
    /// A limit is reached.
    Refused {
        /// Seconds. `None` if waiting can't help.
        retry_after: Option<u64>,
        /// For the rate limit headers.
        windows: Vec<Window>,
    },
}

/// Rolling minute limits.
pub trait MinuteStore: Send + Sync {
    /// Hold one request and an estimate of tokens.
    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>>;
    /// Hold and commit at once, for a call that no budget has to accept. As from
    /// [`hold`](Self::hold), [`StoreError::Missing`] means that this caller has no limit at all,
    /// which is a 403. Stores should override this with a single write.
    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        Box::pin(async move {
            let answer = self.hold(client, alias, tokens).await?;
            if let MinuteAnswer::Held { receipt: Some(receipt), .. } = &answer {
                self.commit(receipt).await.map_err(|_| StoreError::Unavailable)?;
            }
            Ok(answer)
        })
    }
    /// The budget accepted the call. The hold becomes a charge. [`StoreError::Missing`] is a
    /// lost hold here, which is a 503.
    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>>;
    /// The budget refused the call. Give the hold back.
    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>>;
    /// Replace the estimate. Never moves the deadline.
    fn settle<'a>(
        &'a self,
        receipt: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>>;
}

/// Names one concurrency slot in its store.
#[derive(PartialEq, Eq, Debug)]
#[must_use = "release the slot"]
pub struct SlotTicket(pub String);

/// Concurrency limits.
pub trait SlotStore: Send + Sync {
    /// `Ok(None)` means full.
    fn acquire<'a>(
        &'a self,
        client: &'a str,
    ) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>>;
    /// Give the slot back.
    fn release(&self, ticket: SlotTicket) -> BoxFuture<'_, ()>;
}

/// A finished reply kept for a repeated request.
#[derive(Clone, PartialEq, Eq)]
pub struct StoredReply {
    /// Status.
    pub status: u16,
    /// Content type.
    pub mime: String,
    /// Exact body.
    pub body: Bytes,
}

impl fmt::Debug for StoredReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredReply")
            .field("status", &self.status)
            .field("mime", &self.mime)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// Exclusive ownership of one idempotency key. End it with [`ReplayStore::end`].
#[derive(PartialEq, Eq, Debug)]
#[must_use = "an open claim blocks every repeat of the request"]
pub struct Claim {
    /// Scope and key, as the store names them.
    pub key: [u8; 64],
    /// This claim's random owner.
    pub owner: [u8; 32],
    /// SHA-256 of the request.
    pub fingerprint: [u8; 32],
}

/// The answer to [`ReplayStore::claim`].
#[derive(PartialEq, Eq, Debug)]
pub enum ClaimAnswer {
    /// First use. The caller must run the request.
    Claimed(Claim),
    /// Finished before.
    Replay(StoredReply),
    /// Python's four conflict codes and the 503.
    Refused {
        /// 409, 422 or 503.
        status: u16,
        /// Machine-readable code.
        code: &'static str,
        /// Text for the client.
        message: &'static str,
    },
}

/// How a claim ends.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ClaimEnd {
    /// Nothing was sent. The key may be used again.
    Release,
    /// The provider may have acted. Later uses are refused.
    Uncertain,
    /// Finished, but the reply can't be replayed.
    CompleteWithoutReply,
    /// Finished with a reply to replay.
    Complete(StoredReply),
}

/// Idempotency.
pub trait ReplayStore: Send + Sync {
    /// `scope` is `client:ID`, or `single` for the shared token.
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        fingerprint: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>>;
    /// End a claim.
    fn end(&self, claim: Claim, end: ClaimEnd) -> BoxFuture<'_, Result<(), StoreError>>;
}

/// Client credentials.
pub trait KeyStore: Send + Sync {
    /// `Ok(None)` is 401. `Err` is 503. Must see a committed revocation on the next call.
    fn lookup<'a>(
        &'a self,
        digest: &'a [u8; 32],
    ) -> BoxFuture<'a, Result<Option<Caller>, StoreError>>;
    /// True for leased grants. The pipeline then looks up again after the upload.
    fn recheck_after_upload(&self) -> bool {
        false
    }
}
