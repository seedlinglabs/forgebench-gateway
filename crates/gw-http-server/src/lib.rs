//! The HTTP/1.1 server: strict framing, TLS, limits, a graceful stop, and the bridge to the Python
//! gateway.

#![forbid(unsafe_code)]

mod adapt;
mod bridge;
mod config;
mod conn;
mod framing;
mod head;
mod io;
mod routes;
mod server;
pub mod tls;
mod types;

pub use crate::adapt::{WholeBody, refuse_body};
pub use crate::bridge::{Bridge, Exposed};
pub use crate::config::{Config, Log};
pub use crate::routes::versioned;
pub use crate::server::{Readiness, Report, Server, Stop, raise_descriptor_limit, stop_on_signals};
pub use crate::types::{BodyError, Exchange, Service};
