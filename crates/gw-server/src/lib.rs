//! The native gateway: which request goes where, who may send it, and in which order it is checked.
//!
//! [`App`] is the application behind [`gw_http_server::Server`]. [`build`] makes one from a loaded
//! configuration. [`owner`] lists what this process serves itself; everything else goes whole to the
//! Python gateway, if one is attached.
//!
//! The order of checks is a contract: it decides which of two errors a client sees and what is
//! charged. It is written down once, in [`App`]'s pipeline, and `tests/order.rs` compares it with
//! Python.

#![forbid(unsafe_code)]

// release/build.sh sets `forgebench_release`. Such a build can't have the lab's provider switch.
#[cfg(all(feature = "lab", forgebench_release))]
compile_error!("a release build must not have the feature `lab`");

mod answers;
mod app;
mod auth;
mod build;
mod caches;
mod ceiling;
mod checks;
mod failures;
mod feed;
#[cfg(feature = "lab")]
pub mod lab;
mod managed;
// The file that gw-http-client tests.
#[allow(dead_code)]
#[path = "../../gw-http-client/adapters/managed_http.rs"]
mod managed_http;
mod memory;
pub mod owner;
mod reroute;
mod searches;
pub mod serve;
mod shape;
mod translators;
mod valkey;
mod verify;
mod watched;

pub use app::App;
pub use build::{Extras, build};
pub use managed::{Providers, reconcile_batches};
pub use memory::Limits;
pub use reroute::Reroute;
pub use verify::verify;
