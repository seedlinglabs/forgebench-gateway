//! Gemini Chat and embeddings on AI Studio, Vertex AI and Vertex Express.
//!
//! [`Chat`] and [`Embeddings`] are the translators. [`portable_history`] makes signed Gemini turns
//! fit for another provider. Nothing here does I/O, and no error holds a prompt or a credential.
#![forbid(unsafe_code)]

mod chat;
mod embeddings;
mod export;
mod json;
mod reply;
mod request;

pub use chat::{Chat, is_vertex_gemini};
pub use embeddings::Embeddings;
pub use export::portable_history;

/// Which Google service a translator talks to.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Host {
    /// AI Studio, with an API key. Family `gemini`.
    Developer,
    /// Vertex AI in the operator's project, with an access token. Family `vertex`.
    Vertex,
    /// Vertex AI with an API key. Family `vertex_express`.
    Express,
}
