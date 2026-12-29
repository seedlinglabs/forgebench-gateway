//! Minute limits, concurrency slots and idempotent replay, shared with the Python gateway.
//!
//! Every store runs one Lua script per operation through [`Scripts`]. The scripts, key names,
//! policy digests and stored text are the Python gateway's, so both can use one namespace.
//! An answer is either certain or [`StoreError::Unavailable`]. After `Unavailable` the write
//! may have happened, and nothing here compensates for it.
//!
//! Operations run in their own Tokio task, so a dropped caller never abandons a command half
//! way. If a grant is confirmed but its caller has gone, the grant is returned.
#![forbid(unsafe_code)]

mod detached;
pub mod memory;
pub mod minutes;
pub mod pyjson;
pub mod replay;
pub mod script;
pub mod slots;
pub mod types;

pub use memory::{MemoryReplay, MemorySlots};
pub use minutes::{MinuteConfig, ValkeyMinutes};
pub use replay::{MarkerCounts, ValkeyReplay};
pub use script::{Reply, Script, ScriptError, Scripts};
pub use slots::{SlotConfig, ValkeySlots};
pub use types::*;

use sha2::{Digest, Sha256};

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let digit = |n: u8| char::from(DIGITS[usize::from(n)]);
    bytes.iter().flat_map(|b| [digit(b >> 4), digit(b & 15)]).collect()
}

fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

fn random<const N: usize>() -> Result<[u8; N], StoreError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Unavailable)?;
    Ok(bytes)
}

/// Python's `not text.strip()`. It also counts four control characters as whitespace.
fn blank(text: &str) -> bool {
    text.chars().all(|c| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// A key prefix with the namespace as hash tag. Encoded, so braces cannot collide.
fn tagged(kind: &str, namespace: &str) -> Result<String, ConfigError> {
    if blank(namespace) {
        return Err(ConfigError("Expected a nonempty namespace"));
    }
    Ok(format!("forgebench:{kind}:v1:{{{}}}", hex(namespace.as_bytes())))
}
