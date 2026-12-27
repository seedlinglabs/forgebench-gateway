//! Stored OpenAI Responses: create, continue, read and delete.
//!
//! A client gets a random handle, never the provider's ID. The record behind it is encrypted,
//! belongs to one generation of one client key, and lives in the budget's SQLite file. Creating
//! it and settling its cost are one transaction. Python and this crate can share the file.
//!
//! [`StoredResponses`] is the whole interface. See README.md for its place in the pipeline.

mod contract;
mod fernet;
mod headers;
mod history;
mod json;
mod reply;
mod service;
mod store;
mod upstream;

pub use contract::strict_object as parse_body;
pub use service::{CREATE, Duty, Log, OpenError, Parts, RESOURCE, Reply, StoredResponses};
pub use upstream::{PostOnly, StoredClient, Verb};
