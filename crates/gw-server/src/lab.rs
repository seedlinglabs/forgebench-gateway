//! `forgebench-gateway lab CONFIG.json`: the configuration format of `../../../blood/SPEC.md`, for the
//! conformance suite and the benchmark cluster.
//!
//! It writes a key database and a policy file into a private temporary directory and then starts
//! the ordinary gateway from them, so everything except the provider's address is what operators
//! run. Provider requests go to one plain HTTP address. That is why this exists only in builds with
//! the feature `lab`: such a build could send a key to the wrong place without TLS.

use crate::build::Extras;
use crate::reroute::Reroute;
use crate::serve::Options;
use gw_http_client::{Client, Options as ClientOptions, Trust};
use gw_store_sqlite::{ClientAccess, KeyRegistry};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Lab {
    listen: String,
    upstream: String,
    #[serde(default = "four")]
    workers: usize,
    provider_key: String,
    models: BTreeMap<String, Model>,
    keys: Vec<Key>,
    #[serde(default)]
    team: BTreeMap<String, String>,
    limits: BTreeMap<String, Value>,
    price: serde_json::Map<String, Value>,
    valkey: String,
    namespace: String,
    #[serde(default)]
    allowance: bool,
    /// The gateway's own settings, if a test has prepared them. Keys, prices and limits above are
    /// then not used.
    env: Option<HashMap<String, String>>,
    python_socket: Option<PathBuf>,
    #[serde(default)]
    python_only: bool,
    #[serde(default = "most")]
    max_body: u64,
    max_body_memory: Option<u64>,
    max_client_body_memory: Option<u64>,
}

fn four() -> usize {
    4
}

fn most() -> u64 {
    16 << 20
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Model {
    family: String,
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

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// A fresh directory that only this user can enter.
fn private() -> Result<PathBuf, String> {
    for attempt in 0..100 {
        let name = format!("forgebench-lab-{}-{attempt}", std::process::id());
        let path = std::env::temp_dir().join(name);
        match std::fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(text(error)),
        }
    }
    Err("no private directory".to_owned())
}

fn write(path: &Path, content: &str) -> Result<(), String> {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(text)?;
    file.write_all(content.as_bytes()).map_err(text)
}

fn grants(path: &Path, keys: &[Key]) -> Result<(), String> {
    KeyRegistry::open(path, true).map_err(text)?;
    let db = rusqlite::Connection::open(path).map_err(text)?;
    let list = |items: &[String]| {
        let mut items = items.to_vec();
        items.sort_unstable();
        items.dedup();
        // Python's separators.
        let quoted: Vec<_> = items.iter().map(|item| json!(item).to_string()).collect();
        format!("[{}]", quoted.join(", "))
    };
    for (at, key) in keys.iter().enumerate() {
        let digest: Option<Vec<u8>> = (0..key.sha256.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(key.sha256.get(i..i + 2)?, 16).ok())
            .collect();
        let digest = digest.filter(|d| d.len() == 32).ok_or("sha256 must be 64 hex digits")?;
        ClientAccess {
            client_id: key.client.clone(),
            models: key.models.iter().cloned().collect(),
            operations: Some(key.operations.iter().cloned().collect()),
            expires_at: key.expires_at,
        }
        .check()
        .map_err(text)?;
        db.execute(
            "INSERT INTO client_keys VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)",
            rusqlite::params![
                format!("{at:032x}"),
                digest,
                key.client,
                list(&key.models),
                list(&key.operations),
                key.expires_at,
            ],
        )
        .map_err(text)?;
    }
    Ok(())
}

/// Serve one lab configuration.
pub fn run(path: Option<&str>) -> Result<(), String> {
    let path = path.ok_or("usage: forgebench-gateway lab CONFIG.json")?;
    let raw = std::fs::read(path).map_err(|error| format!("{path}: {error}"))?;
    let lab: Lab = serde_json::from_slice(&raw).map_err(|error| format!("{path}: {error}"))?;
    if !lab.upstream.starts_with("http://") {
        return Err("upstream must be a plain HTTP address".to_owned());
    }
    let root = private()?;
    let result = start(&lab, &root, path);
    let _ = std::fs::remove_dir_all(&root);
    result
}

/// Write the key database and the policy. Returns the settings that name them.
fn settings(lab: &Lab, root: &Path) -> Result<HashMap<String, String>, String> {
    let (keys, policy) = (root.join("keys.db"), root.join("policy.json"));
    grants(&keys, &lab.keys)?;
    let mut price = lab.price.clone();
    price.entry("reserve_max_output").or_insert(json!(true));
    let mut prices: BTreeMap<&str, BTreeMap<&str, Value>> = BTreeMap::new();
    for model in lab.models.values() {
        let family = prices.entry(&model.family).or_default();
        family.insert(&model.model, json!({ "text": price }));
    }
    let scoped = |kind: &str| -> BTreeMap<&str, &Value> {
        lab.limits.iter().filter_map(|(k, v)| Some((k.strip_prefix(kind)?, v))).collect()
    };
    let mut file = json!({
        "version": 1,
        "key_db": keys,
        "valkey_budget_namespace": lab.namespace,
        "client_budgets": scoped("client:"),
        "client_teams": lab.team,
        "team_budgets": scoped("team:"),
        "model_prices": prices,
    });
    if lab.allowance {
        file["valkey_budget_allowances"] = json!(true);
    }
    write(&policy, &file.to_string())?;
    let models: BTreeMap<_, _> =
        lab.models.iter().map(|(a, m)| (a, format!("{}/{}", m.family, m.model))).collect();
    let env = [
        ("FORGEBENCH_GATEWAY_POLICY", policy.to_string_lossy().into_owned()),
        ("FORGEBENCH_GATEWAY_BUDGET_URL", format!("redis://{}/0", lab.valkey)),
        ("FORGEBENCH_GATEWAY_MODELS", json!(models).to_string()),
        ("OPENAI_API_KEY", lab.provider_key.clone()),
        ("ANTHROPIC_API_KEY", lab.provider_key.clone()),
        ("FORGEBENCH_GATEWAY_MAX_ATTEMPTS", "1".to_owned()),
    ];
    Ok(env.into_iter().map(|(name, value)| (name.to_owned(), value)).collect())
}

fn start(lab: &Lab, root: &Path, path: &str) -> Result<(), String> {
    let env = match &lab.env {
        Some(env) => env.clone(),
        None => settings(lab, root)?,
    };
    let config = gw_policy_config::load(&|name| env.get(name).cloned()).map_err(|error| error.0)?;
    let options = Options {
        listen: lab.listen.parse().map_err(|_| "listen must be IP:PORT")?,
        threads: lab.workers.clamp(1, 64),
        max_body: lab.max_body,
        body_memory: (lab.max_body_memory, lab.max_client_body_memory),
        python: lab.python_socket.clone(),
        python_only: lab.python_only,
        ..Options::default()
    };
    // Plain HTTP needs no certificates, and the benchmark image has none.
    let limits = crate::build::pools(options.threads);
    let client = ClientOptions { limits, ..ClientOptions::new(Trust::empty()) };
    let client = Client::new(client).map_err(|error| error.0)?;
    let client = Reroute::new(Arc::new(client), &lab.upstream);
    // Beside the configuration, because the directory above is removed at the end.
    let log = crate::serve::durable_log(Some(Path::new(&format!("{path}.gateway.log"))))?;
    let extras = Extras { client: Some(Arc::new(client)), log, ..Extras::default() };
    crate::serve::run(config, &options, extras)
}
