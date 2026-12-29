//! The gateway's local rules: which replica serves a request, which tools a
//! request may name, what a call costs, and which provider request ID belongs
//! to a pending hold. Nothing here does I/O or reads the environment.
//!
//! The Python gateway has the same rules. The tests compare both.
#![forbid(unsafe_code)]

mod estimate;
mod evidence;
mod groups;
mod json;
mod pool;
mod price;
mod state;
mod tools;
pub mod types;

pub use gw_types::{Charge, Price, SystemClock};

pub use estimate::{
    EstimateError, EstimateRequest, MAX_COUNT, Quote, QuoteRates, Rate, TokenRates,
    advertised_rates, estimate, parse_estimate, token_rates,
};
pub use evidence::{Evidence, request_id_of, valid_request_id};
pub use groups::{DeploymentGroup, DeploymentGroups, GroupError};
pub use pool::{
    Lease, Pool, PoolConfig, PoolRefusal, RandomSource, Replica, Strategy, SystemRandom,
    validate_routing_tag,
};
pub use price::{
    CachedRates, Counter, EmbeddingPrice, ExactRates, FOUND_TOKENS, MAX_SPEECH_CHARACTERS,
    MessagesRates, PriceBook, Quantity, SearchPrice, SpeechPrice, TextOutcome, TextPrice,
    TextRates, UnitOutcome, embedding_proof, speech_proof, text_proof,
};
pub use state::requires_single_deployment;
pub use tools::{
    ToolPermissionError, check_response_tools, compile_tool_allowlists, request_tools,
};
