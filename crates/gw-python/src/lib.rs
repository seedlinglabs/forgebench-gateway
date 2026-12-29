//! The native gateway's provider senders inside a Python process.
//!
//! Python prepares a request, and this sends it with the same crates as the standalone gateway.
//! It decides nothing about access, money or audit. [`engine`] owns the runtime and the
//! connections, [`call`] runs one request, [`ready`] wakes the event loop, and `python` is the
//! only module that touches Python objects.
#![forbid(unsafe_code)]

pub mod call;
pub mod engine;
mod python;
pub mod ready;

pub use python::forgebench_gateway_native;
