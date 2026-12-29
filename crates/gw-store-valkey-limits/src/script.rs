//! The only thing these stores need from a Valkey client.
use crate::types::BoxFuture;
use sha1::{Digest, Sha1};
use std::fmt;

/// A Lua script and the digest `EVALSHA` wants.
pub struct Script {
    pub source: &'static str,
    pub sha1: String,
}

impl Script {
    pub fn new(source: &'static str) -> Self {
        Self { source, sha1: crate::hex(&Sha1::digest(source.as_bytes())) }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Reply {
    Int(i64),
    Text(Vec<u8>),
    List(Vec<Reply>),
    Nil,
}

/// Either way the caller learns only `Unavailable`. The text is for the client's own logs.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ScriptError {
    /// The server answered with an error.
    Refused(String),
    /// No answer, or one that made no sense. The script may have run.
    Lost,
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(text) => f.write_str(text),
            Self::Lost => f.write_str("Valkey reply lost"),
        }
    }
}
impl std::error::Error for ScriptError {}

/// Runs one script on the primary.
///
/// Implementations must have finite timeouts. They may send a script again only after
/// `NOSCRIPT`, which proves that it did not run. Any other retry can duplicate a write.
pub trait Scripts: Send + Sync {
    fn run<'a>(
        &'a self,
        script: &'a Script,
        keys: &'a [String],
        args: &'a [String],
    ) -> BoxFuture<'a, Result<Reply, ScriptError>>;
}
