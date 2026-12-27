//! A small gateway behind the server, for conformance runs and measurements. Not a product.
//!
//! `stub CONFIG.json`, with the configuration of ../../../../../blood/SPEC.md. All modules but
//! `app` are copies from the prototype in ../../../../../blood/rust. `STUB_THREADS=per-core`
//! gives each thread its own runtime.
#![allow(missing_docs, unsafe_code)]
mod app;
mod budget;
mod http;
mod json;
mod ledger;
mod upstream;
mod valkey;

use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    listen: String,
    upstream: String,
    #[serde(default = "four")]
    workers: usize,
    provider_key: String,
    models: HashMap<String, Model>,
    keys: Vec<Key>,
    #[serde(default)]
    team: HashMap<String, String>,
    limits: HashMap<String, Limit>,
    price: Price,
    valkey: String,
    namespace: String,
    #[serde(default)]
    allowance: bool,
}

fn four() -> usize {
    4
}

#[derive(Deserialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Openai,
    Anthropic,
}

#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Model {
    family: Family,
    model: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Key {
    sha256: String,
    client: String,
    models: Vec<String>,
    operations: Vec<String>,
    expires_at: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Limit {
    daily: Option<u64>,
    monthly: Option<u64>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub struct Price {
    input_per_token: u64,
    output_per_token: u64,
}

impl Price {
    pub fn cost(&self, input: u64, output: u64) -> u64 {
        input
            .saturating_mul(self.input_per_token)
            .saturating_add(output.saturating_mul(self.output_per_token))
    }
}

/// One alias as this client may use it. Both names are JSON strings with quotes.
pub struct Route {
    pub family: Family,
    pub upstream: Vec<u8>,
    pub alias: Vec<u8>,
}

pub struct Client {
    pub models: HashMap<String, Route>,
    pub chat: bool,
    pub messages: bool,
    pub expires_at: Option<i64>,
    pub budget: Arc<budget::Budget>,
}

pub struct App {
    pub clients: HashMap<[u8; 32], Client>,
    pub upstream: Arc<upstream::Upstream>,
    pub provider_key: String,
    pub price: Price,
}

fn load() -> Result<(Config, std::net::SocketAddr), String> {
    let path = std::env::args().nth(1).ok_or("usage: gate CONFIG.json")?;
    let text = std::fs::read(&path).map_err(|e| format!("{path}: {e}"))?;
    let config: Config = serde_json::from_slice(&text).map_err(|e| format!("{path}: {e}"))?;
    let listen = config.listen.parse().map_err(|_| "listen must be IP:PORT")?;
    if !(1..=64).contains(&config.workers) {
        return Err("workers must be between 1 and 64".into());
    }
    if config.namespace.trim().is_empty() {
        return Err("namespace must not be empty".into());
    }
    if config.provider_key.is_empty() || !config.provider_key.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err("invalid provider_key".into());
    }
    if config.limits.values().flat_map(|l| [l.daily, l.monthly]).flatten().any(|n| n > ledger::MAX)
    {
        return Err("limits must not exceed 2**53-1".into());
    }
    if config.price.input_per_token.max(config.price.output_per_token) > 1 << 30 {
        return Err("price is too large".into());
    }
    Ok((config, listen))
}

fn build(config: &Config, tasks: &TaskTracker) -> Result<App, String> {
    let host = config
        .upstream
        .strip_prefix("http://")
        .ok_or("upstream must be http://HOST:PORT")?
        .trim_end_matches('/');
    if !host.rsplit_once(':').is_some_and(|(h, p)| !h.is_empty() && p.parse::<u16>().is_ok())
        || !host.bytes().all(|b| b.is_ascii_graphic() && b != b'/')
    {
        return Err("upstream must be http://HOST:PORT".into());
    }
    let store = valkey::Client::new(config.valkey.clone());
    let mut budgets: HashMap<&str, Arc<budget::Budget>> = HashMap::new();
    let mut clients = HashMap::new();
    for key in &config.keys {
        let digest: Option<Vec<u8>> = (key.sha256.len() == 64 && key.sha256.is_ascii())
            .then(|| {
                (0..32)
                    .map(|i| u8::from_str_radix(&key.sha256[2 * i..2 * i + 2], 16).ok())
                    .collect()
            })
            .flatten();
        let digest: [u8; 32] =
            digest.and_then(|d| d.try_into().ok()).ok_or("key sha256 must be 64 hex digits")?;
        let budget = match budgets.get(key.client.as_str()) {
            Some(budget) => budget.clone(),
            None => {
                let mut names = vec![format!("client:{}", key.client)];
                names.extend(config.team.get(&key.client).map(|t| format!("team:{t}")));
                let mut scopes = vec![];
                for name in names {
                    // A client without a limit is an error, not an unlimited client.
                    let limit = config.limits.get(&name).ok_or(format!("no limits for {name}"))?;
                    if limit.daily.or(limit.monthly).is_none() {
                        return Err(format!("no limits for {name}"));
                    }
                    scopes.push(ledger::Scope { name, daily: limit.daily, monthly: limit.monthly });
                }
                let ledger = ledger::Ledger::new(store.clone(), config.namespace.clone(), scopes);
                let budget = budget::Budget::new(ledger, config.allowance, tasks.clone());
                budgets.insert(&key.client, budget.clone());
                budget
            }
        };
        let mut models = HashMap::new();
        for alias in &key.models {
            let m = config.models.get(alias).ok_or(format!("unknown model {alias}"))?;
            let quote = |s: &str| serde_json::to_vec(s).unwrap();
            models.insert(
                alias.clone(),
                Route { family: m.family, upstream: quote(&m.model), alias: quote(alias) },
            );
        }
        if let Some(op) =
            key.operations.iter().find(|o| !matches!(o.as_str(), app::CHAT | app::MESSAGES))
        {
            return Err(format!("unknown operation {op}"));
        }
        let client = Client {
            models,
            chat: key.operations.iter().any(|o| o == app::CHAT),
            messages: key.operations.iter().any(|o| o == app::MESSAGES),
            expires_at: key.expires_at,
            budget,
        };
        if clients.insert(digest, client).is_some() {
            return Err("repeated key".into());
        }
    }
    Ok(App {
        clients,
        upstream: upstream::Upstream::new(host.to_string()),
        provider_key: config.provider_key.clone(),
        price: config.price,
    })
}

async fn serve(config: Config, listen: std::net::SocketAddr, per_core: bool) -> Result<(), String> {
    let stop = gw_http_server::stop_on_signals().map_err(|e| e.to_string())?;
    gw_http_server::raise_descriptor_limit();
    let settings = gw_http_server::Config { health_routes: false, ..Default::default() };
    let server =
        gw_http_server::Server::bind(listen, settings).map_err(|e| format!("{listen}: {e}"))?;
    let money = TaskTracker::new();
    let mut apps = vec![];
    if per_core {
        let mut threads: Vec<(_, Arc<dyn gw_http_server::Service>)> = vec![];
        for _ in 0..config.workers {
            let app = Arc::new(build(&config, &money)?);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())?;
            threads.push((runtime.handle().clone(), app.clone()));
            apps.push(app);
            std::thread::spawn(move || runtime.block_on(std::future::pending::<()>()));
        }
        server.serve_per_core(threads, stop).await;
    } else {
        let app = Arc::new(build(&config, &money)?);
        apps.push(app.clone());
        server.serve(app, stop).await;
    }
    let budgets: Vec<_> =
        apps.iter().flat_map(|a| a.clients.values().map(|c| c.budget.clone())).collect();
    budgets.iter().for_each(|b| b.shut());
    money.close();
    if timeout(Duration::from_secs(5), money.wait()).await.is_err() {
        eprintln!("budget holds left pending at shutdown, reconcile the ledger");
        budgets.iter().for_each(|b| b.report());
    }
    Ok(())
}

fn main() {
    let run = || {
        let (config, listen) = load()?;
        let per_core = std::env::var("STUB_THREADS").is_ok_and(|v| v == "per-core");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(if per_core { 1 } else { config.workers })
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let result = runtime.block_on(serve(config, listen, per_core));
        runtime.shutdown_background();
        result
    };
    if let Err(e) = run() {
        eprintln!("stub: {e}");
        std::process::exit(2);
    }
}
