//! The policy file, version 1. The order of checks follows `gateway_core/policy.py`, so that two
//! mistakes in one file give the same message as in Python.

use crate::config::{
    BatchKind, BudgetConfig, BudgetLocation, CacheBounds, CacheConfig, CachePrices, Caps,
    KeySource, MinuteLocation, ReplayConfig, SearchBan, SlotLocation, TextPrice,
};
use crate::json::{self, Int, Json, Text};
use crate::published::{Own, TokenPrices};
use crate::url::{self, ValkeyConfig};
use crate::whole::{is_nonnegative, is_positive, to_u64, to_units};
use crate::{Env, files, refuse, routes, text};
use gw_types::{Bounds, ConfigError, Secret, Units};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

type Members = [(Text, Json)];
type ByModel<T> = BTreeMap<(String, String), T>;
type Grants = BTreeMap<String, BTreeSet<String>>;

const DATABASES: [&str; 4] = ["key_db", "client_limits_db", "idempotency_db", "budget_db"];
const FIELDS: [&str; 43] = [
    "version",
    "key_source",
    "key_db",
    "client_limits_db",
    "idempotency_db",
    "budget_db",
    "team_models",
    "team_operations",
    "client_limits",
    "team_limits",
    "client_concurrency",
    "team_concurrency",
    "client_teams",
    "client_concurrency_dir",
    "client_budgets",
    "team_budgets",
    "model_prices",
    "self_key_info",
    "self_usage_clients",
    "budget_ledger_id",
    "stored_responses",
    "managed_batches",
    "cost_estimate_units_per_usd",
    "response_cost_header",
    "valkey_concurrency_namespace",
    "valkey_budget_namespace",
    "valkey_limits_namespace",
    "valkey_idempotency_namespace",
    "valkey_idempotency_max_entries",
    "valkey_idempotency_max_replay_bytes",
    "valkey_stream_request_ids",
    "valkey_budget_allowances",
    "valkey_pipeline",
    "client_model_limits",
    "team_model_limits",
    "embedding_cache",
    "chat_cache",
    "team_deployment_tags",
    "tool_allowlists",
    "messages_via_chat",
    "checked_chat_streams",
    "checked_messages",
    "web_search_forbidden",
];
/// Largest integer that the Lua scripts keep exact.
const LUA_MAX: Units = Units((1 << 53) - 1);

/// Everything the policy file says. Aliases and paths are not checked against the routes yet.
#[derive(Default)]
pub(crate) struct Policy {
    pub source: Option<KeySource>,
    /// `None` if the policy has no teams, or uses them only for budgets.
    pub membership: Option<BTreeMap<String, String>>,
    pub team_models: Option<Grants>,
    pub team_operations: Option<Grants>,
    pub team_tags: Option<BTreeMap<String, BTreeMap<String, String>>>,
    pub client_limits: Option<BTreeMap<String, Bounds>>,
    pub team_limits: Option<BTreeMap<String, Bounds>>,
    pub client_model_limits: ByModel<Bounds>,
    pub team_model_limits: ByModel<Bounds>,
    pub minute_store: Option<MinuteLocation>,
    pub client_concurrency: Option<BTreeMap<String, u64>>,
    pub team_concurrency: Option<BTreeMap<String, u64>>,
    pub slot_store: Option<SlotLocation>,
    pub replay: Option<ReplayConfig>,
    pub valkey: Option<ValkeyConfig>,
    /// `valkey_pipeline` is present. The native client always pipelines.
    pub names_pipeline: bool,
    pub budget: Option<BudgetConfig>,
    pub caches: CacheConfig,
    pub tool_allowlists: Option<Vec<(String, Json)>>,
    pub messages_via_chat: BTreeSet<String>,
    pub checked_chat_streams: BTreeSet<String>,
    pub checked_messages: BTreeSet<String>,
    pub no_search: SearchBan,
    pub self_key_info: bool,
    /// Set if teams only share a budget and `/v1/key/info` is on.
    pub key_info_clients: Option<BTreeSet<String>>,
    pub stored: Option<Stored>,
    pub batches: Option<Batches>,
}

pub(crate) struct Stored {
    pub key: Secret,
    pub entries: Vec<(String, StoredEntry)>,
}

pub(crate) struct StoredEntry {
    pub cached_input: Units,
    pub snapshots: Vec<Text>,
    pub retain_text: bool,
}

pub(crate) struct Batches {
    pub key: Secret,
    pub entries: Vec<(String, BatchKind)>,
    pub poll_seconds: u32,
    pub limits: BatchLimits,
}

#[derive(Clone, Copy)]
pub(crate) struct BatchLimits {
    pub max_file_bytes: u64,
    pub max_lines: u64,
}

impl BatchLimits {
    pub fn load(env: Env<'_>) -> Result<Self, ConfigError> {
        let read = |name: &str, default: u64| match env(name) {
            None => Ok(default),
            Some(raw) => match text::int(&raw).and_then(|value| u64::try_from(value).ok()) {
                None | Some(0) => refuse(format!("{name} must be a positive integer")),
                Some(value) => Ok(value),
            },
        };
        Ok(Self {
            max_file_bytes: read("BATCH_FILE_MAX_BYTES", 50 << 20)?,
            max_lines: read("BATCH_MAX_LINES", 50_000)?,
        })
    }
}

/// One policy document.
struct Data(Vec<(Text, Json)>);

impl Data {
    fn get(&self, field: &str) -> Option<&Json> {
        json::member(&self.0, field)
    }

    fn has(&self, field: &str) -> bool {
        self.get(field).is_some()
    }

    /// An object whose names are all identifiers, or `None` if the field is missing.
    fn mapping(&self, field: &str) -> Result<Option<Vec<(String, &Json)>>, ConfigError> {
        let Some(value) = self.get(field) else { return Ok(None) };
        match value.as_object().and_then(named) {
            Some(members) => Ok(Some(members)),
            None => refuse(format!("Expected an object with nonempty identifiers for {field}")),
        }
    }

    fn boolean(&self, field: &str) -> Result<bool, ConfigError> {
        match self.get(field).map_or(Some(false), Json::as_bool) {
            Some(value) => Ok(value),
            None => refuse(format!("Expected a boolean for {field}")),
        }
    }
}

/// The members, if every name is an identifier.
fn named(members: &Members) -> Option<Vec<(String, &Json)>> {
    let one = |(name, value)| text::is_identifier(name).then(|| (name.text.clone(), value));
    members.iter().map(|(name, value)| one((name, value))).collect()
}

/// A list of distinct identifiers.
fn distinct(value: &Json) -> Option<BTreeSet<String>> {
    let items = value.as_array()?;
    let mut names = BTreeSet::new();
    for item in items {
        let Json::Str(name) = item else { return None };
        if !text::is_identifier(name) || !names.insert(name.text.clone()) {
            return None;
        }
    }
    Some(names)
}

fn read(path: &Path) -> Result<Data, ConfigError> {
    let contents = files::read_policy(path)?;
    let Ok(document) = json::parse(&contents, false) else {
        return refuse("Invalid policy JSON");
    };
    let data = match document {
        Json::Object(members) if json::only(&members, &FIELDS) => Data(members),
        _ => return refuse("Invalid policy fields"),
    };
    if !data.has("version") {
        return refuse("Invalid policy fields");
    }
    if let Some(source) = data.get("key_source") {
        if source.as_str() != Some("external") || data.has("key_db") {
            return refuse("Configure either key_db or key_source set to external");
        }
        if data.has("stored_responses") || data.has("managed_batches") {
            return refuse("Stored responses and managed batches require key_db");
        }
    } else if !data.has("key_db") {
        return refuse("Invalid policy fields");
    }
    if data.get("version") != Some(&Json::Int(Int::Small(1))) {
        return refuse("Unsupported policy version");
    }
    Ok(data)
}

fn cache(data: &Data, field: &str, kind: &str) -> Result<Option<CacheBounds>, ConfigError> {
    let Some(_) = data.mapping(field)? else { return Ok(None) };
    let bounds = data.get(field).and_then(Json::as_object).unwrap_or_default();
    let get = |name: &str| json::member(bounds, name);
    let known = json::only(bounds, &["ttl_seconds", "max_bytes", "max_entries", "coalesce"]);
    let (Some(ttl), true) = (get("ttl_seconds"), known) else {
        return refuse(format!(
            "Expected ttl_seconds and optional max_entries, max_bytes and coalesce in {field}"
        ));
    };
    let Some(coalesce) = get("coalesce").map_or(Some(false), Json::as_bool) else {
        return refuse(format!("Expected a boolean for {field}.coalesce"));
    };
    let size = |name: &str, default: u64| match get(name) {
        None => Ok(default),
        Some(value) if is_positive(value) => to_u64(value, &format!("{field}.{name}")),
        Some(_) => refuse(format!("Expected a positive integer for {name}")),
    };
    let max_entries = size("max_entries", 256)?;
    let max_bytes = size("max_bytes", 8 << 20)?;
    if !is_positive(ttl) {
        return refuse("Expected a positive integer for ttl_seconds");
    }
    let ttl = to_u64(ttl, "ttl_seconds").ok().and_then(|ttl| u32::try_from(ttl).ok());
    match ttl.filter(|ttl| *ttl <= 86_400) {
        Some(ttl_seconds) => {
            Ok(Some(CacheBounds { ttl_seconds, max_entries, max_bytes, coalesce }))
        }
        None => refuse(format!("{kind} cache TTL exceeds one day")),
    }
}

fn tag_grants(
    value: &Json,
    teams: &BTreeSet<&str>,
) -> Result<BTreeMap<String, BTreeMap<String, String>>, ConfigError> {
    let configured = value.as_object().unwrap_or_default();
    let names: Option<BTreeSet<&str>> = configured.iter().map(|(team, _)| team.get()).collect();
    if teams.is_empty() || names.as_ref() != Some(teams) {
        return refuse("Expected team_deployment_tags for exactly the teams in client_teams");
    }
    let mut grants = BTreeMap::new();
    for (team, aliases) in configured {
        let Some(aliases) = aliases.as_object().filter(|_| !team.text.contains('*')) else {
            return refuse("Expected a team mapped to an alias object in team_deployment_tags");
        };
        if aliases.iter().any(|(a, _)| !text::is_identifier(a) || a.text.contains('*')) {
            return refuse("Expected exact aliases in team_deployment_tags");
        }
        let tags = aliases
            .iter()
            .map(|(alias, tag)| Ok((alias.text.clone(), routes::routing_tag(tag)?)))
            .collect::<Result<_, ConfigError>>()?;
        grants.insert(team.text.clone(), tags);
    }
    Ok(grants)
}

fn grants(data: &Data, field: &str) -> Result<Option<Grants>, ConfigError> {
    let Some(members) = data.mapping(field)? else { return Ok(None) };
    let list = |value: &Json| -> Option<BTreeSet<String>> {
        let one = |item: &Json| match item {
            Json::Str(item) if text::is_text(item) => Some(item.text.clone()),
            _ => None,
        };
        value.as_array()?.iter().map(one).collect()
    };
    let grants: Option<Grants> =
        members.into_iter().map(|(team, items)| Some((team, list(items)?))).collect();
    match grants {
        Some(grants) => Ok(Some(grants)),
        None => refuse(format!("Expected lists of nonempty strings in {field}")),
    }
}

fn minute_limit(value: &Json, field: &str) -> Result<Bounds, ConfigError> {
    let bounds = value.as_object().unwrap_or_default();
    if bounds.is_empty()
        || !json::only(bounds, &["rpm", "tpm"])
        || !bounds.iter().all(|(_, value)| is_positive(value))
    {
        return refuse(format!("Expected positive integer rpm or tpm in {field}"));
    }
    let get = |name: &str| json::member(bounds, name).map(|value| to_u64(value, field)).transpose();
    Ok(Bounds { rpm: get("rpm")?, tpm: get("tpm")? })
}

fn minute_limits(
    data: &Data,
    field: &str,
) -> Result<Option<BTreeMap<String, Bounds>>, ConfigError> {
    let Some(members) = data.mapping(field)? else { return Ok(None) };
    let limits = members.into_iter().map(|(name, value)| Ok((name, minute_limit(value, field)?)));
    limits.collect::<Result<_, _>>().map(Some)
}

fn model_limits(
    data: &Data,
    owner: &str,
    limits: Option<&BTreeMap<String, Bounds>>,
) -> Result<ByModel<Bounds>, ConfigError> {
    let field = format!("{owner}_model_limits");
    let Some(rules) = data.mapping(&field)? else { return Ok(BTreeMap::new()) };
    let known = |name: &String| limits.is_some_and(|limits| limits.contains_key(name));
    if rules.is_empty() || !rules.iter().all(|(name, _)| known(name)) {
        return refuse(format!("Model limits require a minute limit for each listed {owner}"));
    }
    let mut out = BTreeMap::new();
    for (account, aliases) in rules {
        let Some(aliases) = aliases.as_object().and_then(named).filter(|a| !a.is_empty()) else {
            return refuse(format!("Expected model aliases in {field}"));
        };
        for (alias, bounds) in aliases {
            out.insert((account.clone(), alias), minute_limit(bounds, &field)?);
        }
    }
    Ok(out)
}

fn concurrency(data: &Data, field: &str) -> Result<Option<BTreeMap<String, u64>>, ConfigError> {
    let Some(members) = data.mapping(field)? else { return Ok(None) };
    if !members.iter().all(|(_, cap)| is_positive(cap)) {
        return refuse(format!("Expected positive integer caps in {field}"));
    }
    let caps = members.into_iter().map(|(name, cap)| Ok((name, to_u64(cap, field)?)));
    caps.collect::<Result<_, _>>().map(Some)
}

fn caps(data: &Data, field: &str) -> Result<BTreeMap<String, Caps>, ConfigError> {
    let Some(limits) = data.mapping(field)? else { return Ok(BTreeMap::new()) };
    let valid = |value: &Json| {
        let bounds = value.as_object().unwrap_or_default();
        !bounds.is_empty()
            && json::only(bounds, &["daily", "monthly"])
            && bounds.iter().all(|(_, cap)| is_nonnegative(cap))
    };
    if limits.is_empty() || !limits.iter().all(|(_, value)| valid(value)) {
        return refuse(format!("Expected nonnegative integer daily or monthly caps in {field}"));
    }
    let one = |value: &Json| {
        let bounds = value.as_object().unwrap_or_default();
        let get = |name| json::member(bounds, name).map(|cap| to_units(cap, field)).transpose();
        Ok(Caps { daily: get("daily")?, monthly: get("monthly")? })
    };
    limits.into_iter().map(|(name, value)| Ok((name, one(value)?))).collect()
}

fn search_ban(data: &Data) -> Result<SearchBan, ConfigError> {
    let Some(value) = data.get("web_search_forbidden") else { return Ok(SearchBan::default()) };
    let members = value.as_object().unwrap_or_default();
    let list = |name: &str| json::member(members, name).map_or(Some(BTreeSet::new()), distinct);
    match (list("clients"), list("aliases")) {
        (Some(clients), Some(aliases))
            if json::only(members, &["clients", "aliases"])
                && !(clients.is_empty() && aliases.is_empty()) =>
        {
            Ok(SearchBan { clients, aliases })
        }
        _ => refuse("Expected lists of distinct clients or aliases in web_search_forbidden"),
    }
}

#[derive(Default)]
struct Prices {
    text: ByModel<TextPrice>,
    embeddings: ByModel<Units>,
    speech: ByModel<Units>,
    strict_embeddings: BTreeSet<(String, String)>,
}

/// More than the context window of any model.
const LARGEST_WINDOW: u64 = 1 << 21;
/// Anthropic lets some models read this much if a request asks for it.
const LONG_CONTEXT: u64 = 1_000_000;

/// OpenAI and Anthropic both list $10 for 1,000 searches. Budgets have no currency without
/// `cost_estimate_units_per_usd`.
fn listed_search_price(provider: &str, units_per_usd: Option<u64>) -> Option<Units> {
    let units = units_per_usd.filter(|_| matches!(provider, "openai" | "anthropic"))?;
    Some(Units(u128::from(units.div_ceil(100))))
}

fn prices(data: &Data, units_per_usd: Option<u64>) -> Result<Prices, ConfigError> {
    const FIELD: &str = "model_prices";
    let mut out = Prices::default();
    let providers = data.mapping(FIELD)?.unwrap_or_default();
    if providers.is_empty() {
        return refuse("Expected at least one model price");
    }
    for (provider, models) in providers {
        let Some(models) = models.as_object().and_then(named).filter(|m| !m.is_empty()) else {
            return refuse("Expected upstream model identifiers in model_prices");
        };
        for (model, by_type) in models {
            let by_type = by_type.as_object().unwrap_or_default();
            let mode = "reserve_max_output";
            let types = ["text", "embeddings_input_per_token", "speech_per_character", mode];
            // The mode alone prices nothing.
            let priced = by_type.iter().any(|(name, _)| name.get() != Some(mode));
            if !priced || !json::only(by_type, &types) {
                return refuse("Expected text, embeddings or speech prices in model_prices");
            }
            // Next to the prices it applies to all of them. In a text price it applies to that one.
            let Some(strict) = json::member(by_type, mode).map_or(Some(true), Json::as_bool) else {
                return refuse("Expected a boolean for reserve_max_output");
            };
            let key = (provider.clone(), model);
            if let Some(rate) = json::member(by_type, "text") {
                let listed = listed_search_price(&key.0, units_per_usd);
                out.text.insert(key.clone(), text_price(&key, rate, strict, listed)?);
            }
            if let Some(rate) = json::member(by_type, "embeddings_input_per_token") {
                if !is_nonnegative(rate) {
                    return refuse("Expected a nonnegative integer embeddings price");
                }
                out.embeddings.insert(key.clone(), to_units(rate, FIELD)?);
                if strict {
                    out.strict_embeddings.insert(key.clone());
                }
            }
            if let Some(rate) = json::member(by_type, "speech_per_character") {
                if !matches!(provider.as_str(), "openai" | "elevenlabs") || !is_nonnegative(rate) {
                    return refuse(
                        "Expected a nonnegative integer speech price for OpenAI or ElevenLabs",
                    );
                }
                out.speech.insert(key, to_units(rate, FIELD)?);
            }
        }
    }
    Ok(out)
}

/// The policy's own prices for cached input and long prompts. A price that can't be right is
/// refused, because it would make every balance wrong without a sign.
fn own_prices<'a>(
    given: &dyn Fn(&str) -> Option<&'a Json>,
    input: Units,
    output: Units,
) -> Result<Own, ConfigError> {
    let price = |name: &str| match given(name) {
        None => Ok(None),
        Some(value) if is_nonnegative(value) => Ok(Some(to_units(value, name)?.0)),
        Some(_) => refuse(format!("Expected a nonnegative integer for {name}")),
    };
    let read = price("cache_read_per_token")?;
    let write_short = price("cache_write_short_per_token")?;
    let write_long = price("cache_write_long_per_token")?;
    if read.is_some_and(|read| read > input.0) {
        return refuse(
            "cache_read_per_token is above input_per_token. A cached token never costs more",
        );
    }
    if [write_short, write_long].iter().flatten().any(|write| *write < input.0) {
        return refuse(
            "A cache write is below input_per_token. A written token never costs less. If the unit is \
             too coarse for a price, leave the field out or use more units per dollar",
        );
    }
    if write_short.zip(write_long).is_some_and(|(short, long)| long < short) {
        return refuse("cache_write_long_per_token is below cache_write_short_per_token");
    }
    let above = match given("long_prompt_tokens") {
        None => None,
        Some(value) if is_positive(value) => Some(to_u64(value, "long_prompt_tokens")?),
        Some(_) => return refuse("Expected a positive integer for long_prompt_tokens"),
    };
    let long = (price("long_prompt_input_per_token")?, price("long_prompt_output_per_token")?);
    let long_prompt = match (above, long) {
        (None, (None, None)) => None,
        (Some(above), (Some(more), Some(output_more))) => {
            if more < input.0 || output_more < output.0 {
                return refuse("Prices for long prompts are below the normal ones");
            }
            Some((above, more, output_more))
        }
        _ => {
            return refuse(
                "Set long_prompt_tokens, long_prompt_input_per_token and \
                 long_prompt_output_per_token together",
            );
        }
    };
    Ok(Own { read, write_short, write_long, long_prompt })
}

fn text_price(
    (provider, model): &(String, String),
    rate: &Json,
    strict: bool,
    listed_search: Option<Units>,
) -> Result<TextPrice, ConfigError> {
    let rate = rate.as_object().unwrap_or_default();
    let get = |name: &str| json::member(rate, name);
    let known = json::only(
        rate,
        &[
            "input_per_token",
            "output_per_token",
            "reserve_max_output",
            "max_output_tokens",
            "limit_output_tokens",
            "web_search_per_call",
            "max_web_searches",
            "cache_read_per_token",
            "cache_write_short_per_token",
            "cache_write_long_per_token",
            "long_prompt_tokens",
            "long_prompt_input_per_token",
            "long_prompt_output_per_token",
        ],
    );
    let (Some(input), Some(output), true) =
        (get("input_per_token"), get("output_per_token"), known)
    else {
        return refuse(
            "Expected input_per_token, output_per_token and optional reserve_max_output, \
             max_output_tokens, limit_output_tokens, prices for cached input and long prompts, \
             web_search_per_call or max_web_searches",
        );
    };
    if !is_nonnegative(input) || !is_nonnegative(output) {
        return refuse("Use nonnegative whole units per token in the ledger's pricing unit.");
    }
    let field = "model_prices";
    let given = |name: &str| get(name).filter(|value| !matches!(value, Json::Null));
    let own_search = match given("web_search_per_call") {
        None => None,
        Some(price) if is_nonnegative(price) => Some(to_units(price, field)?),
        Some(_) => return refuse("Expected a nonnegative integer for web_search_per_call"),
    };
    let max_web_searches = match get("max_web_searches") {
        None => 10,
        Some(most) => match to_u64(most, "").ok().filter(|n| (1..=1000).contains(n)) {
            Some(count) if is_positive(most) => count,
            _ => return refuse("Expected 1 to 1000 for max_web_searches"),
        },
    };
    let Some(reserve_max_output) = get("reserve_max_output").map_or(Some(strict), Json::as_bool)
    else {
        return refuse("Expected a boolean for reserve_max_output");
    };
    let tokens = |name: &str| match given(name) {
        None => Ok(None),
        Some(value) => {
            let count = Some(value).filter(|value| is_positive(value));
            let count = count.and_then(|value| to_u64(value, "").ok()).filter(|n| *n < 1 << 53);
            count.map(Some).ok_or(format!("Expected a positive integer for {name}"))
        }
    };
    let published = crate::tables::model_limits(provider, model);
    let max_output_tokens = tokens("max_output_tokens").map_err(ConfigError)?;
    let limit_output_tokens = tokens("limit_output_tokens").map_err(ConfigError)?;
    let window = published.map_or(LARGEST_WINDOW, |(_, window)| window);
    let (input, output) = (to_units(input, field)?, to_units(output, field)?);
    let own = own_prices(&given, input, output)?;
    let ratios = crate::published::ratios(provider, model);
    let named = [own.read, own.write_short, own.write_long].iter().filter(|p| p.is_some()).count();
    let cache_prices = match (named, ratios) {
        (3, _) => CachePrices::Policy,
        (0, None) => CachePrices::Full,
        (0, Some(_)) => CachePrices::Published,
        _ => CachePrices::Both,
    };
    // A price so large that its fractions don't fit is above every budget. The full price will do.
    let (tokens, long_prompt) = crate::published::token_prices((input.0, output.0), ratios, own)
        .unwrap_or((TokenPrices::flat(input.0, output.0), None));
    let writes_cost_more = tokens.write_short > tokens.input || tokens.write_long > tokens.input;
    Ok(TextPrice {
        input,
        output,
        tokens,
        long_prompt,
        // Anthropic writes only what a request marks.
        writes_unasked: writes_cost_more && provider != "anthropic",
        cache_prices,
        reserve_max_output,
        max_output_tokens: max_output_tokens.or(published.map(|(reply, _)| reply)),
        context_window: if provider == "anthropic" { window.max(LONG_CONTEXT) } else { window },
        limit_output_tokens,
        web_search_per_call: own_search.or(listed_search),
        web_search_listed: own_search.is_none() && listed_search.is_some(),
        max_web_searches,
    })
}

fn namespace(value: &Json, field: &str) -> Result<String, ConfigError> {
    match value.as_str() {
        Some(name) if text::is_namespace(name) => Ok(name.into()),
        _ => refuse(format!("Invalid {field}")),
    }
}

/// Stores on the shared primary. The caller has already read the budget namespace.
fn shared_stores(data: &Data, env: Env<'_>, policy: &mut Policy) -> Result<(), ConfigError> {
    let get = |field: &str| data.get(field).map(|value| namespace(value, field)).transpose();
    let slots = get("valkey_concurrency_namespace")?;
    let minutes = get("valkey_limits_namespace")?;
    if minutes.is_some() && data.has("client_limits_db") {
        return refuse("Choose one minute limit store");
    }
    let replay = get("valkey_idempotency_namespace")?;
    if replay.is_some() && data.has("idempotency_db") {
        return refuse("Choose one idempotency store");
    }
    let bounded = |name: &str, default: u64, bound: u64| {
        let field = format!("valkey_idempotency_{name}");
        let Some(value) = data.get(&field) else { return Ok(default) };
        let value = to_u64(value, &field).ok().filter(|value| (1..bound).contains(value));
        match value.filter(|_| replay.is_some()) {
            Some(value) => Ok(value),
            None => refuse(format!("Invalid {field} for shared idempotency")),
        }
    };
    let max_entries = bounded("max_entries", 10_000, 1 << 32)?;
    let max_replay_bytes = bounded("max_replay_bytes", 0, 1 << 53)?;

    let mut field = "FORGEBENCH_GATEWAY_VALKEY_URL";
    let budget_only = slots.is_none() && minutes.is_none() && replay.is_none();
    if env("FORGEBENCH_GATEWAY_BUDGET_URL").is_some() {
        if !budget_only || env(field).is_some() {
            return refuse("Set only FORGEBENCH_GATEWAY_VALKEY_URL for shared stores");
        }
        field = "FORGEBENCH_GATEWAY_BUDGET_URL";
    }
    let Some(address) = url::parse(&env(field).unwrap_or_default()) else {
        return refuse(format!("Invalid {field}"));
    };
    policy.valkey = Some(address);
    policy.slot_store = slots.map(|namespace| SlotLocation::Valkey { namespace });
    policy.minute_store = minutes.map(|namespace| MinuteLocation::Valkey { namespace });
    policy.replay =
        replay.map(|namespace| ReplayConfig::Valkey { namespace, max_entries, max_replay_bytes });
    Ok(())
}

fn stored(value: &Json, env: Env<'_>) -> Result<Stored, ConfigError> {
    let entries = value.as_object().unwrap_or_default();
    if entries.is_empty() {
        return refuse("Expected managed stored response aliases");
    }
    let mut out = Vec::with_capacity(entries.len());
    for (alias, item) in entries {
        let fields = item.as_object().unwrap_or_default();
        let known =
            json::only(fields, &["cached_input_per_token", "snapshots", "retain_encrypted_text"]);
        let cached = json::member(fields, "cached_input_per_token").filter(|v| is_nonnegative(v));
        let (Some(cached), true) = (cached, known && !text::strip(&alias.text).is_empty()) else {
            return refuse("Expected stored response alias and cached_input_per_token");
        };
        let retain = json::member(fields, "retain_encrypted_text");
        let Some(retain_text) = retain.map_or(Some(false), Json::as_bool) else {
            return refuse("Expected a boolean for retain_encrypted_text");
        };
        let mut snapshots: Vec<Text> = Vec::new();
        let listed = json::member(fields, "snapshots");
        for item in listed.map_or(Some(&[][..]), Json::as_array).unwrap_or(&[Json::Null]) {
            match item {
                Json::Str(name) if !snapshots.contains(name) => snapshots.push(name.clone()),
                _ => return refuse("Invalid stored model snapshots"),
            }
        }
        let cached_input = to_units(cached, "cached_input_per_token")?;
        out.push((alias.text.clone(), StoredEntry { cached_input, snapshots, retain_text }));
    }
    let key = storage_key(env, "FORGEBENCH_STORED_RESPONSES_KEY")?;
    Ok(Stored { key, entries: out })
}

fn storage_key(env: Env<'_>, name: &str) -> Result<Secret, ConfigError> {
    let key = env(name).unwrap_or_default();
    if !text::is_fernet_key(&key) {
        return refuse(format!("Set a private Fernet key in {name}"));
    }
    Ok(Secret::new(&key))
}

fn batches(value: &Json, env: Env<'_>) -> Result<Batches, ConfigError> {
    let one = |(alias, kind): &(Text, Json)| {
        let kind = match kind.as_str()? {
            "chat" => BatchKind::Chat,
            "embeddings" => BatchKind::Embeddings,
            _ => return None,
        };
        (!text::strip(&alias.text).is_empty()).then(|| (alias.text.clone(), kind))
    };
    let entries: Option<Vec<_>> = value.as_object().and_then(|e| e.iter().map(one).collect());
    let Some(entries) = entries.filter(|entries| (1..=256).contains(&entries.len())) else {
        return refuse("Expected managed batch aliases with chat or embeddings mode");
    };
    let key = storage_key(env, "FORGEBENCH_BATCH_STORAGE_KEY")?;
    let limits = BatchLimits::load(env)?;
    let poll = env("FORGEBENCH_BATCH_POLL_SECONDS").unwrap_or_else(|| "60".into());
    let canonical = poll == "0" || (!poll.starts_with('0') && poll.len() <= 4);
    let seconds = (canonical && poll.bytes().all(|b| b.is_ascii_digit()))
        .then(|| poll.parse::<u32>().ok())
        .flatten()
        .filter(|seconds| *seconds == 0 || (10..=3600).contains(seconds));
    let Some(poll_seconds) = seconds else {
        return refuse("FORGEBENCH_BATCH_POLL_SECONDS must be 0 or between 10 and 3600");
    };
    let limits = BatchLimits {
        max_file_bytes: limits.max_file_bytes.min(4 << 20),
        max_lines: limits.max_lines.min(1000),
    };
    Ok(Batches { key, entries, poll_seconds, limits })
}

/// Read and check the policy at `path`. `external` means that the caller supplies client keys.
#[allow(clippy::too_many_lines)] // One pass in Python's order. Splitting it would hide the order.
pub(crate) fn load(path: &str, env: Env<'_>, external: bool) -> Result<Policy, ConfigError> {
    let path = Text { text: path.into(), valid: true };
    let policy_path = files::absolute_text(&path, "policy file")?;
    let data = read(&policy_path)?;
    if external != data.has("key_source") {
        return refuse(
            "An external key registry and key_source set to external must be configured together",
        );
    }
    let mut policy = Policy::default();
    for (name, aliases) in [
        ("messages_via_chat", &mut policy.messages_via_chat),
        ("checked_chat_streams", &mut policy.checked_chat_streams),
        ("checked_messages", &mut policy.checked_messages),
    ] {
        if let Some(value) = data.get(name) {
            match distinct(value) {
                Some(names) => *aliases = names,
                None => return refuse(format!("Expected distinct model aliases for {name}")),
            }
        }
    }
    policy.no_search = search_ban(&data)?;
    policy.tool_allowlists = data
        .mapping("tool_allowlists")?
        .map(|rules| rules.into_iter().map(|(alias, names)| (alias, names.clone())).collect());
    policy.self_key_info = data.boolean("self_key_info")?;
    policy.caches.embedding = cache(&data, "embedding_cache", "Embedding")?;
    policy.caches.chat = cache(&data, "chat_cache", "Chat")?;

    let mut members = BTreeMap::new();
    for (client, team) in data.mapping("client_teams")?.unwrap_or_default() {
        match team {
            Json::Str(team) if text::is_identifier(team) => {
                members.insert(client, team.text.clone());
            }
            _ => return refuse("Expected team identifiers in client_teams"),
        }
    }
    let teams: BTreeSet<&str> = members.values().map(String::as_str).collect();
    policy.team_tags =
        data.get("team_deployment_tags").map(|value| tag_grants(value, &teams)).transpose()?;
    policy.team_models = grants(&data, "team_models")?;
    policy.team_operations = grants(&data, "team_operations")?;
    policy.client_limits = minute_limits(&data, "client_limits")?;
    policy.team_limits = minute_limits(&data, "team_limits")?;
    policy.client_model_limits = model_limits(&data, "client", policy.client_limits.as_ref())?;
    policy.team_model_limits = model_limits(&data, "team", policy.team_limits.as_ref())?;
    policy.client_concurrency = concurrency(&data, "client_concurrency")?;
    policy.team_concurrency = concurrency(&data, "team_concurrency")?;

    let clients = caps(&data, "client_budgets")?;
    let team_budgets = caps(&data, "team_budgets")?;
    // An empty object was refused above, so a configured budget is never empty.
    let budgets = !clients.is_empty() || !team_budgets.is_empty();
    let response_cost_header = data.boolean("response_cost_header")?;
    let units = data.get("cost_estimate_units_per_usd");
    if response_cost_header && units.is_none() {
        return refuse("response_cost_header requires cost_estimate_units_per_usd");
    }
    let units_per_usd = match units {
        None => None,
        Some(value) => {
            let value = to_u64(value, "")
                .ok()
                .filter(|value| budgets && (0..=18).any(|places| 10u64.pow(places) == *value));
            if value.is_none() {
                return refuse(
                    "cost_estimate_units_per_usd requires spend limits and a power of ten from 1 to 10^18",
                );
            }
            value
        }
    };
    let shared = data.get("valkey_budget_namespace");
    let flag = |field: &str| match data.get(field) {
        None => Ok(false),
        Some(value) => match value.as_bool().filter(|_| shared.is_some()) {
            Some(value) => Ok(value),
            None => refuse(format!("{field} requires a boolean and valkey_budget_namespace")),
        },
    };
    let stream_request_ids = flag("valkey_stream_request_ids")?;
    let allowances = flag("valkey_budget_allowances")?;
    let on_valkey = data.0.iter().any(|(name, _)| {
        name.text.starts_with("valkey_idempotency_")
            || (name.text.starts_with("valkey_") && name.text.ends_with("_namespace"))
    });
    if let Some(value) = data.get("valkey_pipeline") {
        if !on_valkey || value.as_bool().is_none() {
            return refuse("valkey_pipeline requires a boolean and a Valkey namespace");
        }
        policy.names_pipeline = true;
    }
    let shared = shared.map(|value| namespace(value, "valkey_budget_namespace")).transpose()?;
    let priced = data.has("model_prices");
    if shared.is_some() {
        if ["budget_db", "budget_ledger_id", "stored_responses", "managed_batches"]
            .iter()
            .any(|field| data.has(field))
        {
            return refuse(
                "Valkey spend limits cannot share a SQLite ledger or its managed resources",
            );
        }
        if !budgets || !priced {
            return refuse("Configure shared spend limits with model_prices");
        }
    } else if budgets != data.has("budget_db") || budgets != priced {
        return refuse("Configure spend limits with budget_db and model_prices");
    }
    let ledger_id = data.get("budget_ledger_id");
    if data.has("stored_responses") && ledger_id.is_none() {
        return refuse("Stored responses require a pinned budget_ledger_id");
    }
    if data.has("managed_batches") && ledger_id.is_none() {
        return refuse("Managed batches require a pinned budget_ledger_id");
    }
    let ledger_id = match ledger_id {
        None => None,
        Some(_) if !budgets => return refuse("budget_ledger_id requires spend limits"),
        Some(value) => match value.as_str().filter(|id| text::is_ledger_id(id)) {
            Some(id) => Some(id.to_owned()),
            None => return refuse("Invalid budget_ledger_id"),
        },
    };

    let has_teams = data.has("client_teams");
    let team_settings = policy.team_models.is_some()
        || policy.team_operations.is_some()
        || policy.team_tags.is_some()
        || policy.team_limits.is_some()
        || policy.team_concurrency.is_some();
    if has_teams != (team_settings || !team_budgets.is_empty()) {
        return refuse("Configure client_teams with team limits or grants");
    }
    let visible = data.get("self_usage_clients").and_then(Json::as_array);
    let strings = |item: &Json| matches!(item, Json::Str(name) if text::is_identifier(name));
    if data.has("self_usage_clients") && !visible.is_some_and(|items| items.iter().all(strings)) {
        return refuse("Expected a list of client IDs in self_usage_clients");
    }
    let self_usage = data.get("self_usage_clients").map_or(Some(BTreeSet::new()), distinct);
    let eligible =
        |name: &String| clients.contains_key(name) && (!has_teams || members.contains_key(name));
    let Some(self_usage) = self_usage.filter(|names| names.iter().all(eligible)) else {
        return refuse("Expected distinct eligible client budget IDs in self_usage_clients");
    };
    if policy.team_limits.is_some() && teams.is_empty() {
        return refuse("Team minute limits require team members");
    }
    if !team_budgets.is_empty() {
        if teams.is_empty() || !teams.iter().all(|team| team_budgets.contains_key(*team)) {
            return refuse("Team spend limits require a budget for every configured team");
        }
        if !clients.keys().all(|client| members.contains_key(client)) {
            return refuse(
                "Every ID in client_budgets must also appear in client_teams when using team budgets",
            );
        }
    }
    // team_deployment_tags already names exactly these teams.
    let complete = |field: &str, found: Option<bool>| match found {
        Some(false) => refuse(format!("Missing team entry in {field}")),
        _ => Ok(()),
    };
    macro_rules! covers {
        ($map:expr) => {
            $map.as_ref().map(|map| teams.iter().all(|team| map.contains_key(*team)))
        };
    }
    complete("team_models", covers!(policy.team_models))?;
    complete("team_operations", covers!(policy.team_operations))?;
    complete("team_limits", covers!(policy.team_limits))?;
    complete("team_concurrency", covers!(policy.team_concurrency))?;

    macro_rules! any_entry {
        ($($map:expr),+) => { $($map.as_ref().is_some_and(|map| !map.is_empty()))||+ };
    }
    let minutes = any_entry!(policy.client_limits, policy.team_limits);
    if (data.has("client_limits_db") || data.has("valkey_limits_namespace")) && !minutes {
        return refuse("Shared minute limits require client or team minute limits");
    }
    let (directory, slots) =
        (data.get("client_concurrency_dir"), data.has("valkey_concurrency_namespace"));
    if directory.is_some() && slots {
        return refuse("Choose one shared concurrency store");
    }
    if (directory.is_some() || slots)
        && !any_entry!(policy.client_concurrency, policy.team_concurrency)
    {
        return refuse("Shared concurrency requires client or team concurrency caps");
    }

    let mut paths: Vec<(&'static str, PathBuf)> = Vec::new();
    for field in DATABASES {
        if let Some(value) = data.get(field) {
            paths.push((field, files::absolute(value, field)?));
        }
    }
    files::check_databases(&paths, &policy_path)?;
    let directory = match directory {
        None => None,
        Some(value) => {
            let path = files::absolute(value, "client_concurrency_dir")?;
            files::private_directory(&path)?;
            Some(path)
        }
    };
    let path = |field: &str| paths.iter().find(|(name, _)| *name == field).map(|(_, p)| p.clone());
    policy.source = Some(match path("key_db") {
        Some(path) => {
            files::check_key_file(&path)?;
            KeySource::Sqlite(path)
        }
        None => KeySource::External,
    });
    if on_valkey {
        shared_stores(&data, env, &mut policy)?;
    }
    if let Some(path) = path("client_limits_db") {
        policy.minute_store = Some(MinuteLocation::Sqlite(path));
    }
    if let Some(path) = path("idempotency_db") {
        policy.replay = Some(ReplayConfig::Sqlite(path));
    }
    if let Some(path) = directory {
        policy.slot_store = Some(SlotLocation::Directory(path));
    }

    let mut membership = has_teams.then(|| members.clone());
    if budgets {
        let prices = prices(&data, units_per_usd)?;
        if response_cost_header && prices.text.is_empty() && prices.embeddings.is_empty() {
            return refuse("response_cost_header requires text or embeddings prices");
        }
        if !response_cost_header && units_per_usd.is_some() && prices.text.is_empty() {
            return refuse("Cost estimates require text prices");
        }
        if !team_settings {
            // The budget itself checks membership.
            membership = None;
            if !team_budgets.is_empty() && policy.self_key_info {
                policy.key_info_clients = Some(members.keys().cloned().collect());
            }
        }
        let store = match shared {
            Some(namespace) => {
                check_lua_range(&clients, &team_budgets, &members)?;
                BudgetLocation::Valkey { namespace, stream_request_ids, allowances }
            }
            None => {
                BudgetLocation::Sqlite { path: path("budget_db").unwrap_or_default(), ledger_id }
            }
        };
        policy.stored = data.get("stored_responses").map(|v| stored(v, env)).transpose()?;
        policy.batches = data.get("managed_batches").map(|v| batches(v, env)).transpose()?;
        policy.budget = Some(BudgetConfig {
            store,
            clients,
            teams: team_budgets,
            membership: members,
            text_prices: prices.text,
            embedding_prices: prices.embeddings,
            strict_embeddings: prices.strict_embeddings,
            speech_prices: prices.speech,
            self_usage,
            units_per_usd,
            response_cost_header,
        });
    }
    policy.membership = membership;
    Ok(policy)
}

/// Caps that a caller can reach must survive Lua's numbers. Python leaves unused teams alone.
fn check_lua_range(
    clients: &BTreeMap<String, Caps>,
    teams: &BTreeMap<String, Caps>,
    members: &BTreeMap<String, String>,
) -> Result<(), ConfigError> {
    let used = members.values().filter_map(|team| teams.get(team));
    let high = |caps: &Caps| caps.daily.max(caps.monthly).is_some_and(|cap| cap > LUA_MAX);
    if clients.values().chain(used).any(high) {
        return refuse("Valkey budget amount exceeds exact integer range");
    }
    Ok(())
}
