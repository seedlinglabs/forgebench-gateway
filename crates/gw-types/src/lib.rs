//! Types and traits that every other crate uses.
//!
//! Data, traits, and the little logic that has to be the same everywhere. It opens no socket and
//! no file. Everything but [`text`] is re-exported at the root: use `gw_types::Call`.
#![forbid(unsafe_code)]

mod admission;
mod call;
mod client;
mod core;
mod error;
mod http;
mod mask;
mod policy;
mod shortage;
mod store;
pub mod text;
mod translate;
mod unicode;

pub use crate::admission::*;
pub use crate::call::*;
pub use crate::client::*;
pub use crate::core::*;
pub use crate::error::*;
pub use crate::http::*;
pub use crate::mask::mask;
pub use crate::policy::*;
pub use crate::shortage::*;
pub use crate::store::*;
pub use crate::translate::*;
pub use gw_json::{
    Body, JsonError, JsonText, MAX_JSON_DEPTH, Number, PyStyle, Splice, Value, py_dumps,
};
