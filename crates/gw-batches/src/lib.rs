//! Files and batches that belong to one client key. Records are encrypted and live in the spend
//! database, in the tables that the Python gateway uses.
#![forbid(unsafe_code)]

pub mod batches;
mod error;
pub mod files;
mod http;
mod ledger;
#[cfg(feature = "oracle")]
#[doc(hidden)]
pub mod oracle;
pub mod reconcile;
mod request;
mod room;
mod service;
mod store;
mod text;

pub use crate::batches::pricing::Rates;
pub use crate::error::Error;
pub use crate::files::input::{Endpoint, Limits};
pub use crate::http::{Http, Method};
pub use crate::request::{Action, Reply, Request};
pub use crate::service::{Allowed, Batches, Log, ReadBody, RouteSettings, Settings, Stores};
pub use crate::store::{BatchStore, Page};
pub use crate::text::fingerprint;
