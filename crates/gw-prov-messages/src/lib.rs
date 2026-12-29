//! Anthropic Messages in its own format, and tool permission checks on Messages and Chat replies.
//!
//! | Module | Replaces in Python |
//! | --- | --- |
//! | `native`, `headers`, `alias` | `providers/anthropic_messages.py` |
//! | `hide` | nothing: Python shows errors inside a 2xx as they are |
//! | `customer` | `providers/customer_messages.py` |
//! | `checked`, `checked_messages` | `providers/checked_messages.py` |
//! | `checked`, `checked_chat` | `providers/checked_chat_stream.py` |
//! | `sizing` | the Messages part of `Call.from_request` and `full_input_tokens` |
//!
//! Requests are spliced: the client's text goes on as it is, with another model name. That holds
//! for every request, attachments included.
//!
//! # How to drive a stream
//!
//! 1. Send no status until a stage has written something, or has ended. An error before that is
//!    an ordinary error response, unless its code is `upstream_stream_failed` or
//!    `tool_response_blocked`: a check reports in the stream, so go on with step 3.
//! 2. `feed` can write and fail in the same call. What it wrote is safe, so send it.
//! 3. After a failure, a check still wants the usage. Read on for as long as
//!    [`TailBudget`](gw_wire::sse::TailBudget) allows and keep calling `feed`. Nothing is written.
//!    If the body ends meanwhile, call `finish`.
//! 4. Call `failure` and send what it wrote. If it wrote nothing, cut the connection. Otherwise
//!    end the response properly.
//! 5. Call `finish` once more. It writes nothing and returns the [`Outcome`](gw_types::Outcome).

#![forbid(unsafe_code)]

mod alias;
mod checked;
mod checked_chat;
mod checked_messages;
mod checked_responses;
mod closing;
mod customer;
mod encoding;
mod headers;
mod hide;
mod json;
mod native;
mod sizing;
mod unprintable;

pub use checked_chat::{check_chat_reply, check_chat_stream, check_customer_chat_reply};
pub use checked_messages::{
    check_count_reply, check_messages_reply, check_messages_stream, request_tools,
};
pub use checked_responses::{
    check_responses_reply, check_responses_stream, responses_request_tools,
};
pub use customer::CustomerMessages;
pub use headers::{require_customer_messages, require_plain_messages};
pub use native::AnthropicMessages;
pub use sizing::deployment_input_tokens;

use gw_types::{Operation, Registry};

/// Add this crate's three pairs. False if one of them was taken.
#[must_use]
pub fn register(registry: &mut Registry) -> bool {
    let messages = AnthropicMessages::MESSAGES;
    let counting = AnthropicMessages::COUNT_TOKENS;
    let mut fresh = registry.insert(native::FAMILY, Operation::Messages, Box::new(messages));
    fresh &= registry.insert(native::FAMILY, Operation::CountTokens, Box::new(counting));
    fresh & registry.insert(customer::FAMILY, Operation::Messages, Box::new(CustomerMessages))
}
