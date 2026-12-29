//! The typed configuration. Built once at startup, then read only.
//!
//! Maps are ordered by name. Names are UTF-8, so that order equals Python's `sorted`, which the
//! shared stores use when they compare policies.

use crate::access::AccessPolicy;
use crate::published::TokenPrices;
use crate::url::ValkeyConfig;
use gw_types::{Bounds, Secret, Target, Units};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;
use std::time::Duration;

/// The result of loading the environment and the policy file.
#[derive(Clone, Debug)]
pub struct Config {
    /// Public alias to destination.
    pub routes: BTreeMap<String, Route>,
    /// The aliases as the operator wrote them. Model lists and their paging use this order.
    pub alias_order: Vec<String>,
    /// Who may call.
    pub auth: AuthConfig,
    /// What a caller may use.
    pub access: AccessPolicy,
    /// Minutes, slots and replay.
    pub limits: LimitConfig,
    /// Spending. `None` means calls are free.
    pub budget: Option<BudgetConfig>,
    /// Tool rules and bridges.
    pub tools: ToolConfig,
    /// Caches in memory.
    pub caches: CacheConfig,
    /// Stored responses and batches.
    pub managed: ManagedConfig,
    /// Optional personal routes.
    pub discovery: DiscoveryConfig,
    /// The shared Valkey primary. Set if any store uses it.
    pub valkey: Option<ValkeyConfig>,
    /// Settings of the whole process.
    pub process: ProcessConfig,
    /// Lines to log once at startup. They name settings and never their values.
    pub notices: Vec<String>,
}

/// Where one alias goes.
#[derive(Clone, Debug)]
pub enum Route {
    /// One target, or ordered Azure replicas.
    Single(Target),
    /// Several keys or resources behind one alias.
    Pool(PoolConfig),
}

impl Route {
    /// Every target the alias can reach, the first one first. Discovery, grants and prices use
    /// the first.
    pub fn destinations(&self) -> Vec<&Target> {
        match self {
            Route::Single(target) => std::iter::once(target).chain(&target.replicas).collect(),
            Route::Pool(pool) => pool.deployments.iter().map(|entry| &entry.target).collect(),
        }
    }
}

/// How a pool picks a deployment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum Strategy {
    RoundRobin,
    LeastBusy,
    LatencyBased,
    UsageBased,
    SimpleShuffle,
}

impl Strategy {
    /// The name in the configuration.
    pub fn name(self) -> &'static str {
        match self {
            Strategy::RoundRobin => "round_robin",
            Strategy::LeastBusy => "least_busy",
            Strategy::LatencyBased => "latency_based",
            Strategy::UsageBased => "usage_based",
            Strategy::SimpleShuffle => "simple_shuffle",
        }
    }

    pub(crate) const ALL: [Self; 5] = [
        Strategy::RoundRobin,
        Strategy::LeastBusy,
        Strategy::LatencyBased,
        Strategy::UsageBased,
        Strategy::SimpleShuffle,
    ];
}

/// One alias with several deployments.
#[derive(Clone, Debug)]
pub struct PoolConfig {
    /// How to pick.
    pub strategy: Strategy,
    /// 0 to 3600. 0 turns cooling off.
    pub cooldown_seconds: u32,
    /// Failures before a deployment cools, if set. 0 to 100.
    pub allowed_fails: Option<u32>,
    /// Try a second deployment once after a plain 429.
    pub retry_on_429: bool,
    /// 2 to 32 entries. All share one provider and model.
    pub deployments: Vec<Deployment>,
}

impl PoolConfig {
    /// Deployment indices by routing tag, in the order the tags appear. An untagged pool is one
    /// group. Each group selects on its own.
    pub fn groups(&self) -> Vec<(Option<&str>, Vec<usize>)> {
        let mut groups: Vec<(Option<&str>, Vec<usize>)> = Vec::new();
        for (index, entry) in self.deployments.iter().enumerate() {
            let tag = entry.routing_tag.as_deref();
            match groups.iter_mut().find(|(known, _)| *known == tag) {
                Some((_, members)) => members.push(index),
                None => groups.push((tag, vec![index])),
            }
        }
        groups
    }

    /// True if teams need a tag grant.
    pub fn is_tagged(&self) -> bool {
        self.deployments.iter().any(|entry| entry.routing_tag.is_some())
    }
}

/// One entry of a pool.
#[derive(Clone, Debug)]
pub struct Deployment {
    /// Its own key, and its own timeout, never above the global one.
    pub target: Target,
    /// 1 to 1000. `None` only for `simple_shuffle` without an explicit weight. It then counts as 1.
    pub weight: Option<u32>,
    /// Calls at once.
    pub max_parallel_requests: Option<u64>,
    /// Requests and tokens per minute.
    pub bounds: Bounds,
    /// Largest input it accepts.
    pub max_input_tokens: Option<u64>,
    /// Lower goes first. Entries without an order come last.
    pub order: Option<i64>,
    /// Set on every deployment of a pool or on none.
    pub routing_tag: Option<String>,
}

/// How callers prove who they are.
#[derive(Clone, Debug)]
pub struct AuthConfig {
    /// The source of keys.
    pub source: KeySource,
    /// Supplies the keys of an external source, unless the embedding process does.
    pub feed: Option<crate::FeedConfig>,
    /// SHA-256 of provider, storage and metrics credentials. Never accept one as a client key.
    pub reserved: HashSet<[u8; 32]>,
    /// Paths whose handlers need the digest of the caller's key.
    pub digest_paths: BTreeSet<&'static str>,
}

/// Where client keys come from.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum KeySource {
    /// `FORGEBENCH_GATEWAY_TOKEN`
    SharedToken(Secret),
    /// `key_db`
    Sqlite(PathBuf),
    /// `key_source: "external"`. The embedding process or grant feed supplies the keys.
    External,
}

/// Minutes, slots and replay.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct LimitConfig {
    /// `FORGEBENCH_GATEWAY_RPM` and `_TPM`.
    pub gateway: Option<Bounds>,
    /// Minute limits of the policy. `None` if it has neither client nor team limits.
    pub minutes: Option<MinuteConfig>,
    /// Calls at once. `None` if the policy sets no cap.
    pub concurrency: Option<ConcurrencyConfig>,
    /// Idempotency keys. `None` ignores them.
    pub replay: Option<ReplayConfig>,
}

/// Rolling minute limits.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct MinuteConfig {
    /// By client. An empty map denies everyone, `None` leaves clients to their team limits.
    pub clients: Option<BTreeMap<String, Bounds>>,
    /// By client and alias.
    pub client_models: BTreeMap<(String, String), Bounds>,
    /// By team.
    pub teams: Option<BTreeMap<String, Bounds>>,
    /// By team and alias.
    pub team_models: BTreeMap<(String, String), Bounds>,
    /// Client to team, if `teams` is set.
    pub membership: BTreeMap<String, String>,
    /// Where the counters live.
    pub store: MinuteLocation,
}

/// Where minute counters live.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum MinuteLocation {
    Memory,
    Sqlite(PathBuf),
    Valkey { namespace: String },
}

/// Calls at once.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConcurrencyConfig {
    /// By client. An empty map denies everyone.
    pub clients: Option<BTreeMap<String, u64>>,
    /// By team.
    pub teams: Option<BTreeMap<String, u64>>,
    /// Client to team, if a team setting other than budgets is in use.
    pub membership: BTreeMap<String, String>,
    /// Where the slots live.
    pub store: SlotLocation,
}

/// Where slots live.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum SlotLocation {
    Memory,
    /// `client_concurrency_dir`. Existing and private.
    Directory(PathBuf),
    Valkey {
        namespace: String,
    },
}

/// Where replay entries live.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum ReplayConfig {
    Sqlite(PathBuf),
    /// `max_replay_bytes` of 0 stores markers and no replies.
    Valkey {
        namespace: String,
        max_entries: u64,
        max_replay_bytes: u64,
    },
}

/// Spending limits and prices.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BudgetConfig {
    /// The ledger.
    pub store: BudgetLocation,
    /// Personal caps.
    pub clients: BTreeMap<String, Caps>,
    /// Team caps. If any are set, every member of `membership` has one.
    pub teams: BTreeMap<String, Caps>,
    /// Client to team. Complete, even if teams only share a budget.
    pub membership: BTreeMap<String, String>,
    /// By provider and upstream model.
    pub text_prices: BTreeMap<(String, String), TextPrice>,
    /// Per input token.
    pub embedding_prices: BTreeMap<(String, String), Units>,
    /// Embedding models whose hold covers every byte of the request.
    pub strict_embeddings: BTreeSet<(String, String)>,
    /// Per character.
    pub speech_prices: BTreeMap<(String, String), Units>,
    /// Clients that may read their own balance. Empty turns the route off.
    pub self_usage: BTreeSet<String>,
    /// `cost_estimate_units_per_usd`, a power of ten.
    pub units_per_usd: Option<u64>,
    /// Send `x-litellm-response-cost`. Implies `units_per_usd`.
    pub response_cost_header: bool,
}

impl BudgetConfig {
    /// Clients with a budget. Nobody else may spend.
    pub fn accounts(&self) -> BTreeSet<&str> {
        if self.teams.is_empty() {
            self.clients.keys().map(String::as_str).collect()
        } else {
            self.membership.keys().map(String::as_str).collect()
        }
    }

    /// Units per dollar if the cost estimate route is on. Only `accounts` may see prices.
    pub fn quote_scale(&self) -> Option<u64> {
        self.units_per_usd.filter(|_| !self.text_prices.is_empty())
    }
}

impl BudgetConfig {
    /// What an operator should know about the holds, for the log at the start.
    pub fn describe_holds(&self) -> Vec<String> {
        let mut modes = [
            ("strict", BTreeSet::new()),
            ("strict, needs a limit in the request", BTreeSet::new()),
            ("relaxed", BTreeSet::new()),
        ];
        let mut lowered = BTreeSet::new();
        let mut cached = BTreeMap::<&str, BTreeSet<String>>::new();
        let mut long = BTreeSet::new();
        let mut searches = BTreeMap::<&str, BTreeSet<String>>::new();
        for ((provider, model), price) in &self.text_prices {
            let name = format!("{provider}/{model}");
            let longest = price.max_output_tokens.or(price.limit_output_tokens);
            let mode = match (price.reserve_max_output, longest) {
                (false, _) => 2,
                (true, Some(_)) => 0,
                (true, None) => 1,
            };
            if let Some((_, names)) = modes.get_mut(mode) {
                names.insert(name.clone());
            }
            let source = match price.cache_prices {
                CachePrices::Policy => "the policy's prices",
                CachePrices::Both => "the policy's prices and the provider's published ratios",
                CachePrices::Published => "the provider's published ratios",
                CachePrices::Full => "the full input price, because no ratio is published",
            };
            cached.entry(source).or_default().insert(name.clone());
            if let Some((above, _)) = price.long_prompt {
                long.insert(format!("{name} (above {above} tokens)"));
            }
            if let Some(limit) = price.limit_output_tokens {
                lowered.insert(format!("{name} ({limit} tokens)"));
            }
            let (mode, name) = match price.web_search_per_call {
                None => ("web search refused, no price", name),
                Some(units) if price.web_search_listed => {
                    let mode = "web search at the list price of $10 per 1,000";
                    (mode, format!("{name} ({units} units)"))
                }
                Some(units) => {
                    ("web search at the policy's price", format!("{name} ({units} units)"))
                }
            };
            searches.entry(mode).or_default().insert(name);
        }
        for key in self.embedding_prices.keys().filter(|key| !self.text_prices.contains_key(*key)) {
            let mode = if self.strict_embeddings.contains(key) { 0 } else { 2 };
            if let Some((_, names)) = modes.get_mut(mode) {
                names.insert(format!("{}/{}", key.0, key.1));
            }
        }
        let elsewhere = |key: &(String, String)| {
            self.text_prices.contains_key(key) || self.embedding_prices.contains_key(key)
        };
        for key in self.speech_prices.keys().filter(|key| !elsewhere(key)) {
            modes[0].1.insert(format!("{}/{}", key.0, key.1));
        }
        let mixed = !modes[2].1.is_empty() && modes[..2].iter().any(|(_, names)| !names.is_empty());
        let relaxed = join(&modes[2].1);
        let mut parts = Vec::new();
        for (mode, names) in modes
            .iter()
            .map(|(mode, names)| (*mode, names))
            .chain(searches.iter().map(|(mode, names)| (*mode, names)))
        {
            if !names.is_empty() {
                parts.push(format!("{mode}: {}", join(names)));
            }
        }
        let mut lines = vec![format!("Budget holds: {}", parts.join("; "))];
        if !cached.is_empty() {
            let parts: Vec<_> =
                cached.iter().map(|(source, names)| format!("{source}: {}", join(names))).collect();
            lines.push(format!("Cached input costs {}", parts.join("; ")));
        }
        if !long.is_empty() {
            lines.push(format!("Long prompts have higher prices: {}", join(&long)));
        }
        if !lowered.is_empty() {
            lines.push(format!("Output limits of requests are lowered: {}", join(&lowered)));
        }
        if mixed {
            lines.push(format!(
                "Budgets can be passed: they also pay for models with relaxed holds ({relaxed}). \
                 Remove \"reserve_max_output\": false there to make every budget strict."
            ));
        }
        lines
    }
}

fn join(names: &BTreeSet<String>) -> String {
    names.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
}

/// The ledger that holds the balances.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum BudgetLocation {
    Sqlite {
        path: PathBuf,
        /// Refuse any other ledger, and never create one.
        ledger_id: Option<String>,
    },
    Valkey {
        namespace: String,
        /// Save the provider's request ID while a stream runs.
        stream_request_ids: bool,
        /// Experimental shared allowances.
        allowances: bool,
    },
}

/// Limits for one client or team. At least one is set.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub struct Caps {
    pub daily: Option<Units>,
    pub monthly: Option<Units>,
}

/// Flat price of one text model.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub struct TextPrice {
    pub input: Units,
    pub output: Units,
    /// Exact prices for cached and other tokens.
    pub tokens: TokenPrices,
    /// Above so many input tokens, a request has these prices for all its tokens.
    pub long_prompt: Option<(u64, TokenPrices)>,
    /// The provider writes to its cache although nobody asked.
    pub writes_unasked: bool,
    /// Where the prices for cached tokens and long prompts come from.
    pub cache_prices: CachePrices,
    /// Hold the most that a call can cost, so that no burst can pass a budget. On unless the
    /// policy turns it off. Off, an estimate is held.
    pub reserve_max_output: bool,
    /// The longest reply the model can give: the policy's, or else the model's published limit. It
    /// stands in for a limit that a request leaves out.
    pub max_output_tokens: Option<u64>,
    /// The most input the model can read. The largest of any model if this one isn't known.
    pub context_window: u64,
    /// Lower the output limit of every request to this, in what the provider gets.
    pub limit_output_tokens: Option<u64>,
    /// Price of a web search that the provider runs. `None` refuses them.
    pub web_search_per_call: Option<Units>,
    /// The search price is the provider's list price, not the policy's own.
    pub web_search_listed: bool,
    /// The limit for requests that set none.
    pub max_web_searches: u64,
}

/// Who may not let a provider search the web. Only this gateway knows the setting.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct SearchBan {
    /// Client IDs.
    pub clients: BTreeSet<String>,
    /// Model aliases.
    pub aliases: BTreeSet<String>,
}

impl SearchBan {
    /// Whether a search of this client with this alias is forbidden.
    pub fn covers(&self, client: Option<&str>, alias: &str) -> bool {
        self.aliases.contains(alias) || client.is_some_and(|client| self.clients.contains(client))
    }
}

/// Where the prices for cached input and long prompts come from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CachePrices {
    /// The policy gives them all.
    Policy,
    /// The policy gives some. The rest are the provider's published ratios.
    Both,
    /// The provider's published ratios to the input price.
    Published,
    /// The provider publishes none, so every input token has the full price.
    Full,
}

/// Tool rules and bridges, by alias.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ToolConfig {
    /// Functions an alias may call. An empty set denies all. A missing alias is unrestricted.
    pub allowed: BTreeMap<String, BTreeSet<String>>,
    /// Accept Messages requests and send them as Chat.
    pub messages_via_chat: BTreeSet<String>,
    /// Stream Chat replies with every tool call checked.
    pub checked_chat_streams: BTreeSet<String>,
    /// Apply tool rules to native Messages.
    pub checked_messages: BTreeSet<String>,
    /// `web_search_forbidden`
    pub no_search: SearchBan,
}

/// Caches in memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(missing_docs)]
pub struct CacheConfig {
    pub chat: Option<CacheBounds>,
    pub embedding: Option<CacheBounds>,
}

/// Size and age of one cache.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CacheBounds {
    /// At most one day.
    pub ttl_seconds: u32,
    /// Default 256.
    pub max_entries: u64,
    /// Default 8 MiB.
    pub max_bytes: u64,
    /// Let equal requests wait for the first one.
    pub coalesce: bool,
}

/// Objects the gateway keeps for clients.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct ManagedConfig {
    /// `stored_responses`
    pub stored: Option<StoredConfig>,
    /// `managed_batches`
    pub batches: Option<BatchConfig>,
    /// `FORGEBENCH_BATCH_API_KEY`
    pub shared_batches: Option<SharedBatchConfig>,
}

/// Stored responses. They live in the budget database.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct StoredConfig {
    /// Fernet key.
    pub key: Secret,
    /// By alias.
    pub routes: BTreeMap<String, StoredRoute>,
}

/// One alias that may store responses.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub struct StoredRoute {
    pub model: String,
    pub input: Units,
    pub cached_input: Units,
    pub output: Units,
    /// Dated model names the provider may report instead.
    pub snapshots: Vec<String>,
    /// Keep text for follow-up requests.
    pub retain_text: bool,
}

/// Managed batches. They live in the budget database.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct BatchConfig {
    /// Fernet key.
    pub key: Secret,
    /// 0 turns polling off, otherwise 10 to 3600.
    pub poll_seconds: u32,
    /// At most 4 MiB.
    pub max_file_bytes: u64,
    /// At most 1000.
    pub max_lines: u64,
    /// By alias.
    pub routes: BTreeMap<String, BatchRoute>,
}

/// One alias that may run in batches. The prices apply as they are, without a further discount.
#[derive(Clone, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub struct BatchRoute {
    pub model: String,
    pub kind: BatchKind,
    pub input: Units,
    pub output: Units,
    /// Hold one input token for each byte instead of an estimate.
    pub strict: bool,
}

/// What a batch line may contain.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[allow(missing_docs)]
pub enum BatchKind {
    Chat,
    Embeddings,
}

/// Files and batches of one shared OpenAI project.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SharedBatchConfig {
    /// The project key.
    pub key: Secret,
    /// Alias to OpenAI model.
    pub models: BTreeMap<String, String>,
    /// Default 50 MiB.
    pub max_file_bytes: u64,
    /// Default 50,000.
    pub max_lines: u64,
}

/// Optional routes about the caller.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct DiscoveryConfig {
    /// `self_key_info`: serve `/v1/key/info`.
    pub key_info: bool,
    /// If set, only these clients get an answer from `/v1/key/info`.
    pub key_info_clients: Option<BTreeSet<String>>,
}

/// Reply checks for text Chat, from `GATEWAY_RESPONSE_CONTRACT`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[allow(missing_docs)]
pub enum ResponseContract {
    Off,
    Observe,
    #[default]
    Enforce,
}

/// Settings of the whole process.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProcessConfig {
    /// 1 to 3 connection attempts, the first included.
    pub max_attempts: u8,
    /// Limit for one call. Default 300 seconds. Every target already carries it.
    pub request_timeout: Duration,
    /// Longest silence inside a stream.
    pub stream_idle_timeout: Option<Duration>,
    /// `FORGEBENCH_GATEWAY_STREAM_START_TIMEOUT_S`
    pub stream_start_timeout: Option<Duration>,
    /// Serve the same routes without `/v1`.
    pub unversioned_routes: bool,
    /// Send LiteLLM's correlation headers.
    pub litellm_correlation: bool,
    /// Serve `/metrics` to this token.
    pub metrics_token: Option<Secret>,
    /// Directory with the two vocabulary files. The tokenizer checks them.
    pub tokenizer_dir: Option<PathBuf>,
    /// Reply checks.
    pub response_contract: ResponseContract,
    /// `VOICE_MAX_UPLOAD_BYTES`, or `None` for the built-in limit.
    pub voice_max_upload_bytes: Option<i64>,
    /// `VOICE_MAX_AUDIO_SECONDS`, or `None` for the built-in limit.
    pub voice_max_audio_seconds: Option<i64>,
    /// Proxies for provider traffic.
    pub proxies: ProxyConfig,
    /// `SSL_CERT_FILE`
    pub tls_cert_file: Option<PathBuf>,
    /// `SSL_CERT_DIR`
    pub tls_cert_dir: Option<PathBuf>,
}

/// Proxy variables. The lowercase name wins, and an empty value turns the proxy off. Values can
/// contain a password. The client parses them.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
#[allow(missing_docs)]
pub struct ProxyConfig {
    pub http: Option<Secret>,
    pub https: Option<Secret>,
    pub all: Option<Secret>,
    pub no_proxy: Option<String>,
}
