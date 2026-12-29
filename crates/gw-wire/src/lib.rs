//! Wire formats of the native gateway: bytes in, facts out. No I/O.
//!
//! | Module | Replaces in Python |
//! | --- | --- |
//! | [`sse`] | `sse_frame.py`, `SseEvents` and `drain_usage_tail` in `providers/streams.py` |
//! | [`aws`] | `EventStreamDecoder` in `providers/streams.py`, `botocore.eventstream` |
//! | [`usage`] | `providers/usage.py`, usage part of `harness_wire.py` |
//! | [`observe`] | `_ObservedStream` and the buffered half of `execute` in `providers/execution.py` |
//! | [`contract`] | `response_contract.py`, `gateway_core/contracts.py` in enforce mode |
//! | [`views`] | sizing views of `harness_wire.py` |
//! | [`text`] | nothing: string ends in JSON that was checked before |
//! | [`multipart`] | `providers/uploads.py`, Starlette's parser |

pub mod arrived;
pub mod aws;
pub mod contract;
mod markers;
pub mod multipart;
pub mod observe;
pub mod regex;
mod scan;
pub mod searches;
pub mod sse;
pub mod text;
pub mod usage;
pub mod views;

/// ASCII whitespace as Python's `bytes.strip()` sees it. Rust leaves out the vertical tab.
pub(crate) fn strip(mut b: &[u8]) -> &[u8] {
    let space = |c: &u8| matches!(c, b' ' | 9..=13);
    while let Some((_, rest)) = b.split_first().filter(|(c, _)| space(c)) {
        b = rest;
    }
    while let Some((_, rest)) = b.split_last().filter(|(c, _)| space(c)) {
        b = rest;
    }
    b
}
