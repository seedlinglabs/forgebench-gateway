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
    ("anthropic", CountTokens, No),
    ("anthropic", Chat, No),
    ("anthropic_compatible", Messages, No),
    ("azure", Chat, No),
    ("azure", Embeddings, No),
    ("azure", Responses, No),
    ("azureai", Chat, No),
    ("bedrock", Chat, No),
    ("bedrock_mantle", Responses, No),
    ("cohere", Chat, No),
    ("cohere", Embeddings, No),
    ("cohere", Rerank, No),
    ("deepgram", Transcriptions, No),
    ("deepinfra", Embeddings, No),
    ("deepseek", Chat, No),
    ("elevenlabs", Speech, No),
    ("fireworks_ai", Embeddings, No),
    ("fireworks_ai", Rerank, No),
    ("gemini", Chat, No),
    ("gemini", Embeddings, No),
    ("groq", Chat, No),
    ("groq", Transcriptions, No),
    ("jina_ai", Embeddings, No),
    ("jina_ai", Rerank, No),
    ("minimax", Chat, No),
    ("mistral", Chat, No),
    ("mistral", Embeddings, No),
    ("mistral", Moderations, No),
    ("mistral", Ocr, No),
    ("mistral", Transcriptions, No),
    ("moonshot", Chat, No),
    ("nvidia", Chat, No),
    ("openai", Compact, No),
    ("openai", Embeddings, No),
    ("openai", ImageEdits, No),
    ("openai", ImageGenerations, No),
    ("openai", InputTokens, No),
    ("openai", Moderations, No),
    ("openai", Responses, No),
    ("openai", Speech, No),
    ("openai", Transcriptions, No),
    ("openai", Translations, No),
    ("openai_compatible", Chat, No),
    ("openai_compatible_embeddings", Embeddings, No),
    ("openai_compatible_responses", Responses, No),
    ("openrouter", Chat, No),
    ("openrouter", Embeddings, No),
    ("openrouter", Responses, No),
    ("sarvam", Chat, No),
    ("together_ai", Chat, No),
    ("together_ai", Embeddings, No),
    ("vertex", Chat, No),
    ("vertex", Embeddings, No),
    ("vertex_express", Chat, No),
    ("voyage", Embeddings, No),
    ("voyage", Rerank, No),
    ("vultr", Chat, No),
    ("xai", Chat, No),
    ("xai", Responses, No),
    ("zai", Chat, No),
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
    pools: false,
    tool_rules: false,
    messages_via_chat: false,
    google: false,
    replay: false,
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

const REASONS: [&str; 12] = [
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
    pub fn new(config: &Config, attached: bool) -> Self {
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
        let whole = if in_memory && split {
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
