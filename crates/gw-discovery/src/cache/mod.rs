//! The two reply caches: buffered text Chat and embeddings from one direct OpenAI target.
//!
//! # What keeps callers apart
//!
//! An entry's key is a SHA-256 over a random value of this cache, the digest of the caller's key,
//! the client ID and the exact request body. So a rotated key, another client and another app each
//! start empty, and nobody can name an entry of theirs. The shared token has no client, so its
//! requests are never cached. Keys and entries never appear in `Debug` output or errors.
//!
//! # One request
//!
//! 1. [`ChatCache::request`] or [`EmbeddingCache::request`], after every check of the request.
//!    `None` means that this request has nothing to do with the cache.
//! 2. Admission. A hit is subject to every limit.
//! 3. `acquire`. A [`Reused::Hit`] is settled with its [`proof`](Reused::proof), free of charge.
//! 4. After a miss, `done` with the reply, but only once its charge is settled. If the request
//!    fails or is cancelled at any point, dropping it wakes whoever waits for it.
//!
//! With `coalesce`, equal requests wait for the first one, up to five seconds and at most half of
//! their time. They never get its error: if it fails, one of them takes over and the others send
//! on their own.

mod chat;
mod embedding;
mod headers;
mod store;
mod walk;

pub use chat::{ChatCache, ChatReuse};
pub use embedding::{EmbeddingCache, EmbeddingReuse};

use bytes::Bytes;
use gw_policy_config::Route;
use gw_types::{Destination, GatewayError, Proof, ReplyHead, Target};
use rand::TryRngCore;
use std::fmt;
use store::Ticket;

/// Settles a request that was cancelled or ran out of time while it waited for another one. It
/// spent nothing, unlike an interrupted send.
pub const CACHE_WAIT_ABANDONED: Proof = Proof::LocalReplay { delivered: 0 };

/// The target whose replies may be reused, or `None`. Pools, Azure and every other provider are
/// never cached.
pub fn cacheable_target(route: &Route) -> Option<&Target> {
    match route {
        Route::Single(target)
            if target.family.0 == "openai"
                && target.destination == Destination::Fixed
                && target.replicas.is_empty() =>
        {
            Some(target)
        }
        _ => None,
    }
}

/// What a cache says about one request. `Debug` leaves out the reply.
#[derive(Clone, PartialEq, Eq)]
pub enum Reused {
    /// Give this JSON to the client, with [`Reused::HIT`].
    Hit {
        /// The reply in the client's format.
        body: Bytes,
        /// Tokens that count against the minute limits.
        delivered: u64,
    },
    /// Send, then call `done`. A 200 goes out with [`Reused::MISS`].
    Miss,
    /// Send. This request isn't cached after all, so its reply has no cache headers.
    Bypass,
}

impl Reused {
    /// Headers of a hit.
    pub const HIT: [(&'static str, &'static str); 2] =
        [("x-forgebench-cache", "hit"), ("cache-control", "private, no-store")];
    /// Headers of a successful reply after a miss.
    pub const MISS: [(&'static str, &'static str); 2] =
        [("x-forgebench-cache", "miss"), ("cache-control", "private, no-store")];

    /// Settlement of a hit. `None` for a request that goes to the provider.
    pub fn proof(&self) -> Option<Proof> {
        match self {
            Self::Hit { delivered, .. } => Some(Proof::LocalReplay { delivered: *delivered }),
            Self::Miss | Self::Bypass => None,
        }
    }
}

impl fmt::Debug for Reused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hit { delivered, .. } => write!(f, "Hit({delivered} tokens)"),
            Self::Miss => f.write_str("Miss"),
            Self::Bypass => f.write_str("Bypass"),
        }
    }
}

/// A settled reply that a cache may keep.
#[derive(Clone, Copy)]
pub struct Filled<'a> {
    /// The provider's status and headers. They can forbid reuse.
    pub head: &'a ReplyHead,
    /// The provider's own body.
    pub raw: &'a Bytes,
    /// The body the client gets.
    pub body: &'a Bytes,
}

/// What a request may write once it has a reply.
#[derive(Debug, Default)]
enum Permit {
    /// Nothing. It waits, or it sends next to another request that owns the fill.
    #[default]
    None,
    /// Without coalescing, everybody may write.
    Free,
    /// It owns the fill. Dropping the ticket wakes the others.
    Owner(Ticket),
}

fn late(cache: &str) -> GatewayError {
    let mut error =
        GatewayError::transport(format!("{cache} cache wait exceeded the request timeout"));
    error.status = Some(504);
    // It waited here and sent nothing.
    error.sent = gw_types::Sent::No;
    error.proof = CACHE_WAIT_ABANDONED;
    error
}

/// Random bytes that separate one cache from every other.
fn scope() -> Result<[u8; 32], gw_types::ConfigError> {
    let mut scope = [0; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut scope)
        .map_err(|_| gw_types::ConfigError("No secure random numbers for the caches".into()))?;
    Ok(scope)
}
