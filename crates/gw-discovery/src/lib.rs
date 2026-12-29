//! What the gateway can answer or observe without a provider: model lists, key and usage reports,
//! token counts and quotes, operator metrics, and the two reply caches.
//!
//! No HTTP server code. The caller authenticates a request, reads its body and calls one function,
//! which returns a finished response or a [`Refusal`].
//!
//! | Part | Start here |
//! | --- | --- |
//! | Lists, details, key info, usage, counts, quotes | [`Discovery`] |
//! | `/metrics` | [`Metrics`], [`MetricsAccess`] |
//! | Caches | [`ChatCache`], [`EmbeddingCache`] |
#![deny(clippy::indexing_slicing)]

#![forbid(unsafe_code)]

mod cache;
mod chat_params;
mod chat_params_table;
mod estimates;
mod metrics;
mod models;
mod modes;
mod query;
mod reply;
mod usage;

pub use cache::{
    CACHE_WAIT_ABANDONED, ChatCache, ChatReuse, EmbeddingCache, EmbeddingReuse, Filled, Reused,
    cacheable_target,
};
pub use chat_params::supported_params;
pub use estimates::{CountPlan, Estimate, MAX_QUOTE_BYTES, QuotePlan};
pub use metrics::{Metrics, MetricsAccess, Outcome, Watch, operation_label};
pub use models::Discovery;
pub use modes::non_chat_mode;
pub use query::Query;
pub use reply::Refusal;
