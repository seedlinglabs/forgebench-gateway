//! Shared Valkey budgets, compatible with the Python gateway's `valkey_budget.py`,
//! `valkey_allowance.py`, `valkey_pipeline.py` and `valkey_report.py`.
//!
//! Both languages run the same Lua scripts on the same keys, fields and attempt IDs, so
//! either can settle what the other reserved. A lost reply is always
//! [`MoneyError::Unavailable`]: the script may have run, and nothing here compensates for it.
#![forbid(unsafe_code)]

mod allowance;
mod client;
mod date;
mod endpoint;
mod ledger;
mod report;
mod resp;
mod running;
mod store;

pub use allowance::{AllowanceBudget, TAG};
pub use client::{Client, ClientError, Lost, Transport};
pub use date::UtcDay;
pub use endpoint::{Address, Endpoint, EndpointError, URL_FIELD, validate_namespace};
pub use ledger::{
    Attempt, BUDGET_SCRIPT, CalendarBudget, Limits, MAX, MoneyError, MonthError, RequestId, SPLIT_SCRIPT, Script,
    Snapshot, provision_month, seal_month,
};
pub use report::{CalendarReport, read_calendar_report};
pub use resp::Reply;
pub use store::{Options, ValkeyBudgets};

use std::io::Write;
use std::sync::Arc;

/// Seconds since 1970 in UTC. Replaced in tests.
pub type Clock = Arc<dyn Fn() -> f64 + Send + Sync>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Level {
    Info,
    Warning,
    Error,
}

/// Receives messages an operator needs to reconcile a ledger. They hold attempt IDs and
/// amounts, never credentials or prompts.
pub type Log = Arc<dyn Fn(Level, &str) + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |elapsed| elapsed.as_secs_f64())
    })
}

pub fn stderr_log() -> Log {
    // `eprintln!` panics when nobody reads stderr any more. A second panic while the first one
    // drops its guards would abort the process and leave every open allowance pending.
    Arc::new(|level, message| {
        let _ = writeln!(std::io::stderr(), "{level:?}: {message}");
    })
}

/// Whitespace as Python's `str.isspace` sees it.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn blank(text: &str) -> bool {
    text.chars().all(py_space)
}
