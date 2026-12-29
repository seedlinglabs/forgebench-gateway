//! From a loaded configuration to a running application: opens the stores and joins the parts.

use crate::app::{App, Shared};
use crate::auth::Keys;
use crate::caches::Caches;
use crate::managed::{Objects, Providers, Shares};
use crate::memory::{Limits, Memory};
use crate::owner::Ownership;
use crate::translators::{Rules, registry};
use crate::valkey;
use gw_attempts::{Attempts, Budget, Log, OnSettled, Parts, ReadOn, Settings, Unsettled};
use gw_discovery::{Discovery, Metrics, MetricsAccess};
use gw_http_client::{Client, LostEvents, Options, Proxies, Trust};
use gw_http_server::Bridge;
use gw_policy_config::{
    BudgetConfig, BudgetLocation, Config, KeySource, MinuteConfig, MinuteLocation, PoolConfig,
    ReplayConfig, Route, SlotLocation, messages,
};
use gw_policy_rules as rules;
use gw_store_local as local;
use gw_store_sqlite as sqlite;
use gw_store_valkey_limits as limits;
use gw_store_valkey_money as money;
use gw_types::{
    BudgetStore, Call, Cap, Charge, Clock, ConfigError, ErrorKind, GatewayError, KeyStore,
    MinuteStore, Outcome, Price, ProviderClient, ReplayStore, Searched, SlotStore, SystemClock,
    Target, Units,
};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;

/// What the configuration doesn't say. `Extras::default()` is right for a normal start.
pub struct Extras {
    /// The Python gateway's private socket, if one serves what this build doesn't.
    pub python: Option<PathBuf>,
    /// Send every request there, as if no row of [`crate::owner::TABLE`] were on.
    pub python_only: bool,
    /// Longest request body in bytes. More is a 413.
    pub max_body: u64,
    /// Threads that serve. Python keeps a pool of provider connections in each worker, so the one
    /// pool here has to be larger by as much.
    pub threads: usize,
    /// Bytes that all request bodies together may take, and those of one client. See [`Limits`].
    pub body_memory: (Option<u64>, Option<u64>),
    /// Where lines for the operator go.
    pub log: Log,
    /// The clock of every rule that needs one, except in durable stores.
    pub clock: Arc<dyn Clock>,
    /// Sends the provider requests instead of the real client. For tests and lab builds.
    pub client: Option<Arc<dyn ProviderClient>>,
    /// Sends for stored responses, files and batches instead of the real client. With `client` and
    /// without this, their routes are not served here.
    pub objects: Option<Providers>,
    /// Supplies the keys if the policy says `"key_source": "external"`.
    pub keys: Option<Arc<dyn KeyStore>>,
    /// Told about every settlement. For tests.
    pub on_settled: Option<OnSettled>,
    /// Another ledger. For tests.
    pub budget: Option<Budget>,
}

/// The most connections to Valkey. A normal load has one to three commands under way, and only an
/// overlap opens another connection, so few processes ever use all of them. Beyond this they share.
const VALKEY_CONNECTIONS: usize = 8;

/// 64 MiB, so that several inline images fit.
pub const MAX_BODY: u64 = 64 << 20;

impl Default for Extras {
    fn default() -> Self {
        Self {
            python: None,
            python_only: false,
            max_body: MAX_BODY,
            threads: 1,
            body_memory: (None, None),
            log: Arc::new(|line| eprintln!("{line}")),
            clock: Arc::new(SystemClock::new()),
            client: None,
            objects: None,
            keys: None,
            on_settled: None,
            budget: None,
        }
    }
}

fn refuse<T>(text: &str) -> Result<T, ConfigError> {
    Err(ConfigError(text.to_owned()))
}

fn text(error: limits::ConfigError) -> ConfigError {
    ConfigError(error.0.to_owned())
}

/// Open everything that `config` names. Call it inside the runtime that will serve.
///
/// # Errors
/// A store that can't be opened, or a setting that this build can't honour. The text names the
/// setting and never its value.
pub fn build(config: Config, extras: Extras) -> Result<App, ConfigError> {
    let Extras {
        python,
        python_only,
        max_body,
        threads,
        body_memory: (total, share),
        log,
        clock,
        client,
        objects,
        keys,
        on_settled,
        budget,
    } = extras;
    let memory = Memory::new(Limits::new(total, share, max_body).map_err(ConfigError)?);
    let bridge = match python {
        Some(socket) => {
            let bridge = Bridge::new(socket, Some(max_body));
            Some(bridge.map_err(|error| ConfigError(error.to_string()))?)
        }
        None => None,
    };
    let owner = Ownership::new(&config, bridge.is_some(), python_only);
    if python_only && bridge.is_none() {
        return refuse("--python-only needs --python-socket");
    }
    let mut registry_keys = None;
    let keys = match &config.auth.source {
        KeySource::SharedToken(token) => Keys::Shared(token.clone()),
        KeySource::Sqlite(path) => {
            let store = sqlite::SqliteKeys::open(path, false)
                .map_err(|_| ConfigError(messages::KEY_DB.to_owned()))?;
            let store = Arc::new(store);
            registry_keys = Some(store.clone());
            Keys::Registry { store, reserved: config.auth.reserved.clone() }
        }
        KeySource::External => match keys {
            Some(store) => Keys::Registry { store, reserved: config.auth.reserved.clone() },
            None => return refuse("key_source external needs a program that supplies the keys"),
        },
    };
    let valkey = match &config.valkey {
        Some(address) => {
            let client = money::Client::new(valkey::endpoint(address));
            let client = client.map_err(|error| ConfigError(error.to_string()))?;
            Some(Arc::new(client.with_connections(VALKEY_CONNECTIONS)))
        }
        None => None,
    };
    // Python opens the databases in this order too. The minute store goes last, because it can
    // create its file.
    let mut ledger_file = None;
    let budget = match (&config.budget, budget) {
        (_, Some(given)) => Some(given),
        (Some(budget), None) => {
            let (budget, file) = open_budget(budget, valkey.as_ref(), &log)?;
            ledger_file = file;
            Some(budget)
        }
        (None, None) => None,
    };
    let slots = open_slots(&config, valkey.as_ref(), &log)?;
    let replay = open_replay(&config, valkey.as_ref(), &clock, &log)?;
    let minutes = open_minutes(&config, valkey.as_ref(), &clock, &log)?;

    let metered = budget.is_some() || minutes.is_some();
    let (pools, limited) = open_pools(&config, &clock)?;
    let rules = Rules {
        metered,
        limited: Arc::new(limited),
        max_audio_seconds: config
            .process
            .voice_max_audio_seconds
            .map_or(gw_size::DEFAULT_MAX_AUDIO_SECONDS, |n| u64::try_from(n).unwrap_or(0)),
        output_limits: Arc::new(config.budget.as_ref().map_or_else(HashMap::new, |budget| {
            let limits = budget.text_prices.iter();
            limits.filter_map(|(key, p)| Some((key.clone(), p.limit_output_tokens?))).collect()
        })),
        searches: Arc::new(config.budget.as_ref().map(search_limits).unwrap_or_default()),
    };
    let counter = match &config.process.tokenizer_dir {
        Some(directory) => Some(Arc::new(
            gw_size::TokenCounter::load(directory)
                .map_err(|error| ConfigError(error.to_string()))?,
        )),
        None => None,
    };
    let lost = LostEvents { log: Some(log.clone()), ..LostEvents::default() };
    let (client, providers) = match client {
        Some(client) => (client, objects),
        None => {
            let real = Arc::new(open_client(&config, threads, lost.clone())?);
            let providers = objects.unwrap_or_else(|| Providers::new(&real));
            (real as Arc<dyn ProviderClient>, Some(providers))
        }
    };
    let objects = match (providers, ledger_file, registry_keys, &config.budget) {
        // Python keeps them if it serves every request.
        (Some(providers), Some(file), Some(keys), Some(budget)) if owner.whole().is_none() => {
            let shares = Shares {
                path: file.path,
                ledger_id: file.id,
                budget: file.store,
                keys,
                caps: caps(budget),
                minutes: minutes.clone(),
                slots: slots.clone(),
            };
            Objects::open(&config, &shares, &providers, &log)?
        }
        _ => Objects::default(),
    };
    let settings = Settings {
        max_attempts: config.process.max_attempts,
        stream_idle: config.process.stream_idle_timeout,
        cost_header: config
            .budget
            .as_ref()
            .filter(|budget| budget.response_cost_header)
            .and_then(|budget| budget.units_per_usd),
        // One larger reply would take its size twice over in memory.
        max_reply: 256 << 20,
        clock: clock.clone(),
        retry_delay: gw_http_client::retry_delay,
        log: log.clone(),
        read_on: ReadOn::default(),
        on_settled,
    };
    let ledger = budget.as_ref().map(|budget| budget.store.clone());
    let parts = Parts {
        registry: Arc::new(registry(&clock, &rules)),
        client,
        minutes: minutes.clone(),
        budget,
        slots: slots.clone(),
        replay: replay.clone(),
    };
    let metrics = config.process.metrics_token.as_ref().map(|token| {
        let metrics = Metrics::new(clock.clone()).with_lost(lost.count.clone());
        (Arc::new(metrics), MetricsAccess::new(token))
    });
    if owner.attached() {
        if let Some(reason) = owner.whole() {
            log(&format!("Python serves every request, because of {reason}"));
        }
    } else {
        for line in unserved(&config, Some(&objects)) {
            log(line);
        }
    }
    let targets = config
        .routes
        .iter()
        .map(|(alias, route)| {
            let targets: Arc<[Target]> = match route {
                Route::Single(target) => Arc::new([target.clone()]),
                Route::Pool(pool) => pool.deployments.iter().map(|d| d.target.clone()).collect(),
            };
            (alias.clone(), targets)
        })
        .collect();
    let limited_clients = config.budget.is_some()
        || config.limits.minutes.is_some()
        || config.limits.concurrency.as_ref().is_some_and(|c| c.clients.is_some());
    Ok(App(Arc::new(Shared {
        attempts: Attempts::new(settings, parts),
        discovery: Discovery::new(&config),
        keys,
        bridge,
        owner,
        caches: Caches::new(&config.caches)?,
        objects,
        slots,
        minutes,
        ledger,
        valkey,
        replays: replay.is_some(),
        pools,
        targets,
        counter,
        metrics,
        clock,
        max_body,
        memory,
        limited_clients,
        max_upload: config
            .process
            .voice_max_upload_bytes
            .map_or(26_214_400, |n| usize::try_from(n).unwrap_or(0)),
        log,
        config,
    })))
}

/// Settings that only Python can honour, when there is no Python. `None` stands for objects that will be opened.
pub(crate) fn unserved(config: &Config, objects: Option<&Objects>) -> Vec<&'static str> {
    let mut lines = Vec::new();
    let managed = &config.managed;
    if managed.stored.is_some() && objects.is_some_and(|o| o.stored.is_none()) {
        lines.push("stored_responses is not served by this build. Its routes answer 503.");
    }
    let batches = managed.batches.is_some() && objects.is_some_and(|o| o.batches.is_none());
    if batches || managed.shared_batches.is_some() {
        lines.push("Files and batches are not served by this build. Their routes answer 503.");
    }
    lines
}

/// The pool limits of a client that serves for `threads` Python workers.
pub(crate) fn pools(threads: usize) -> gw_http_client::Limits {
    let one = gw_http_client::Limits::default();
    let threads = threads.max(1);
    let (connections, idle) = (one.connections * threads, one.idle * threads);
    gw_http_client::Limits { connections, idle, ..one }
}

pub(crate) fn open_client(
    config: &Config,
    threads: usize,
    lost: LostEvents,
) -> Result<Client, ConfigError> {
    let process = &config.process;
    let path = |path: &Option<PathBuf>| path.as_ref().map(|p| p.to_string_lossy().into_owned());
    let (file, directory) = (path(&process.tls_cert_file), path(&process.tls_cert_dir));
    let trust = Trust::from_settings(file.as_deref(), directory.as_deref())?;
    let proxies = &process.proxies;
    let secret = |value: &Option<gw_types::Secret>| value.as_ref().map(|v| v.expose().to_owned());
    // Lowercase names win over uppercase ones, and the loader has already chosen.
    let vars = [
        ("http_proxy", secret(&proxies.http)),
        ("https_proxy", secret(&proxies.https)),
        ("all_proxy", secret(&proxies.all)),
        ("no_proxy", proxies.no_proxy.clone()),
    ];
    let vars = vars.into_iter().filter_map(|(name, value)| Some((name.to_owned(), value?)));
    let mut limits = pools(threads);
    limits.stream_start = process.stream_start_timeout;
    let proxies = Proxies::from_env(vars)?;
    Client::new(Options { proxies, limits, lost, ..Options::new(trust) })
}

fn search_limits(budget: &BudgetConfig) -> HashMap<(String, String), u64> {
    let priced = budget.text_prices.iter().filter(|(_, p)| p.web_search_per_call.is_some());
    priced.map(|(key, price)| (key.clone(), price.max_web_searches)).collect()
}

/// OpenAI bills each search on these models as a fixed number of input tokens.
fn search_block(model: &str) -> u64 {
    let dated =
        |name: &str| model.strip_prefix(name).is_some_and(|d| d.is_empty() || d.starts_with("-20"));
    if ["gpt-4o-mini", "gpt-4.1-mini"].into_iter().any(dated) { 8000 } else { 0 }
}

fn search_prices(budget: &BudgetConfig) -> HashMap<(String, String), rules::SearchPrice> {
    let one = |((family, model), price): (&(String, String), &gw_policy_config::TextPrice)| {
        let search = rules::SearchPrice {
            per_search: price.web_search_per_call?.0,
            block: search_block(model),
            window: price.context_window,
            // The guide of OpenAI's web search has this limit. Anthropic's has none.
            most_found: (family == "openai").then_some(rules::FOUND_TOKENS),
        };
        Some(((family.clone(), model.clone()), search))
    };
    budget.text_prices.iter().filter_map(one).collect()
}

fn book(budget: &BudgetConfig) -> rules::PriceBook {
    let text = budget.text_prices.iter().map(|(key, price)| {
        let exact = |p: &gw_policy_config::TokenPrices| rules::ExactRates {
            scale: p.scale,
            input: p.input,
            read: p.read,
            write_short: p.write_short,
            write_long: p.write_long,
            output: p.output,
        };
        let rates = rules::TextRates {
            tokens: exact(&price.tokens),
            long_prompt: price.long_prompt.as_ref().map(|(above, p)| (*above, exact(p))),
            writes_unasked: price.writes_unasked,
            reserve_max_output: price.reserve_max_output,
            longest: price.max_output_tokens,
            window: price.context_window,
        };
        (key.clone(), rules::TextPrice::Flat(rates))
    });
    let each = |prices: &BTreeMap<(String, String), gw_types::Units>| -> Vec<_> {
        prices.iter().map(|(key, price)| (key.clone(), price.0)).collect()
    };
    let embeddings = each(&budget.embedding_prices).into_iter();
    let speech = each(&budget.speech_prices).into_iter();
    rules::PriceBook {
        text: text.collect(),
        embeddings: embeddings
            .map(|(key, per_token)| {
                let strict = budget.strict_embeddings.contains(&key);
                (key, rules::EmbeddingPrice { per_token, strict })
            })
            .collect(),
        speech: speech.map(|(key, n)| (key, rules::SpeechPrice(n))).collect(),
        searches: search_prices(budget),
    }
}

/// The price book, with refusals in the shape that Python gives them: a request without a usable
/// output limit is an adapter's 400, which shows only its message.
struct Quoted {
    book: rules::PriceBook,
    /// A power of ten, if the policy says what a dollar is.
    units_per_usd: Option<u64>,
}

impl Price for Quoted {
    fn estimate(&self, call: &Call) -> Result<Units, GatewayError> {
        self.book.estimate(call).map_err(|error| match error.status {
            Some(400) => GatewayError { kind: ErrorKind::Unsupported, ..error },
            _ => error,
        })
    }
    fn charge(&self, call: &Call, outcome: &Outcome) -> Charge {
        self.book.charge(call, outcome)
    }
    fn show(&self, amount: Units) -> String {
        dollars(amount, self.units_per_usd)
    }
    fn most_after(&self, call: &Call, seen: Searched) -> Option<Units> {
        self.book.most_after(call, seen)
    }
    fn is_free(&self, call: &Call) -> bool {
        self.book.is_free(call)
    }
    fn remark(
        &self,
        call: &Call,
        hold: Units,
        outcome: &Outcome,
        charge: Charge,
    ) -> Option<String> {
        self.book.remark(call, hold, outcome, charge)
    }
}

/// The exact amount, in dollars if their value is known.
fn dollars(amount: Units, units_per_usd: Option<u64>) -> String {
    let Some(places) = units_per_usd.and_then(u64::checked_ilog10) else {
        return format!("{amount} units");
    };
    let digits = format!("{:0>width$}", amount.0, width = places as usize + 1);
    let (whole, part) = digits.split_at(digits.len() - places as usize);
    let part = part.trim_end_matches('0');
    if part.is_empty() { format!("${whole}") } else { format!("${whole}.{part:0<2}") }
}

/// The caps of each client that may spend, its own before its team's.
fn caps(budget: &BudgetConfig) -> HashMap<String, Arc<[Cap]>> {
    let cap = |scope: String, caps: &gw_policy_config::Caps| Cap {
        scope,
        daily: caps.daily,
        monthly: caps.monthly,
    };
    let mut all = HashMap::new();
    for client in budget.accounts() {
        let own = budget.clients.get(client).map(|caps| cap(format!("client:{client}"), caps));
        let team = budget.membership.get(client).filter(|_| !budget.teams.is_empty());
        let team = team.and_then(|team| Some(cap(format!("team:{team}"), budget.teams.get(team)?)));
        all.insert(client.to_owned(), own.into_iter().chain(team).collect());
    }
    all
}

fn missing_valkey<T>() -> Result<T, ConfigError> {
    refuse("Set FORGEBENCH_GATEWAY_VALKEY_URL for shared stores")
}

/// The SQLite ledger itself, for objects that live beside it.
struct LedgerFile {
    path: PathBuf,
    id: String,
    store: Arc<sqlite::SqliteBudget>,
}

/// What `ledger batches` needs, and nothing else: no other store is opened. `None` if this
/// configuration has no managed batches or they can't be opened.
pub(crate) fn batches(config: &Config, log: &Log) -> Option<gw_batches::Batches> {
    config.managed.batches.as_ref()?;
    let budget = config.budget.as_ref()?;
    let KeySource::Sqlite(keys) = &config.auth.source else { return None };
    let file = open_budget(budget, None, log).ok()?.1?;
    let shares = Shares {
        path: file.path,
        ledger_id: file.id,
        budget: file.store,
        keys: Arc::new(sqlite::SqliteKeys::open(keys, false).ok()?),
        caps: caps(budget),
        minutes: None,
        slots: None,
    };
    let mut config = config.clone();
    config.managed.stored = None;
    let providers = Providers::new(&Arc::new(open_client(&config, 1, LostEvents::default()).ok()?));
    Objects::open(&config, &shares, &providers, log).ok()?.batches
}

fn open_budget(
    budget: &BudgetConfig,
    valkey: Option<&Arc<money::Client>>,
    log: &Log,
) -> Result<(Budget, Option<LedgerFile>), ConfigError> {
    let mut file = None;
    let caps = caps(budget);
    let mut early_notes = false;
    let failed = || ConfigError(messages::BUDGET_DB.to_owned());
    let (store, buffered): (Arc<dyn BudgetStore>, Option<Arc<dyn BudgetStore>>) =
        match &budget.store {
            BudgetLocation::Sqlite { path, ledger_id } => {
                let id = sqlite::prepare_budget_db(path, ledger_id.as_deref());
                let id = id.map_err(|error| match error {
                    // Python's text, for example that the ledger has another identity.
                    sqlite::LedgerError::Invalid(why) => ConfigError(why.to_owned()),
                    _ => failed(),
                })?;
                let store = Arc::new(sqlite::SqliteBudget::new(path, &id).map_err(|_| failed())?);
                file = Some(LedgerFile { path: path.clone(), id, store: store.clone() });
                (store, None)
            }
            BudgetLocation::Valkey { namespace, stream_request_ids, allowances } => {
                early_notes = *stream_request_ids;
                let Some(client) = valkey else { return missing_valkey() };
                let lines = log.clone();
                let options = money::Options {
                    allowances: *allowances,
                    log: Arc::new(move |level, line| lines(&format!("{level:?}: {line}"))),
                    ..money::Options::default()
                };
                let store = money::ValkeyBudgets::new(client.clone(), namespace, options);
                for caps in caps.values() {
                    store.prepare(caps).map_err(|error| ConfigError(error.to_string()))?;
                }
                let buffered: Option<Arc<dyn BudgetStore>> =
                    if *allowances { Some(Arc::new(store.buffered())) } else { None };
                (Arc::new(store), buffered)
            }
        };
    let budget = Budget {
        store,
        buffered,
        caps,
        price: Arc::new(Quoted { book: book(budget), units_per_usd: budget.units_per_usd }),
        unsettled: Unsettled::default(),
        early_notes,
    };
    Ok((budget, file))
}

fn open_slots(
    config: &Config,
    valkey: Option<&Arc<money::Client>>,
    log: &Log,
) -> Result<Option<Arc<dyn SlotStore>>, ConfigError> {
    let Some(wanted) = &config.limits.concurrency else { return Ok(None) };
    let slots = limits::SlotConfig {
        clients: wanted.clients.clone(),
        teams: wanted.teams.clone(),
        membership: wanted.membership.clone(),
    };
    if let SlotLocation::Directory(path) = &wanted.store {
        let (clients, teams) = (wanted.clients.as_ref(), wanted.teams.as_ref());
        let found = local::SlotDirectory::read(path, clients, teams, &wanted.membership)?;
        log(found.notice());
    }
    Ok(Some(match &wanted.store {
        SlotLocation::Memory | SlotLocation::Directory(_) => {
            Arc::new(valkey::Slots(limits::MemorySlots::new(slots).map_err(text)?))
        }
        SlotLocation::Valkey { namespace } => {
            let Some(client) = valkey else { return missing_valkey() };
            let scripts = Arc::new(valkey::Shared::new(client.clone()));
            let store = limits::ValkeySlots::new(scripts, namespace, slots).map_err(text)?;
            Arc::new(valkey::Slots(store))
        }
    }))
}

fn report(log: &Log) -> local::Report {
    let log = log.clone();
    Arc::new(move |line| log(line))
}

pub(crate) fn replay_entries(most: u64) -> Result<u32, ConfigError> {
    u32::try_from(most)
        .or_else(|_| refuse("Use an integer below 2^32 for valkey_idempotency_max_entries"))
}

fn open_replay(
    config: &Config,
    valkey: Option<&Arc<money::Client>>,
    clock: &Arc<dyn Clock>,
    log: &Log,
) -> Result<Option<Arc<dyn ReplayStore>>, ConfigError> {
    Ok(Some(match &config.limits.replay {
        None => return Ok(None),
        Some(ReplayConfig::Sqlite(path)) => Arc::new(local::SqliteReplay::new(
            path,
            local::ReplayCapacity::default(),
            clock.clone(),
            report(log),
        )?),
        Some(ReplayConfig::Valkey { namespace, max_entries, max_replay_bytes }) => {
            let Some(client) = valkey else { return missing_valkey() };
            let scripts = Arc::new(valkey::Shared::new(client.clone()));
            let entries = replay_entries(*max_entries)?;
            let store = limits::ValkeyReplay::new(scripts, namespace, entries, *max_replay_bytes);
            Arc::new(valkey::Replay(store.map_err(text)?))
        }
    }))
}

fn open_minutes(
    config: &Config,
    valkey: Option<&Arc<money::Client>>,
    clock: &Arc<dyn Clock>,
    log: &Log,
) -> Result<Option<Arc<dyn MinuteStore>>, ConfigError> {
    if let Some(bounds) = config.limits.gateway {
        return Ok(Some(Arc::new(local::MemoryMinutes::app(bounds, clock.clone())?)));
    }
    let Some(wanted) = &config.limits.minutes else { return Ok(None) };
    let MinuteConfig { clients, client_models, teams, team_models, membership, store } = wanted;
    let windows = || local::MinuteLimits {
        clients: clients.clone(),
        client_models: client_models.clone(),
        teams: teams.clone(),
        team_models: team_models.clone(),
        membership: membership.clone(),
    };
    Ok(Some(match store {
        MinuteLocation::Memory => {
            Arc::new(local::MemoryMinutes::clients(&windows(), clock.clone())?)
        }
        MinuteLocation::Sqlite(path) => {
            Arc::new(local::SqliteMinutes::open(path, &windows(), clock.clone(), report(log))?)
        }
        MinuteLocation::Valkey { namespace } => {
            let Some(client) = valkey else { return missing_valkey() };
            let scripts = Arc::new(valkey::Shared::new(client.clone()));
            let one = |all: &BTreeMap<String, gw_types::Bounds>| {
                all.iter().map(|(id, b)| (id.clone(), valkey::bounds(b))).collect()
            };
            let pair = |all: &BTreeMap<(String, String), gw_types::Bounds>| {
                all.iter().map(|(id, b)| (id.clone(), valkey::bounds(b))).collect()
            };
            let limits = limits::MinuteConfig {
                clients: clients.as_ref().map(one),
                client_models: pair(client_models),
                teams: teams.as_ref().map(one).unwrap_or_default(),
                team_models: pair(team_models),
                membership: membership.clone(),
            };
            let store = limits::ValkeyMinutes::new(scripts, namespace, limits).map_err(text)?;
            Arc::new(valkey::Minutes(store))
        }
    }))
}

type Pools = (HashMap<String, Vec<Arc<rules::DeploymentGroup>>>, std::collections::HashSet<String>);

/// The groups of every pool, and the aliases whose pools need token counts.
pub(crate) fn open_pools(config: &Config, clock: &Arc<dyn Clock>) -> Result<Pools, ConfigError> {
    let random: Arc<dyn rules::RandomSource> = Arc::new(rules::SystemRandom::default());
    let (mut pools, mut limited) = (HashMap::new(), std::collections::HashSet::new());
    for (alias, route) in &config.routes {
        let Route::Pool(pool) = route else { continue };
        let groups = pool_rules(pool).bind(clock, &random)?;
        if groups.iter().any(|group| group.pool.tpm_limited() || group.pool.input_limited()) {
            limited.insert(alias.clone());
        }
        pools.insert(alias.clone(), groups.into_iter().map(Arc::new).collect());
    }
    Ok((pools, limited))
}

fn pool_rules(pool: &PoolConfig) -> rules::PoolConfig {
    use gw_policy_config::Strategy;
    rules::PoolConfig {
        strategy: match pool.strategy {
            Strategy::RoundRobin => rules::Strategy::RoundRobin,
            Strategy::LeastBusy => rules::Strategy::LeastBusy,
            Strategy::LatencyBased => rules::Strategy::LatencyBased,
            Strategy::UsageBased => rules::Strategy::UsageBased,
            Strategy::SimpleShuffle => rules::Strategy::SimpleShuffle,
        },
        cooldown_seconds: pool.cooldown_seconds,
        allowed_fails: pool.allowed_fails,
        retry_on_429: pool.retry_on_429,
        replicas: pool
            .deployments
            .iter()
            .map(|entry| rules::Replica {
                weight: entry.weight,
                max_parallel_requests: entry.max_parallel_requests,
                rpm: entry.bounds.rpm,
                tpm: entry.bounds.tpm,
                max_input_tokens: entry.max_input_tokens,
                order: entry.order,
                routing_tag: entry.routing_tag.clone(),
            })
            .collect(),
    }
}

/// Balances of one client's own caps.
pub(crate) async fn balances(
    budget: &BudgetConfig,
    ledger: &dyn BudgetStore,
    client: &str,
) -> Result<Vec<(&'static str, gw_types::Balance)>, gw_types::StoreError> {
    let Some(caps) = budget.clients.get(client) else { return Ok(Vec::new()) };
    let own = Cap { scope: format!("client:{client}"), daily: caps.daily, monthly: caps.monthly };
    ledger.balances(&[own]).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_are_exact() {
        let show = |n, per| dollars(Units(n), per);
        assert_eq!(show(138_467_800, Some(100_000_000)), "$1.384678");
        assert_eq!(show(250_000_000, Some(100_000_000)), "$2.50");
        assert_eq!(show(300_000_000, Some(100_000_000)), "$3");
        assert_eq!(show(5, Some(1_000)), "$0.005");
        assert_eq!(show(7, Some(1)), "$7");
        assert_eq!(show(7, None), "7 units");
    }
}
