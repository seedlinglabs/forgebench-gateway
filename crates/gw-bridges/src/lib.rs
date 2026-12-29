//! Serve clients of other APIs from any Chat provider.
//!
//! | Client speaks | Request | Reply |
//! | --- | --- | --- |
//! | Anthropic Messages | [`messages_to_chat`], [`require_preserved`] | [`MessagesStream`], [`chat_to_message`] |
//! | Google `v1beta` | [`google::google_to_chat`] | [`GoogleStream`], [`chat_to_google`] |
//!
//! A request becomes an ordinary Chat request for the alias. The Chat translator of the target
//! takes it from there. On the way back, the converter comes after the usage observer and the
//! tool check, and before the client: see [`Convert`].
//!
//! What a bridge can't express, it refuses, with the same text as the Python gateway.
#![forbid(unsafe_code)]

mod errors;
pub mod google;
mod google_reply;
mod messages;
mod messages_reply;
mod stage;
mod tree;

pub use errors::messages_error;
pub use google_reply::{GoogleStream, chat_to_google};
pub use messages::{TOOL_ERROR_PREFIX, messages_to_chat, require_preserved};
pub use messages_reply::{MessagesStream, Offered, chat_to_message};
pub use stage::{BridgedReader, Broken, Client, Convert, bridge};
