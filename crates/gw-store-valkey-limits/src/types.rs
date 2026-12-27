//! Stand-ins for `gw-types`, with the names and shapes of INTERFACES.md section 8.
use bytes::Bytes;
use std::{fmt, future::Future, pin::Pin, time::Duration};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum StoreError {
    Exceeded,
    Conflict,
    /// The caller has no configured limit. Answer 403.
    Missing,
    Overflow,
    Unavailable,
}

/// A refused configuration. The text never contains a configured value.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ConfigError(pub &'static str);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ConfigError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bounds {
    pub rpm: Option<u64>,
    pub tpm: Option<u64>,
}

/// One applicable window before the proposed charge.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Window {
    pub bounds: Bounds,
    pub requests: u64,
    pub tokens: u64,
}

/// Opaque. Pass it back to the store that issued it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MinuteReceipt(pub String);

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum MinuteAnswer {
    /// Without a receipt nothing was charged, because no window has a bound.
    Held { receipt: Option<MinuteReceipt>, windows: Vec<Window> },
    /// `None` means waiting for the next minute does not help.
    Refused { retry_after: Option<u64>, windows: Vec<Window> },
}

pub trait MinuteStore: Send + Sync {
    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>>;
    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>>;
    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>>;
    /// Replace the estimate. Never moves the deadline.
    fn settle<'a>(&'a self, receipt: &'a MinuteReceipt, actual: u64)
    -> BoxFuture<'a, Result<(), StoreError>>;
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SlotTicket(pub String);

pub trait SlotStore: Send + Sync {
    /// `Ok(None)` means full.
    fn acquire<'a>(&'a self, client: &'a str) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>>;
    fn release<'a>(&'a self, ticket: SlotTicket) -> BoxFuture<'a, ()>;
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StoredReply {
    pub status: u16,
    pub mime: String,
    pub body: Bytes,
}

/// Permission to send once. If it is lost, the key stays claimed until an operator reconciles it.
#[derive(PartialEq, Eq, Debug)]
#[must_use]
pub struct Claim {
    pub key: [u8; 64],
    pub owner: [u8; 32],
    pub fingerprint: [u8; 32],
}

#[derive(PartialEq, Eq, Debug)]
pub enum ClaimAnswer {
    Claimed(Claim),
    Replay(StoredReply),
    Refused { status: u16, code: &'static str, message: &'static str },
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ClaimEnd {
    /// Proof that nothing was sent. The key can be used again.
    Release,
    Uncertain,
    CompleteWithoutReply,
    Complete(StoredReply),
}

pub trait ReplayStore: Send + Sync {
    /// `scope` is `client:ID`, or `single` for the shared token.
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        fingerprint: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>>;
    fn end<'a>(&'a self, claim: Claim, end: ClaimEnd) -> BoxFuture<'a, Result<(), StoreError>>;
}

pub trait Clock: Send + Sync {
    fn mono(&self) -> Duration;
    fn wall(&self) -> f64;
}
