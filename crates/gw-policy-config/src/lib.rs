//! Loads the gateway's configuration: the environment, the policy file, the model catalog and the
//! rules that decide what a caller may use.
//!
//! [`load`] accepts and refuses what the Python gateway does and gives the same message. A message
//! names the setting to fix and never contains a configured value. docs/differences.md lists
//! what is different on purpose.
//!
//! Loading reads the policy file and looks at the state files it names. It opens no database and
//! creates nothing. The stores do that, and report trouble with the texts in [`messages`].
#![deny(clippy::indexing_slicing)]
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod access;
mod config;
mod feed;
mod files;
mod json;
mod policy;
mod published;
mod routes;
mod tables;
mod text;
mod url;
mod whole;

pub use access::AccessPolicy;
pub use config::*;
pub use feed::{FeedConfig, FeedListen};
pub use published::TokenPrices;
pub use tables::{CATALOG_JSON, Catalog, catalog};
pub use url::{ValkeyAddress, ValkeyConfig};

use gw_types::{Bounds, ConfigError, Secret, Units};
use policy::{BatchLimits, Batches, Policy, Stored};
use routes::Routes;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

/// Startup texts for failures that only a store can find, as Python words them.
pub mod messages {
    /// The key database is missing, damaged or has another schema.
    pub const KEY_DB: &str = "Unable to open policy key database";
    /// The budget database can't be opened.
    pub const BUDGET_DB: &str = "Unable to open policy budget database";
    /// The minute database can't be opened or holds other limits.
    pub const MINUTES_DB: &str =
        "Unable to open client_limits_db. Check file permissions and the saved minute limits.";
    /// The tables for stored responses or batches can't be opened.
    pub const RESOURCES: &str =
        "Unable to open managed resource tables. Check the budget database.";
}

pub(crate) type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

pub(crate) fn refuse<T>(message: impl Into<String>) -> Result<T, ConfigError> {
    Err(ConfigError(message.into()))
}

/// Load the configuration that `env` describes.
pub fn load(env: &dyn Fn(&str) -> Option<String>) -> Result<Config, ConfigError> {
    load_with(env, false)
}

/// Load the configuration of this process.
pub fn load_process() -> Result<Config, ConfigError> {
    // Without this, a setting that isn't UTF-8 would look like one that isn't set.
    let unreadable = RefCell::new(None);
    let env = |name: &str| match std::env::var(name) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            unreadable.borrow_mut().get_or_insert_with(|| name.to_owned());
            None
        }
    };
    let result = load(&env);
    match unreadable.take() {
        Some(name) => refuse(format!("{name} must be valid UTF-8")),
        None => result,
    }
}

/// Like [`load`]. Pass `external_keys` if this process supplies client keys itself. The policy must
/// then say `"key_source": "external"`. A grant feed in `env` supplies them too.
pub fn load_with(env: Env<'_>, external_keys: bool) -> Result<Config, ConfigError> {
    tables::check()?;
    let feed = feed::load(env)?;
    if feed.is_some() && external_keys {
        return refuse("This process supplies the client keys itself. Unset the grant feed.");
    }
    let external_keys = external_keys || feed.is_some();
    let Some(path) = env("FORGEBENCH_GATEWAY_POLICY") else {
        if external_keys {
            return refuse("An external key registry requires FORGEBENCH_GATEWAY_POLICY");
        }
        return assemble(env, Policy::default(), None);
    };
    if env("FORGEBENCH_GATEWAY_TOKEN").is_some_and(|token| !token.is_empty()) {
        return refuse("Configure either FORGEBENCH_GATEWAY_POLICY or FORGEBENCH_GATEWAY_TOKEN");
    }
    assemble(env, policy::load(&path, env, external_keys)?, feed)
}

pub(crate) fn positive_seconds(env: Env<'_>, name: &str) -> Result<Option<f64>, ConfigError> {
    let Some(raw) = env(name) else { return Ok(None) };
    match text::float(&raw).filter(|value| value.is_finite() && *value > 0.0) {
        Some(value) => Ok(Some(value)),
        None => refuse(format!("{name} must be finite and positive")),
    }
}

fn positive_integer(env: Env<'_>, name: &str) -> Result<Option<u64>, ConfigError> {
    let Some(raw) = env(name) else { return Ok(None) };
    let digits = raw.trim_start_matches('0');
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return refuse(format!("{name} must be a positive integer"));
    }
    match digits.parse() {
        Ok(value) => Ok(Some(value)),
        Err(_) => refuse(format!("Use an integer below 2^64 for {name}")),
    }
}

fn switch(env: Env<'_>, name: &str) -> Result<bool, ConfigError> {
    match env(name).as_deref() {
        None | Some("0") => Ok(false),
        Some("1") => Ok(true),
        Some(_) => refuse(format!("{name} must be 0 or 1")),
    }
}

fn digest(secret: &str) -> [u8; 32] {
    Sha256::digest(secret.as_bytes()).into()
}

/// A setting that chose between Python implementations. Keep refusing typing errors.
fn retired(
    env: Env<'_>,
    name: &str,
    known: &[&str],
    expected: &str,
    notices: &mut Vec<String>,
) -> Result<(), ConfigError> {
    let Some(value) = env(name) else { return Ok(()) };
    if !known.contains(&value.as_str()) {
        return refuse(format!("{name} must be {expected}"));
    }
    notices.push(no_effect(name));
    Ok(())
}

fn no_effect(name: &str) -> String {
    format!("{name} has no effect. You can remove it.")
}

/// `create_app` from the point where the policy is known.
fn assemble(
    env: Env<'_>,
    mut policy: Policy,
    feed: Option<FeedConfig>,
) -> Result<Config, ConfigError> {
    let mut notices = Vec::new();
    if policy.names_pipeline {
        notices.push(no_effect("valkey_pipeline"));
    }
    for (name, known, expected) in [
        ("FORGEBENCH_GATEWAY_HTTP_TRANSPORT", &["httpx", "aiohttp"][..], "httpx or aiohttp"),
        (
            "FORGEBENCH_GATEWAY_JSON_DECODER",
            &["stdlib", "msgspec", "native"],
            "stdlib, msgspec or native",
        ),
        ("FORGEBENCH_GATEWAY_TEXT_COUNTER", &["python", "native"], "python or native"),
    ] {
        retired(env, name, known, expected, &mut notices)?;
    }
    let token = match policy.source {
        Some(_) => String::new(),
        None => routes::gateway_token(env)?,
    };
    let managed_keys = policy.source.is_some();
    let source =
        policy.source.take().unwrap_or_else(|| KeySource::SharedToken(Secret::new(&token)));
    let routes = routes::load(env, &token)?;
    let tools = tool_config(&mut policy, &routes)?;
    let access = access_policy(&mut policy, &routes)?;

    let process = process_config(env, &routes, &mut notices)?;
    let gateway = Bounds {
        rpm: positive_integer(env, "FORGEBENCH_GATEWAY_RPM")?,
        tpm: positive_integer(env, "FORGEBENCH_GATEWAY_TPM")?,
    };
    let gateway = (gateway != Bounds::default()).then_some(gateway);
    let hooks =
        policy.client_limits.is_some() || policy.team_limits.is_some() || policy.budget.is_some();
    if gateway.is_some() && hooks {
        return refuse("Gateway rate limits conflict with custom admission hooks");
    }
    let process = ProcessConfig {
        unversioned_routes: switch(env, "FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES")?,
        litellm_correlation: switch(env, "FORGEBENCH_GATEWAY_LITELLM_CORRELATION")?,
        ..process
    };
    let concurrency = concurrency_config(&mut policy, access.membership.as_ref())?;
    let tokenizer_dir = match env("FORGEBENCH_GATEWAY_TOKENIZER_DIR") {
        Some(path) if !path.starts_with('/') => {
            return refuse("FORGEBENCH_GATEWAY_TOKENIZER_DIR must be an absolute path");
        }
        path => path.map(PathBuf::from),
    };

    let mut reserved: HashSet<[u8; 32]> = routes
        .0
        .iter()
        .flat_map(|(_, route)| route.destinations())
        .map(|target| digest(target.key.expose()))
        .collect();
    let shared_batches = match env("FORGEBENCH_BATCH_API_KEY") {
        None => None,
        Some(_) if !tools.allowed.is_empty() => {
            return refuse("Shared batch resources cannot enforce tool permissions");
        }
        Some(_) if managed_keys => {
            return refuse("Shared batch resources cannot be used with client keys");
        }
        Some(_) if gateway.is_some() => {
            return refuse("Batch settlement is unavailable with admission hooks");
        }
        Some(key) => Some(shared_batches(env, key, &token, &routes, &reserved)?),
    };
    let engine = "FORGEBENCH_GATEWAY_REQUEST_ENGINE";
    retired(env, engine, &["python", "native"], "python or native", &mut notices)?;
    let budget = policy.budget.take();
    let batches = policy.batches.take();
    let batches = batches.map(|b| batch_config(b, budget.as_ref(), &routes, &mut reserved));
    let stored = policy.stored.take();
    let stored = stored.map(|s| stored_config(s, budget.as_ref(), &routes, &mut reserved));
    let (batches, stored) = (batches.transpose()?, stored.transpose()?);
    let metrics_token = env("FORGEBENCH_GATEWAY_METRICS_TOKEN");
    if let Some(metrics) = &metrics_token {
        let name = "FORGEBENCH_GATEWAY_METRICS_TOKEN";
        if !text::is_visible_ascii(metrics) {
            return refuse(format!("{name} must contain only visible ASCII characters"));
        }
        let batch_key = shared_batches.as_ref().is_some_and(|b| b.key.matches(metrics));
        if *metrics == token || batch_key || !reserved.insert(digest(metrics)) {
            return refuse(format!("Use a dedicated {name}"));
        }
    }

    if let Some(token) = feed.as_ref().and_then(|feed| feed.token.as_ref())
        && !reserved.insert(digest(token.expose()))
    {
        return refuse("Use a dedicated FORGEBENCH_GATEWAY_GRANT_FEED_TOKEN");
    }

    let alias_order = routes.0.iter().map(|(alias, _)| alias.clone()).collect();
    let digest_paths = digest_paths(&policy, stored.is_some(), batches.is_some());
    Ok(Config {
        routes: routes.0.into_iter().collect(),
        alias_order,
        auth: AuthConfig { source, feed, reserved, digest_paths },
        discovery: DiscoveryConfig {
            key_info: policy.self_key_info,
            key_info_clients: match &access.membership {
                Some(members) => policy.self_key_info.then(|| members.keys().cloned().collect()),
                None => policy.key_info_clients.take(),
            },
        },
        limits: LimitConfig {
            gateway,
            minutes: minute_config(&mut policy, access.membership.as_ref()),
            concurrency,
            replay: policy.replay.take(),
        },
        access,
        budget,
        tools,
        caches: policy.caches,
        managed: ManagedConfig { stored, batches, shared_batches },
        valkey: policy.valkey.take(),
        process: ProcessConfig {
            metrics_token: metrics_token.as_deref().map(Secret::new),
            tokenizer_dir,
            ..process
        },
        notices,
    })
}

fn digest_paths(policy: &Policy, stored: bool, batches: bool) -> BTreeSet<&'static str> {
    let mut paths = BTreeSet::new();
    if policy.caches.embedding.is_some() {
        paths.insert("/v1/embeddings");
    }
    if policy.caches.chat.is_some() {
        paths.insert("/v1/chat/completions");
    }
    if stored {
        paths.extend(["/v1/responses", STORED_PATH]);
    }
    if batches {
        paths.extend(BATCH_PATHS);
    }
    paths
}

const STORED_PATH: &str = "/v1/responses/{response_id}";
const BATCH_PATHS: [&str; 6] = [
    "/v1/files",
    "/v1/files/{file_id}",
    "/v1/files/{file_id}/content",
    "/v1/batches",
    "/v1/batches/{batch_id}",
    "/v1/batches/{batch_id}/cancel",
];

fn tool_config(policy: &mut Policy, routes: &Routes) -> Result<ToolConfig, ConfigError> {
    let mut allowed = BTreeMap::new();
    for (alias, names) in policy.tool_allowlists.take().unwrap_or_default() {
        if routes.get(&alias).is_none() {
            return refuse("Tool allowlists must use known model aliases");
        }
        let Some(names) = names.as_array() else {
            return refuse("A tool allowlist must be a list of names");
        };
        let valid = names.iter().map(|name| name.as_str().filter(|n| text::is_function_name(n)));
        let Some(listed) = valid.collect::<Option<Vec<_>>>() else {
            return refuse("Invalid function name in tool allowlist");
        };
        let distinct: BTreeSet<String> = listed.iter().map(|&name| name.to_owned()).collect();
        if distinct.len() != listed.len() {
            return refuse("Duplicate function name in tool allowlist");
        }
        allowed.insert(alias, distinct);
    }

    if policy.no_search.aliases.iter().any(|alias| routes.get(alias).is_none()) {
        return refuse("web_search_forbidden must use known model aliases");
    }
    let targets = |alias: &String| routes.get(alias).map(Route::destinations).unwrap_or_default();
    for (setting, aliases, extended) in [
        ("messages_via_chat", &policy.messages_via_chat, false),
        ("checked_chat_streams", &policy.checked_chat_streams, true),
    ] {
        for alias in aliases {
            let targets = targets(alias);
            let all = |family: &str| {
                targets.first().is_some_and(|first| {
                    targets.iter().all(|t| t.family.0 == family && t.model == first.model)
                })
            };
            let customer = targets.len() == 1 && all("openai_compatible");
            let openai = all("openai")
                && targets
                    .first()
                    .is_some_and(|first| tables::supports_openai_bridge(&first.model));
            if !(openai || extended && (all("azure") || customer)) {
                let (provider, single) = if extended {
                    ("OpenAI text Chat or Azure OpenAI", ", or a single openai_compatible target")
                } else {
                    ("OpenAI text Chat", "")
                };
                return refuse(format!(
                    "{setting} requires a single direct {provider} target or pool{single}"
                ));
            }
        }
        if extended && !aliases.iter().all(|alias| allowed.contains_key(alias)) {
            return refuse("checked_chat_streams requires a tool allowlist for each alias");
        }
    }
    for alias in &policy.checked_messages {
        let targets = targets(alias);
        if targets.is_empty() || targets.iter().any(|target| target.family.0 != "anthropic") {
            return refuse("checked_messages requires a direct Anthropic target or pool");
        }
    }
    if !policy.checked_messages.iter().all(|alias| allowed.contains_key(alias)) {
        return refuse("checked_messages requires a tool allowlist for each alias");
    }
    for alias in allowed.keys().filter(|alias| !policy.checked_chat_streams.contains(*alias)) {
        let native = |family: &str| matches!(family, "openai" | "anthropic" | "gemini");
        if !targets(alias).iter().all(|target| native(target.family.0)) {
            return refuse(
                "Tool permissions require native OpenAI, Anthropic or Gemini Chat, \
                 or Azure OpenAI or openai_compatible Chat with checked_chat_streams",
            );
        }
    }
    Ok(ToolConfig {
        allowed,
        messages_via_chat: std::mem::take(&mut policy.messages_via_chat),
        checked_chat_streams: std::mem::take(&mut policy.checked_chat_streams),
        checked_messages: std::mem::take(&mut policy.checked_messages),
        no_search: std::mem::take(&mut policy.no_search),
    })
}

fn access_policy(policy: &mut Policy, routes: &Routes) -> Result<AccessPolicy, ConfigError> {
    let mut tagged: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
    for (alias, route) in &routes.0 {
        if matches!(route, Route::Pool(pool) if pool.is_tagged()) {
            tagged.insert(alias.clone(), BTreeMap::new());
        }
    }
    let grants = policy.team_tags.take();
    if tagged.is_empty() == grants.is_some() {
        return refuse("Configure tagged deployments together with team_deployment_tags");
    }
    for (team, aliases) in grants.unwrap_or_default() {
        for (alias, tag) in aliases {
            let known = matches!(routes.get(&alias), Some(Route::Pool(pool))
                if pool.deployments.iter().any(|d| d.routing_tag.as_ref() == Some(&tag)));
            match tagged.get_mut(&alias).filter(|_| known) {
                Some(teams) => teams.insert(team.clone(), tag),
                None => {
                    return refuse("Unknown tagged alias or routing_tag in team_deployment_tags");
                }
            };
        }
    }
    for (name, limits) in [
        ("client_model_limits", &policy.client_model_limits),
        ("team_model_limits", &policy.team_model_limits),
    ] {
        if limits.keys().any(|(_, alias)| routes.get(alias).is_none()) {
            return refuse(format!("Unknown model alias in {name}"));
        }
    }
    let known = |grants: &Option<BTreeMap<String, BTreeSet<String>>>,
                 test: &dyn Fn(&str) -> bool| {
        grants.iter().flat_map(BTreeMap::values).flatten().all(|entry| test(entry))
    };
    if !known(&policy.team_models, &|alias| routes.get(alias).is_some()) {
        return refuse("Unknown grant in team_models");
    }
    let mut registered = tables::tables().operations.clone();
    if policy.stored.is_some() {
        registered.insert(STORED_PATH);
    }
    if policy.batches.is_some() {
        registered.extend(BATCH_PATHS);
    }
    if policy.budget.as_ref().is_some_and(|budget| !budget.self_usage.is_empty()) {
        registered.insert("/v1/usage/self");
    }
    if policy.self_key_info {
        registered.insert("/v1/key/info");
    }
    if !known(&policy.team_operations, &|path| registered.contains(path)) {
        return refuse("Unknown grant in team_operations");
    }
    Ok(AccessPolicy {
        membership: policy.membership.take(),
        models: policy.team_models.take(),
        operations: policy.team_operations.take(),
        tagged,
        registered,
    })
}

/// Everything that needs no other setting. The caller fills in the switches and tokens.
fn process_config(
    env: Env<'_>,
    routes: &Routes,
    notices: &mut Vec<String>,
) -> Result<ProcessConfig, ConfigError> {
    let max_attempts = match env("FORGEBENCH_GATEWAY_MAX_ATTEMPTS").as_deref() {
        None | Some("1") => 1,
        Some("2") => 2,
        Some("3") => 3,
        Some(_) => return refuse("FORGEBENCH_GATEWAY_MAX_ATTEMPTS must be 1, 2 or 3"),
    };
    let covered = |route: &Route| match route {
        Route::Single(target) => target.replicas.len() < usize::from(max_attempts),
        Route::Pool(_) => true,
    };
    if !routes.0.iter().all(|(_, route)| covered(route)) {
        return refuse("MAX_ATTEMPTS must cover all configured replicas");
    }
    let idle = positive_seconds(env, "FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S")?;
    let start = positive_seconds(env, "FORGEBENCH_GATEWAY_STREAM_START_TIMEOUT_S")?;

    // Python reads these two only when a request needs them, so they never stop startup.
    let mut voice = |name: &str| {
        let raw = env(name)?;
        let value = text::int(&raw);
        if value.is_none() {
            notices.push(format!("{name} must be an integer. The default limit applies."));
        }
        value
    };
    let voice_max_upload_bytes = voice("VOICE_MAX_UPLOAD_BYTES");
    let voice_max_audio_seconds = voice("VOICE_MAX_AUDIO_SECONDS");
    let response_contract = match env("GATEWAY_RESPONSE_CONTRACT").as_deref() {
        Some("off") => ResponseContract::Off,
        Some("observe") => ResponseContract::Observe,
        None | Some("enforce") => ResponseContract::Enforce,
        Some(_) => {
            notices.push(
                "GATEWAY_RESPONSE_CONTRACT must be off, observe or enforce. Using enforce.".into(),
            );
            ResponseContract::Enforce
        }
    };
    let proxy = |lower: &str, upper: &str| {
        let value = env(lower).or_else(|| env(upper))?;
        (!value.is_empty()).then_some(value)
    };
    let secret = |value: Option<String>| value.as_deref().map(Secret::new);
    let path = |name: &str| env(name).filter(|path| !path.is_empty()).map(PathBuf::from);
    Ok(ProcessConfig {
        max_attempts,
        request_timeout: routes::timeout(routes::request_timeout(env)?),
        stream_idle_timeout: idle.map(text::duration),
        stream_start_timeout: start.map(text::duration),
        unversioned_routes: false,
        litellm_correlation: false,
        metrics_token: None,
        tokenizer_dir: None,
        response_contract,
        voice_max_upload_bytes,
        voice_max_audio_seconds,
        proxies: ProxyConfig {
            http: secret(proxy("http_proxy", "HTTP_PROXY")),
            https: secret(proxy("https_proxy", "HTTPS_PROXY")),
            all: secret(proxy("all_proxy", "ALL_PROXY")),
            no_proxy: proxy("no_proxy", "NO_PROXY"),
        },
        tls_cert_file: path("SSL_CERT_FILE"),
        tls_cert_dir: path("SSL_CERT_DIR"),
    })
}

fn concurrency_config(
    policy: &mut Policy,
    membership: Option<&BTreeMap<String, String>>,
) -> Result<Option<ConcurrencyConfig>, ConfigError> {
    let (clients, teams) = (policy.client_concurrency.take(), policy.team_concurrency.take());
    let store = policy.slot_store.take().unwrap_or(SlotLocation::Memory);
    if clients.is_none() && teams.is_none() {
        return Ok(None);
    }
    let mut caps = clients.iter().chain(&teams).flat_map(BTreeMap::values);
    if matches!(store, SlotLocation::Valkey { .. }) && caps.any(|cap| *cap >= 1 << 32) {
        return refuse("Concurrency limit out of range");
    }
    Ok(Some(ConcurrencyConfig {
        clients,
        teams,
        membership: membership.cloned().unwrap_or_default(),
        store,
    }))
}

fn minute_config(
    policy: &mut Policy,
    membership: Option<&BTreeMap<String, String>>,
) -> Option<MinuteConfig> {
    let (clients, teams) = (policy.client_limits.take(), policy.team_limits.take());
    if clients.is_none() && teams.is_none() {
        return None;
    }
    Some(MinuteConfig {
        membership: membership.filter(|_| teams.is_some()).cloned().unwrap_or_default(),
        clients,
        client_models: std::mem::take(&mut policy.client_model_limits),
        teams,
        team_models: std::mem::take(&mut policy.team_model_limits),
        store: policy.minute_store.take().unwrap_or(MinuteLocation::Memory),
    })
}

fn shared_batches(
    env: Env<'_>,
    key: String,
    token: &str,
    routes: &Routes,
    providers: &HashSet<[u8; 32]>,
) -> Result<SharedBatchConfig, ConfigError> {
    if !text::is_visible_ascii(&key) || key == token || providers.contains(&digest(&key)) {
        return refuse("Use a dedicated FORGEBENCH_BATCH_API_KEY");
    }
    let openai = |route: &Route| {
        let first = route.destinations().first().map(|target| (target.family.0, &target.model));
        first.filter(|(family, _)| *family == "openai").map(|(_, model)| model.clone())
    };
    let models: BTreeMap<String, String> =
        routes.0.iter().filter_map(|(alias, r)| Some((alias.clone(), openai(r)?))).collect();
    if models.is_empty() {
        return refuse("Configure an OpenAI model for batch requests");
    }
    let BatchLimits { max_file_bytes, max_lines } = BatchLimits::load(env)?;
    Ok(SharedBatchConfig { key: Secret::new(&key), models, max_file_bytes, max_lines })
}

/// Storage keys must differ from every provider key and from each other.
fn reserve(key: &Secret, reserved: &mut HashSet<[u8; 32]>) -> Result<(), ConfigError> {
    if reserved.insert(digest(key.expose())) {
        return Ok(());
    }
    refuse("Resources require a separate encryption key")
}

/// The Python gateway has the same limit.
const MAX_BATCH_RATE: Units = Units((1 << 63) - 1);

fn batch_config(
    batches: Batches,
    budget: Option<&BudgetConfig>,
    routes: &Routes,
    reserved: &mut HashSet<[u8; 32]>,
) -> Result<BatchConfig, ConfigError> {
    reserve(&batches.key, reserved)?;
    let lists = tables::tables();
    let mut out = BTreeMap::new();
    for (alias, kind) in batches.entries {
        let supported = match kind {
            BatchKind::Chat => &lists.batch_chat,
            BatchKind::Embeddings => &lists.batch_embeddings,
        };
        let Some(model) = routes.openai_model(&alias).filter(|m| supported.contains(m)) else {
            return refuse("Managed batches require a supported single direct OpenAI target");
        };
        let key = ("openai".to_owned(), model.to_owned());
        let (input, output, strict) = match kind {
            BatchKind::Chat => {
                let price = budget.and_then(|budget| budget.text_prices.get(&key));
                let Some(price) = price.filter(|price| price.output.0 != 0) else {
                    return refuse("Managed chat batches require positive text prices");
                };
                (price.input, price.output, price.reserve_max_output)
            }
            BatchKind::Embeddings => {
                let price = budget.and_then(|budget| budget.embedding_prices.get(&key));
                let strict = budget.is_some_and(|budget| budget.strict_embeddings.contains(&key));
                (price.copied().unwrap_or_default(), Units::default(), strict)
            }
        };
        if input.0 == 0 || input > MAX_BATCH_RATE || output > MAX_BATCH_RATE {
            return refuse("Invalid batch rates");
        }
        out.insert(alias, BatchRoute { model: key.1, kind, input, output, strict });
    }
    Ok(BatchConfig {
        key: batches.key,
        poll_seconds: batches.poll_seconds,
        max_file_bytes: batches.limits.max_file_bytes,
        max_lines: batches.limits.max_lines,
        routes: out,
    })
}

fn stored_config(
    stored: Stored,
    budget: Option<&BudgetConfig>,
    routes: &Routes,
    reserved: &mut HashSet<[u8; 32]>,
) -> Result<StoredConfig, ConfigError> {
    reserve(&stored.key, reserved)?;
    let lists = tables::tables();
    let price = |model: &str| {
        budget.and_then(|budget| budget.text_prices.get(&("openai".to_owned(), model.to_owned())))
    };
    let mut out = BTreeMap::new();
    for (alias, entry) in stored.entries {
        let Some(model) = routes.openai_model(&alias).filter(|m| lists.stored.contains(m)) else {
            return refuse("Stored response aliases require an exact, single OpenAI target");
        };
        if entry.retain_text && !lists.stored_text.contains(model) {
            return refuse("Encrypted text continuation requires a supported text model");
        }
        let Some(rate) = price(model).filter(|p| p.input.0 != 0 && p.output.0 != 0) else {
            return refuse("Stored responses require positive OpenAI text rates");
        };
        // Python leaves `reserve_max_output` out of this comparison.
        let rates = |price: &TextPrice| (price.input, price.output);
        let matching = |name: &&str| {
            text::is_snapshot(name, model) && price(name).map(rates) == Some(rates(rate))
        };
        let snapshots: Option<Vec<String>> = entry
            .snapshots
            .iter()
            .map(|name| name.get().filter(matching).map(str::to_owned))
            .collect();
        let Some(snapshots) = snapshots else {
            return refuse("Stored response snapshots require matching text prices");
        };
        let route = StoredRoute {
            model: model.to_owned(),
            input: rate.input,
            cached_input: entry.cached_input,
            output: rate.output,
            snapshots,
            retain_text: entry.retain_text,
        };
        out.insert(alias, route);
    }
    Ok(StoredConfig { key: stored.key, routes: out })
}
