//! The OpenAI Responses API of the native gateway.
//!
//! [`register`] adds a [`Responses`] translator for each pair in [`PAIRS`]. It checks that a
//! request is stateless text, cleans what SDKs send back, sizes it and splices it. Its readers
//! turn replies and event streams back and decide whether usage may be charged.
//!
//! ```
//! use gw_types::{Family, Operation, Registry};
//! let mut table = Registry::new();
//! assert!(gw_prov_responses::register(&mut table));
//! assert!(table.get(Family("xai"), Operation::Responses).is_some());
//! ```
//!
//! No key, prompt or encrypted reasoning is in any error from here. Errors of the provider client
//! are made elsewhere: pass them through [`Responses::withhold`].
#![forbid(unsafe_code)]

mod compaction;
mod customer;
mod json;
mod mask;
mod reply;
mod request;
mod rules;
mod size;
mod stream;
mod tools;

pub use request::Responses;

use gw_types::{Family, Operation, Registry};

/// Every family and operation this crate serves.
pub const PAIRS: [(Family, Operation); 8] = [
    (request::OPENAI, Operation::Responses),
    (request::OPENAI, Operation::InputTokens),
    (request::OPENAI, Operation::Compact),
    (request::AZURE, Operation::Responses),
    (request::OPENROUTER, Operation::Responses),
    (request::XAI, Operation::Responses),
    (request::MANTLE, Operation::Responses),
    (request::CUSTOMER, Operation::Responses),
];

/// Add all translators. False if one of the pairs was already taken.
#[must_use]
pub fn register(table: &mut Registry) -> bool {
    let add = |(family, op)| {
        Responses::new(family, op).is_some_and(|t| table.insert(family, op, Box::new(t)))
    };
    PAIRS.into_iter().map(add).fold(true, |all, added| all & added)
}
