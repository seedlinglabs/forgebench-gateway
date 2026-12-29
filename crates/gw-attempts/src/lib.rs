//! From an authorised request to a settled one: limits, sending, retries, streams and replies.
//!
//! [`Attempts::serve`] is the whole interface for ordinary routes. Its order never changes:
//! claim, slot, translation, replica, minutes, budget, send, settlement, tool checks and
//! conversion, answer. docs/architecture.md says what each ending does to the hold.
//!
//! Three types keep money safe:
//!
//! - [`Held`] is one admitted send. Finishing takes it by value, so it can't end twice. Dropping
//!   it settles it in the background, so it can't be forgotten.
//! - `proof.rs` is the only place that turns an event into a charge.
//! - A stream's settlement comes before the bytes that end it.
#![forbid(unsafe_code)]

mod admission;
mod cuts;
mod gateway;
mod guards;
mod hints;
mod late;
mod live;
mod partial;
mod proof;
mod reply;
mod tasks;
mod watch;

pub use admission::{Admitter, Budget, Counters, Counts, Held, OnSettled, Settled, Unsettled};
pub use gateway::{
    Attempts, Filled, Idempotency, Job, LocalAnswer, LocalReplies, Parts, Recheck, Route, Served,
    Settings, Upstream,
};
pub use hints::ClientHints;
pub use partial::ReadOn;
pub use proof::{outcome_of_abandoned, outcome_of_error};
pub use reply::{Plain, Shape, fingerprint};
pub use tasks::Log;
