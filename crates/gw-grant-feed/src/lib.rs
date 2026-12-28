//! Client grants that a trusted control plane keeps current, so that no request has to ask for them.
//!
//! [`Grants`] is the [`gw_types::KeyStore`] that requests use. [`Feed`] is the private listener that
//! changes it. README.md has the wire format and the reasons.

#![forbid(unsafe_code)]

mod feed;
mod grants;
mod http;
mod table;
mod wire;

pub use feed::{Feed, Limits, Listen, Log, Options, Ready, Running};
pub use grants::{Applied, Grants, Refusal, Status};
pub use table::{Built, Set};
pub use wire::{Change, Snapshot, read_change, read_snapshot};
