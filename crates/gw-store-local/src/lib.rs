//! Limits and replay kept on one host.
//!
//! - [`MemoryMinutes`]: rolling minutes in this process, for the whole app or per
//!   client, client and model, team, and team and model.
//! - [`SqliteMinutes`]: the same windows in one SQLite file, shared with Python.
//! - [`SqliteReplay`]: idempotent replay in one SQLite file, shared with Python.
//! - [`SlotDirectory`]: what a Python slot directory was set up for. Read only.
//! - [`RateHeaders`]: the `x-ratelimit-*` response headers.
//!
//! Every answer, stored row and header equals the Python gateway's. The README lists
//! the few intended differences.

mod database;
mod headers;
mod limits;
mod memory;
mod slots;
mod sqlite_minutes;
mod sqlite_replay;
mod worker;

pub use headers::{RateHeaders, actual_tokens, rate_tokens};
pub use limits::MinuteLimits;
pub use memory::{MemoryHold, MemoryMinutes, Verdict};
pub use slots::SlotDirectory;
pub use sqlite_minutes::SqliteMinutes;
pub use sqlite_replay::{ReplayCapacity, SqliteReplay};

use std::sync::Arc;

/// Told about a write that was lost after its caller had gone. An operator must act on
/// it, so log it as an error. The text holds no client data.
pub type Report = Arc<dyn Fn(&'static str) + Send + Sync>;
