//! The client that sends requests to AI providers.
//!
//! It answers one question that decides every charge: can a byte of this request have reached
//! the provider? [`AttemptCx::sent`] turns to [`Sent::Maybe`] before the first attempt to write
//! a request byte and never goes back. Name lookup, TCP, the proxy's `CONNECT` and the TLS
//! handshake come before that point, so their failures prove that nothing was sent.
//!
//! A request is written at most once. Only connecting is ever tried again.
//!
//! ```no_run
//! # async fn f(out: gw_types::Outbound, target: gw_types::Target) -> Result<(), Box<dyn std::error::Error>> {
//! use gw_http_client::{Client, Options, read_all};
//! use gw_types::{AttemptCx, ProviderClient};
//!
//! let client = Client::new(Options::from_env(std::env::vars())?)?;
//! let cx = AttemptCx::new(tokio::time::Instant::now() + target.timeout);
//! let mut reply = client.send(out, &target, &cx).await?;
//! let body = read_all(&mut *reply.body, 64 << 20).await?;
//! # Ok(()) }
//! ```
//!
//! [`AttemptCx::sent`]: gw_types::AttemptCx::sent
//! [`Sent::Maybe`]: gw_types::Sent::Maybe
#![forbid(unsafe_code)]

mod body;
mod client;
mod dial;
mod errors;
mod evidence;
mod inflate;
mod pool;
mod proxy;
mod tls;
mod url;
mod wire;

pub use body::read_all;
pub use client::{Answer, Client, Limits, LostEvents, Method, ObjectRequest, Options, Refusal};
pub use errors::{
    MAX_ERROR_BODY, provider_error, public_retry_after, retry_delay, stream_error, too_busy,
};
pub use proxy::Proxies;
pub use tls::Trust;
