//! Section 9: the parts of policy, pools and prices that more than one crate needs.
//!
//! `Config`, `AccessPolicy`, `Pool` and `Lease` live in the policy crates, because Rust
//! allows inherent methods only in the crate that defines a type. See `CHANGES.md`.

use crate::{Call, GatewayError, Outcome, Units};
use std::fmt;
use std::time::Duration;

/// A setting that stops startup. The text names the setting and never its value.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ConfigError {}

/// Time, so that tests can control it.
pub trait Clock: Send + Sync {
    /// Never goes back. The start is arbitrary.
    fn mono(&self) -> Duration;
    /// Unix seconds.
    fn wall(&self) -> f64;
}

/// The real clocks.
#[derive(Clone, Copy, Debug)]
pub struct SystemClock {
    start: std::time::Instant,
}

impl SystemClock {
    /// `mono` counts from here.
    pub fn new() -> Self {
        Self { start: std::time::Instant::now() }
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn mono(&self) -> Duration {
        self.start.elapsed()
    }
    fn wall(&self) -> f64 {
        let now = std::time::SystemTime::now();
        now.duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
    }
}

/// Why no replica of a pool can take a call.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PoolRefusal {
    /// All replicas failed recently.
    Cooling {
        /// Seconds.
        retry_after: u64,
    },
    /// All replicas are at their concurrency limit.
    Busy,
    /// All replicas are at a minute limit.
    RateLimited {
        /// Seconds.
        retry_after: u64,
    },
    /// The call alone is above every token limit per minute.
    RequestTooLarge,
    /// The input is above every `max_input_tokens`.
    InputTooLarge,
}

/// What a finished call costs.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Charge {
    /// Settle with this amount.
    Exact(Units),
    /// The proof is not enough. Keep the hold.
    Pending,
}

/// The web searches that a stream had shown when it broke off.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Searched {
    /// Paid ones that began.
    pub searches: u64,
    /// The most input tokens that the model can have read at once, if the stream tells.
    pub read: Option<u64>,
}

/// One price from the policy file.
pub trait Price: Send + Sync {
    /// Upper bound before the send. An error refuses the call.
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError>;
    /// Amount after the send.
    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge;
    /// The most that a stream can have cost which broke off after web searches. `None` if that is
    /// no more than its estimate, or if nobody knows.
    fn most_after(&self, _call: &Call, _seen: Searched) -> Option<Units> {
        None
    }
    /// The provider doesn't charge for this kind of call, so it needs no budget.
    fn is_free(&self, _call: &Call) -> bool {
        false
    }
    /// What the operator must know about this charge, without a leading capital. The attempt's ID
    /// goes in front of it in the log.
    fn remark(
        &self,
        _call: &Call,
        _hold: Units,
        _outcome: &Outcome,
        _charge: Charge,
    ) -> Option<String> {
        None
    }
    /// An amount as a client may read it.
    fn show(&self, amount: Units) -> String {
        format!("{amount} units")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_clock_moves_forward() {
        let clock = SystemClock::new();
        assert!(clock.mono() <= clock.mono());
        assert!(clock.wall() > 1.7e9);
    }
}
