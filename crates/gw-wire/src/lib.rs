//! Reads what clients and providers send: bytes in, facts out. No I/O.
//!
//! | Module | Holds |
//! | --- | --- |
//! | [`sse`] | Splits an event stream, cut anywhere, into whole events |
//! | [`aws`] | AWS binary event streams |
//! | [`observe`] | How a reply ended, and whether its usage may be charged |
//! | [`usage`] | Counters of Messages and Responses |
//! | [`contract`] | Holds a Chat stream back until it has content the client asked for |
//! | [`views`] | The text of a Messages or Responses request, for sizing |
//! | [`multipart`] | Uploads. Files are slices of the body |
//! | [`regex`] | Whether a pattern in a tool schema is valid |
//! | [`text`] | String ends in JSON that was checked before |
#![forbid(unsafe_code)]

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
