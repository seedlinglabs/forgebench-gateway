//! Section 3: identities, targets and callers.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// A boxed, sendable future. It keeps the async traits usable as trait objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A credential. Never printed, compared in constant time.
///
/// The comparison reveals only whether the lengths differ.
#[derive(Clone)]
pub struct Secret(Arc<str>);

impl Secret {
    /// Wrap a credential.
    pub fn new(value: &str) -> Self {
        Self(value.into())
    }

    /// The credential itself. Call this only where it is written to a header or a signature.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Constant-time comparison with text a client sent.
    pub fn matches(&self, other: &str) -> bool {
        let (a, b) = (self.0.as_bytes(), other.as_bytes());
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b) {
            // black_box stops the compiler from leaving the loop early.
            diff = std::hint::black_box(diff | (x ^ y));
        }
        diff == 0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

impl PartialEq for Secret {
    fn eq(&self, other: &Self) -> bool {
        self.matches(&other.0)
    }
}
impl Eq for Secret {}

/// What the client asked for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
#[allow(missing_docs)]
pub enum Operation {
    Chat,
    Messages,
    CountTokens,
    Responses,
    InputTokens,
    Compact,
    Embeddings,
    Rerank,
    Moderations,
    Ocr,
    Speech,
    Transcriptions,
    Translations,
    ImageGenerations,
    ImageEdits,
}

impl Operation {
    /// Every operation, in declaration order.
    pub const ALL: [Self; 15] = [
        Self::Chat,
        Self::Messages,
        Self::CountTokens,
        Self::Responses,
        Self::InputTokens,
        Self::Compact,
        Self::Embeddings,
        Self::Rerank,
        Self::Moderations,
        Self::Ocr,
        Self::Speech,
        Self::Transcriptions,
        Self::Translations,
        Self::ImageGenerations,
        Self::ImageEdits,
    ];
}

/// The format a client speaks. It decides the shape of errors and replies.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[allow(missing_docs)]
pub enum Dialect {
    OpenAi,
    Anthropic,
    Google,
}

/// The provider prefix in `FORGEBENCH_GATEWAY_MODELS`, such as `"openai"` or `"vertex_express"`.
/// Interned at startup. Compare by value.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Debug)]
pub struct Family(pub &'static str);

impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Where the operator sent this family. Clients can never set it.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum Destination {
    /// The provider's one public address.
    Fixed,
    Azure {
        resource: String,
        api_version: Option<String>,
    },
    AzureAi {
        resource: String,
    },
    Bedrock {
        region: String,
    },
    Mantle {
        region: String,
    },
    Vertex {
        project: String,
        location: String,
    },
    /// A DNS name. HTTPS on 443 only.
    Customer {
        host: String,
    },
}

/// One provider model with everything needed to call it.
#[derive(Clone, Debug)]
pub struct Target {
    /// Provider prefix.
    pub family: Family,
    /// The provider's own model name.
    pub model: String,
    /// The operator's credential.
    pub key: Secret,
    /// Where to send.
    pub destination: Destination,
    /// Limit for the whole call.
    pub timeout: Duration,
    /// Ordered Azure replicas. Empty for every other family.
    pub replicas: Vec<Target>,
}

/// The authenticated caller. A `None` client means the shared token.
#[derive(Clone, PartialEq, Eq)]
pub struct Caller {
    /// Client ID, or `None` for the shared token.
    pub client: Option<Arc<str>>,
    /// The client's team, if teams are configured.
    pub team: Option<Arc<str>>,
    /// Exact public aliases.
    pub models: Arc<HashSet<String>>,
    /// `None` allows every operation except those that need an explicit grant.
    pub operations: Option<Arc<HashSet<String>>>,
    /// Unix seconds.
    pub expires_at: Option<i64>,
    /// SHA-256 of the credential. Used by caches and stored objects. Never logged.
    pub digest: [u8; 32],
}

impl fmt::Debug for Caller {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Caller")
            .field("client", &self.client)
            .field("team", &self.team)
            .field("models", &self.models)
            .field("operations", &self.operations)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_stay_hidden_and_compare() {
        let secret = Secret::new("sk-abc");
        assert_eq!(format!("{secret:?}"), "Secret(***)");
        assert_eq!(secret, Secret::new("sk-abc"));
        for other in ["sk-abd", "xk-abc", "sk-ab", "sk-abcd", ""] {
            assert_ne!(secret, Secret::new(other));
        }
        let target = Target {
            family: Family("openai"),
            model: "m".into(),
            key: secret,
            destination: Destination::Fixed,
            timeout: Duration::from_secs(1),
            replicas: Vec::new(),
        };
        assert!(!format!("{target:?}").contains("sk-abc"));
    }

    #[test]
    fn caller_debug_omits_the_digest() {
        let caller = Caller {
            client: Some("a".into()),
            team: None,
            models: Arc::default(),
            operations: None,
            expires_at: None,
            digest: [171; 32],
        };
        let text = format!("{caller:?}");
        assert!(!text.contains("171") && !text.contains("digest"), "{text}");
    }

    #[test]
    fn all_lists_each_operation_once() {
        assert_eq!(Operation::ALL.iter().collect::<HashSet<_>>().len(), 15);
    }
}
