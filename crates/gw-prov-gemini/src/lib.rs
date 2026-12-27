//! Gemini for the native gateway: Chat and embeddings on AI Studio, Vertex AI and Vertex Express.
//!
//! | Python | Here |
//! | --- | --- |
//! | `gemini/request.py`, `gemini/_tools.py` | [`Chat`], module `request` |
//! | `gemini/chat.py`, `gemini/response.py`, `gemini/stream.py`, `vertex_express.py` | [`Chat`], module `reply` |
//! | `google_embeddings.py` | [`Embeddings`] |
//! | `gemini/replay.py` | [`portable_history`] |
//!
//! Nothing here does I/O, and no error holds a prompt or a credential.

mod chat;
mod embeddings;
mod export;
mod json;
mod mask;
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
