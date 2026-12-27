//! Which half of the gateway serves a request while Python still exists.
//!
//! One table by provider and operation, one list of features. A row is on only once its golden
//! cases pass through the whole server. Turning a row off is the way back.

use gw_policy_config::{Config, MinuteLocation, Route, SlotLocation};
use gw_types::{Operation, Owner};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// How much of a pair is native.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Served {
    /// Buffered replies and streams.
    All,
    /// Only buffered replies. A stream goes to Python.
    Buffered,
    /// Nothing.
    No,
}
use Operation::{
    Chat, Compact, CountTokens, Embeddings, ImageEdits, ImageGenerations, InputTokens, Messages,
    Moderations, Ocr, Rerank, Responses, Speech, Transcriptions, Translations,
};
use Served::{All, No};

/// Every pair that Python serves. `gemini` interactions have no [`Operation`] and stay in Python.
pub const TABLE: &[(&str, Operation, Served)] = &[
    ("openai", Chat, All),
    ("anthropic", Messages, All),
    ("anthropic", CountTokens, All),
    ("anthropic", Chat, All),
    ("anthropic_compatible", Messages, No), // invalid streams are refused later than in Python (6 cases)
    ("azure", Chat, All),
    ("azure", Embeddings, All),
    ("azure", Responses, All),
    ("azureai", Chat, All),
    ("bedrock", Chat, No), // a damaged frame after good ones (1 case)
    ("bedrock_mantle", Responses, All),
    ("cohere", Chat, No), // the recorded state of a closed stream (7 cases)
    ("cohere", Embeddings, All),
    ("cohere", Rerank, All),
    ("deepgram", Transcriptions, All),
    ("deepinfra", Embeddings, All),
    ("deepseek", Chat, All),
    ("elevenlabs", Speech, All),
    ("fireworks_ai", Embeddings, All),
    ("fireworks_ai", Rerank, All),
    ("gemini", Chat, All),
    ("gemini", Embeddings, All),
    ("groq", Chat, All),
    ("groq", Transcriptions, All),
    ("jina_ai", Embeddings, All),
    ("jina_ai", Rerank, All),
    ("minimax", Chat, All),
    ("mistral", Chat, All),
    ("mistral", Embeddings, All),
    ("mistral", Moderations, All),
    ("mistral", Ocr, All),
    ("mistral", Transcriptions, All),
    ("moonshot", Chat, All),
    ("nvidia", Chat, All),
    ("openai", Compact, All),
    ("openai", Embeddings, All),
    ("openai", ImageEdits, All),
    ("openai", ImageGenerations, All),
    ("openai", InputTokens, All),
    ("openai", Moderations, All),
    ("openai", Responses, All),
    ("openai", Speech, All),
    ("openai", Transcriptions, All),
    ("openai", Translations, All),
    ("openai_compatible", Chat, All),
    ("openai_compatible_embeddings", Embeddings, All),
    ("openai_compatible_responses", Responses, No), // invalid streams (2 cases)
    ("openrouter", Chat, All),
    ("openrouter", Embeddings, All),
    ("openrouter", Responses, All),
    ("sarvam", Chat, All),
    ("together_ai", Chat, All),
    ("together_ai", Embeddings, All),
    ("vertex", Chat, All),
    ("vertex", Embeddings, All),
    ("vertex_express", Chat, All),
    ("voyage", Embeddings, All),
    ("voyage", Rerank, All),
    ("vultr", Chat, All),
    ("xai", Chat, All),
    ("xai", Responses, All),
    ("zai", Chat, All),
];

/// Features that cut across providers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Features {
    /// Aliases with several deployments, and ordered Azure replicas.
    pub pools: bool,
    /// `tool_allowlists` and the two `checked_` settings.
    pub tool_rules: bool,
    /// `messages_via_chat`.
    pub messages_via_chat: bool,
    /// The Google `v1beta` routes.
    pub google: bool,
    /// `Idempotency-Key`.
    pub replay: bool,
    /// Chat and embedding caches.
    pub caches: bool,
}

/// What this build serves.
pub const FEATURES: Features = Features {
    pools: true,
    tool_rules: true,
    messages_via_chat: true,
    google: true,
    replay: true,
    // The runner can't tell a cache what the provider's headers said. See INTERFACE_NOTES.md.
    caches: false,
};

/// What a request needs beyond its pair.
#[derive(Clone, Copy, Default, Debug)]
pub struct Needs {
    /// It came in on a Google route.
    pub google: bool,
    /// It has an `Idempotency-Key`, and a store is configured.
    pub replay: bool,
}

/// The table, applied to one configuration.
pub struct Ownership {
    attached: bool,
    /// Set if every request has to go to Python.
    whole: Option<&'static str>,
    aliases: HashMap<String, Alias>,
    counts: BTreeMap<&'static str, AtomicU64>,
}

struct Alias {
    family: &'static str,
    /// Why the whole alias belongs to Python.
    python: Option<&'static str>,
}

const REASONS: [&str; 13] = [
    "caches",
    "google",
    "idempotency",
    "managed_objects",
    "memory_limits_shared",
    "messages_via_chat",
    "pair",
    "pool",
    "pool_shared",
    "route",
    "stream",
    "switched_off",
    "tool_rules",
];

fn served(family: &str, op: Operation) -> Served {
    TABLE
        .iter()
        .find(|(name, operation, _)| *name == family && *operation == op)
        .map_or(Served::No, |(.., served)| *served)
}

impl Ownership {
    /// `attached`: a Python gateway stands behind this one. Without it, everything is native and
    /// what this build can't do is refused.
    ///
    /// `off` turns every row off: the way back to Python without another build.
    pub fn new(config: &Config, attached: bool, off: bool) -> Self {
        let mut aliases = HashMap::new();
        for (name, route) in &config.routes {
            let family = route.destinations().first().map_or("", |target| target.family.0);
            // Calls that a pool can't see make its counters wrong, so no pool is ever shared.
            let whole = TABLE.iter().all(|(f, _, served)| *f != family || *served == All);
            let pooled = matches!(route, Route::Pool(_));
            let python = if pooled && !FEATURES.pools {
                Some("pool")
            } else if pooled && (!whole || family == "gemini") {
                Some("pool_shared")
            } else if config.tools.allowed.contains_key(name) && !FEATURES.tool_rules {
                Some("tool_rules")
            } else {
                None
            };
            aliases.insert(name.clone(), Alias { family, python });
        }
        let limits = &config.limits;
        let in_memory = limits.gateway.is_some()
            || limits.minutes.as_ref().is_some_and(|m| m.store == MinuteLocation::Memory)
            || limits.concurrency.as_ref().is_some_and(|c| {
                matches!(c.store, SlotLocation::Memory | SlotLocation::Directory(_))
            });
        let managed = config.managed.stored.is_some()
            || config.managed.batches.is_some()
            || config.managed.shared_batches.is_some();
        // A counter in memory belongs to one process. Python then keeps all of it.
        let split = managed
            || aliases.values().any(|alias| {
                alias.python.is_some()
                    || alias.family == "gemini"
                    || TABLE.iter().any(|(f, _, s)| *f == alias.family && *s != All)
            });
        let caches = config.caches.chat.is_some() || config.caches.embedding.is_some();
        let whole = if off {
            Some("switched_off")
        } else if in_memory && split {
            Some("memory_limits_shared")
        } else if caches && !FEATURES.caches {
            Some("caches")
        } else {
            None
        };
        Self {
            attached,
            whole: whole.filter(|_| attached),
            aliases,
            counts: REASONS.iter().map(|reason| (*reason, AtomicU64::new(0))).collect(),
        }
    }

    /// Whether a Python gateway is attached.
    pub fn attached(&self) -> bool {
        self.attached
    }

    /// Set if nothing at all may be served here.
    pub fn whole(&self) -> Option<&'static str> {
        self.whole
    }

    /// Whether Python holds the pools that this caller could ask about.
    pub fn pools_elsewhere(&self) -> bool {
        self.attached && self.aliases.values().any(|alias| alias.python.is_some())
    }

    /// Decide for one request of an alias. Without Python, the answer is always this process: the
    /// translator then refuses what it can't do.
    pub fn decide(
        &self,
        alias: &str,
        op: Operation,
        via_chat: bool,
        stream: bool,
        needs: Needs,
    ) -> Owner {
        let native = Owner::Native;
        let Some(alias) = self.aliases.get(alias).filter(|_| self.attached) else { return native };
        let pair = served(alias.family, op);
        let reason = if let Some(reason) = self.whole.or(alias.python) {
            reason
        } else if pair == Served::No {
            "pair"
        } else if stream && pair == Served::Buffered {
            "stream"
        } else if via_chat && !FEATURES.messages_via_chat {
            "messages_via_chat"
        } else if needs.google && !FEATURES.google {
            "google"
        } else if needs.replay && !FEATURES.replay {
            "idempotency"
        } else {
            return native;
        };
        Owner::Python { reason }
    }

    /// Count one request that went to Python.
    pub fn count(&self, reason: &str) {
        if let Some(count) = self.counts.get(reason) {
            count.fetch_add(1, Relaxed);
        }
    }

    /// Requests that went to Python, by reason. The migration is over when all stay at zero.
    pub fn counts(&self) -> Vec<(&'static str, u64)> {
        self.counts.iter().map(|(reason, count)| (*reason, count.load(Relaxed))).collect()
    }
}
