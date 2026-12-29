//! Compares this crate with the Python gateway on generated environments and policies.
//!
//! Needs Python with the gateway's dependencies, as in the build image, and ../../../wt-rc5-apps. Set GW_CASES and GW_SEED
//! to change the sample, or GW_SKIP_DIFFERENTIAL=1 on a machine without Python.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use gw_policy_config::*;
use gw_types::{Bounds, Caller, Destination, Target, Units};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Arc;

const MARK: &str = "zq";

/// The Python gateway to compare with. GW_REFERENCE names another checkout.
fn reference() -> std::ffi::OsString {
    let default = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../wt-rc5-apps");
    std::env::var_os("GW_REFERENCE").unwrap_or_else(|| default.into())
}

fn python(arguments: &[&str]) -> Vec<u8> {
    let output = Command::new("python3")
        .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests"))
        .env("PYTHONPATH", reference())
        .args(arguments)
        .output()
        .expect("python3 must be installed");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    output.stdout
}

fn skipped() -> bool {
    std::env::var("GW_SKIP_DIFFERENTIAL").is_ok_and(|value| value == "1")
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().map_or(default, |value| value.parse().expect("a number"))
}

#[test]
fn tables_match_python() {
    if skipped() {
        return;
    }
    let root = env!("CARGO_MANIFEST_DIR");
    let ours = std::fs::read(format!("{root}/data/tables.json")).unwrap();
    assert!(python(&["tables.py"]) == ours, "Run tests/tables.py > data/tables.json");
    let find =
        "from forgebench_gateway import provider_snapshot as p; print(end=p.PATH.read_text())";
    assert!(python(&["-c", find]) == CATALOG_JSON.as_bytes(), "Copy provider_catalog.json");
    let find = "from pathlib import Path; from forgebench_gateway.gateway_core import policy; \
                print(end=(Path(policy.__file__).parent.parent / 'routing/max_output_tokens.json').read_text())";
    let ours = std::fs::read(format!("{root}/data/max_output_tokens.json")).unwrap();
    assert!(python(&["-c", find]) == ours, "Copy max_output_tokens.json");
}

/// Differences that README.md declares: the native types can't hold the value.
fn declared(message: &str) -> bool {
    message.starts_with("Use an integer below 2^")
        || message.ends_with("order is out of range")
        || message.ends_with("must be valid Unicode")
}

/// Python opens the databases while it loads. Here the stores do that later, with these texts.
fn from_a_store(message: &str) -> bool {
    message == messages::KEY_DB
        || message == messages::BUDGET_DB
        || message == messages::MINUTES_DB
        || message == messages::RESOURCES
        || matches!(
            message,
            "Budget ledger identity changed"
                | "Missing budget ledger identity"
                | "Missing budget ledger"
                | "Invalid budget ledger identity"
                | "Expected a private budget database"
        )
}

#[test]
fn configurations_match_python() {
    if skipped() {
        return;
    }
    let (count, seed) = (number("GW_CASES", 5000), number("GW_SEED", 1));
    // Two processes, because Python needs most of the time.
    std::thread::scope(|scope| {
        for (count, seed) in [(count.div_ceil(2), seed), (count / 2, seed + 1_000_000)] {
            scope.spawn(move || compare(count, seed));
        }
    });
}

fn compare(count: u64, seed: u64) {
    let root = std::env::temp_dir().join(format!("gw-policy-config-{}-{seed}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let folder = root.to_str().unwrap();
    python(&["oracle.py", "gen", &count.to_string(), &seed.to_string(), folder]);
    let lines = std::fs::read_to_string(root.join("cases.jsonl")).unwrap();
    let cases: Vec<Value> = lines.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    let ours: Vec<_> = cases.iter().map(run).collect();
    python(&["oracle.py", "run", folder]);
    let lines = std::fs::read_to_string(root.join("expected.jsonl")).unwrap();
    let theirs: Vec<Value> =
        lines.lines().map(|line| serde_json::from_str(line).unwrap()).collect();
    assert_eq!(cases.len(), theirs.len());

    let (mut accepted, mut refused, mut limits, mut stores, mut decisions) = (0, 0, 0, 0, 0);
    let mut problems = Vec::new();
    let mut messages: BTreeMap<String, usize> = BTreeMap::new();
    for (index, (ours, theirs)) in ours.iter().zip(&theirs).enumerate() {
        match (ours, theirs.get("error")) {
            (Ok((config, checks)), None) => {
                accepted += 1;
                decisions += checks.len();
                let (config, expected) = (normal(config), normal(&theirs["config"]));
                for (name, value) in config.as_object().unwrap() {
                    if *value != expected[name] {
                        problems.push(format!("{index}: {name}\n  {value}\n  {}", expected[name]));
                    }
                }
                if Value::Array(checks.clone()) != theirs["checks"] {
                    problems.push(format!("{index}: access decisions"));
                }
            }
            (Err(message), Some(error)) => {
                refused += 1;
                *messages.entry(message.clone()).or_default() += 1;
                let error = error.as_str().unwrap();
                if message != error && !same_refusal(message, error) {
                    problems.push(format!(
                        "{index}: message {message:?}, Python {error:?} {}",
                        theirs["type"]
                    ));
                }
            }
            (Ok(_), Some(error)) if from_a_store(error.as_str().unwrap()) => stores += 1,
            (Err(message), None) if declared(message) => limits += 1,
            (Err(message), None) => problems.push(format!("{index}: refused {message:?}")),
            (Ok(_), Some(error)) => {
                problems.push(format!("{index}: accepted, Python {error} {}", theirs["type"]));
            }
        }
        if let Err(message) = ours
            && message.contains(MARK)
        {
            problems.push(format!("{index}: configured value in {message:?}"));
        }
    }
    println!(
        "{count} cases, seed {seed}: {accepted} accepted, {refused} refused with {} messages, \
         {limits} declared range refusals, {stores} left to the stores, {decisions} access decisions",
        messages.len()
    );
    if std::env::var("GW_MESSAGES").is_ok() {
        println!("{messages:#?}");
    }
    let shown: Vec<_> = problems.iter().take(25).map(String::as_str).collect();
    assert!(problems.is_empty(), "{} problems in {folder}\n{}", problems.len(), shown.join("\n"));
    std::fs::remove_dir_all(&root).unwrap();
}

/// Both refuse, in other words. Listed in README.md.
fn same_refusal(ours: &str, python: &str) -> bool {
    // Python goes through an unordered set here, so its choice between two fields is random.
    let teams = "Missing team entry in ";
    // Only this gateway can lower a request's output limit.
    // The same for its prices of cached input and long prompts.
    let ours_only = [" limit_output_tokens,", " prices for cached input and long prompts,"];
    ours_only.iter().fold(ours.to_owned(), |text, part| text.replace(part, "")) == python
        || declared(ours)
        || from_a_store(python)
        || (ours.starts_with(teams) && python.starts_with(teams))
}

/// Compare numbers by value: Python prints `30.0` where Rust has `30`.
fn normal(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(normal).collect(),
        Value::Object(members) => members
            .iter()
            .map(|(name, item)| (name.clone(), normal(item)))
            .collect::<Map<_, _>>()
            .into(),
        Value::Number(number) => match number.to_string() {
            text if text.contains(['.', 'e', 'E']) => {
                json!(format!("{:e}", text.parse::<f64>().unwrap()))
            }
            text => json!(text),
        },
        other => other.clone(),
    }
}

type Outcome = Result<(Value, Vec<Value>), String>;

fn run(case: &Value) -> Outcome {
    let env = |name: &str| case["env"].get(name).map(|value| value.as_str().unwrap().to_owned());
    let config = load_with(&env, case["external"] == true).map_err(|error| error.0)?;
    let debug = format!("{config:?}");
    let values: Vec<_> = case["env"].as_object().unwrap().iter().collect();
    for (name, value) in &values {
        // A mutation can put a credential where a resource name belongs. That is not a leak.
        let secret = ["KEY", "TOKEN"].iter().any(|word| name.contains(word));
        let shared = values.iter().filter(|(_, other)| other == value).count() > 1;
        let text = value.as_str().unwrap();
        if secret && !shared && text.contains("zq-secret") {
            assert!(!debug.contains(text), "{name} is in the debug output");
        }
    }
    let checks = case["checks"].as_array().unwrap();
    let decisions = checks.iter().map(|query| decide(&config.access, query)).collect();
    Ok((dump(&config), decisions))
}

fn decide(access: &AccessPolicy, query: &Value) -> Value {
    let names = |value: &Value| {
        let names = value.as_array().unwrap().iter();
        Arc::new(names.map(|name| name.as_str().unwrap().to_owned()).collect())
    };
    let caller = Caller {
        client: query["client"].as_str().map(Arc::from),
        team: None,
        models: names(&query["models"]),
        operations: (!query["operations"].is_null()).then(|| names(&query["operations"])),
        expires_at: None,
        digest: [0; 32],
    };
    let (path, alias) = (query["path"].as_str().unwrap(), query["alias"].as_str().unwrap());
    json!([
        access.lacks_team(&caller),
        access.operation_refusal(&caller, path),
        access.member_refusal(&caller, path),
        access.model_allowed(&caller, alias),
    ])
}

fn big(value: Units) -> Value {
    serde_json::from_str(&value.0.to_string()).unwrap()
}

fn target(target: &Target) -> Value {
    let place = match &target.destination {
        Destination::Fixed => json!({}),
        Destination::Azure { resource, api_version: None } | Destination::AzureAi { resource } => {
            json!({"resource": resource})
        }
        Destination::Azure { resource, api_version } => {
            json!({"resource": resource, "api_version": api_version})
        }
        Destination::Bedrock { region } | Destination::Mantle { region } => {
            json!({"region": region})
        }
        Destination::Vertex { project, location } => {
            json!({"project": project, "location": location})
        }
        Destination::Customer { host } => json!({"host": host}),
    };
    let seconds = target.timeout.as_secs_f64();
    json!([target.family.0, target.model, target.key.expose(), place, format_seconds(seconds)])
}

/// Always with a decimal point, as Python prints a float.
fn format_seconds(seconds: f64) -> Value {
    serde_json::from_str(&format!("{seconds:?}")).unwrap()
}

fn route(route: &Route) -> Value {
    let targets: Vec<Value> = route.destinations().into_iter().map(target).collect();
    let Route::Pool(pool) = route else { return json!({"targets": targets}) };
    let list =
        |read: &dyn Fn(&Deployment) -> Value| pool.deployments.iter().map(read).collect::<Vec<_>>();
    json!({
        "targets": targets, "strategy": pool.strategy.name(), "cooldown": pool.cooldown_seconds,
        "allowed_fails": pool.allowed_fails, "retry_on_429": pool.retry_on_429,
        "lists": [
            list(&|d| json!(d.weight)), list(&|d| json!(d.max_parallel_requests)), list(&|d| json!(d.bounds.rpm)),
            list(&|d| json!(d.bounds.tpm)), list(&|d| json!(d.max_input_tokens)), list(&|d| json!(d.order)),
            list(&|d| json!(d.routing_tag)),
        ],
    })
}

fn budget(budget: &BudgetConfig) -> Value {
    let caps = |limits: &BTreeMap<String, Caps>| -> Value {
        let one = |c: &Caps| json!([c.daily.map(big), c.monthly.map(big)]);
        limits.iter().map(|(name, c)| (name.clone(), one(c))).collect::<Map<_, _>>().into()
    };
    let flat = |prices: &BTreeMap<(String, String), Units>| -> Value {
        prices.iter().map(|((provider, model), p)| json!([provider, model, big(*p)])).collect()
    };
    let text: Vec<Value> = budget
        .text_prices
        .iter()
        .map(|((provider, model), p)| {
            json!([
                provider,
                model,
                big(p.input),
                big(p.output),
                p.reserve_max_output,
                p.max_output_tokens,
                p.web_search_per_call.map(big),
                p.max_web_searches,
                p.context_window
            ])
        })
        .collect();
    // Python lists the kinds of search prices in the order of the policy file.
    let lines = budget.describe_holds();
    let mut holds: Vec<_> = lines[0].trim_start_matches("Budget holds: ").split("; ").collect();
    holds.sort_unstable();
    json!({
        "store": match &budget.store {
            BudgetLocation::Sqlite { path, .. } => json!([path]),
            BudgetLocation::Valkey { namespace, stream_request_ids, allowances } => {
                json!([namespace, stream_request_ids, allowances])
            }
        },
        "clients": caps(&budget.clients), "teams": caps(&budget.teams), "members": budget.membership,
        "self_usage": budget.self_usage, "text": text, "embeddings": flat(&budget.embedding_prices),
        "strict_embeddings": budget.strict_embeddings, "holds": holds,
        "speech": flat(&budget.speech_prices),
        "header": budget.units_per_usd.filter(|_| budget.response_cost_header),
        "quotes": budget.quote_scale().map(|scale| json!([[scale], budget.accounts()])),
    })
}

fn dump(config: &Config) -> Value {
    let pairs = |limits: &BTreeMap<String, Bounds>| -> Value {
        limits.iter().map(|(name, b)| json!([name, [b.rpm, b.tpm]])).collect()
    };
    // Python has no entry at all where this crate has an empty map.
    let models = |limits: &BTreeMap<(String, String), Bounds>| -> Option<Value> {
        let one = |((owner, alias), b): (&(String, String), &Bounds)| {
            json!([[owner, alias], [b.rpm, b.tpm]])
        };
        (!limits.is_empty()).then(|| limits.iter().map(one).collect())
    };
    let cache = |bounds: Option<CacheBounds>| {
        bounds.map(|c| json!([c.ttl_seconds, c.max_entries, c.max_bytes, c.coalesce]))
    };
    let minutes =
        config.limits.minutes.as_ref().map_or(json!([null, null, null, null, null]), |m| {
            let store = match &m.store {
                MinuteLocation::Memory => json!(null),
                MinuteLocation::Sqlite(path) => json!(path),
                MinuteLocation::Valkey { namespace } => json!(namespace),
            };
            json!([
                m.clients.as_ref().map(pairs),
                models(&m.client_models),
                m.teams.as_ref().map(pairs),
                models(&m.team_models),
                store,
            ])
        });
    let slots = config.limits.concurrency.as_ref().map_or(json!([null, null, null, null]), |c| {
        let (directory, namespace) = match &c.store {
            SlotLocation::Memory => (None, None),
            SlotLocation::Directory(path) => (Some(path), None),
            SlotLocation::Valkey { namespace } => (None, Some(namespace)),
        };
        json!([c.clients, c.teams, directory, namespace])
    });
    let replay = config.limits.replay.as_ref().map(|replay| match replay {
        ReplayConfig::Sqlite(path) => json!(["sqlite", path]),
        ReplayConfig::Valkey { namespace, max_entries, max_replay_bytes } => {
            json!(["valkey", namespace, max_entries, max_replay_bytes])
        }
    });
    let valkey = config.valkey.as_ref().map(|v| {
        let secret = |s: &Option<gw_types::Secret>| s.as_ref().map(|s| s.expose().to_owned());
        let (class, host, port, path) = match &v.address {
            ValkeyAddress::Tcp { host, port, tls: false } => {
                ("Connection", Some(host), Some(port), None)
            }
            ValkeyAddress::Tcp { host, port, tls: true } => {
                ("SSLConnection", Some(host), Some(port), None)
            }
            ValkeyAddress::Unix { path } => ("UnixDomainSocketConnection", None, None, Some(path)),
        };
        json!([class, host, port, path, v.database, secret(&v.username), secret(&v.password)])
    });
    let (token, key_db) = match &config.auth.source {
        KeySource::SharedToken(token) => (token.expose(), None),
        KeySource::Sqlite(path) => ("", Some(path)),
        KeySource::External => ("", None),
    };
    let hex = |digest: &[u8; 32]| digest.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let mut reserved: Vec<String> = config.auth.reserved.iter().map(hex).collect();
    reserved.sort();
    let stored = config.managed.stored.as_ref().map(|stored| -> Value {
        let one = |r: &StoredRoute| {
            json!([big(r.input), big(r.cached_input), big(r.output), r.snapshots, r.retain_text])
        };
        stored.routes.iter().map(|(alias, r)| (alias.clone(), one(r))).collect::<Map<_, _>>().into()
    });
    let batches = config.managed.batches.as_ref().map(|b| {
        let kinds: Map<String, Value> = b
            .routes
            .iter()
            .map(|(alias, r)| {
                (
                    alias.clone(),
                    json!(if r.kind == BatchKind::Chat { "chat" } else { "embeddings" }),
                )
            })
            .collect();
        json!([b.poll_seconds, b.max_file_bytes, b.max_lines, kinds])
    });
    let shared = config.managed.shared_batches.as_ref();
    let process = &config.process;
    json!({
        "routes": config.alias_order.iter().map(|a| json!([a, route(&config.routes[a])])).collect::<Vec<_>>(),
        "token": token, "key_db": key_db,
        "membership": config.access.membership, "models": config.access.models,
        "operations": config.access.operations, "tagged": config.access.tagged,
        "reserved": (!matches!(config.auth.source, KeySource::SharedToken(_))).then_some(reserved),
        "digest_paths": config.auth.digest_paths,
        "gateway": config.limits.gateway.map_or(json!([null, null]), |b| json!([b.rpm, b.tpm])),
        "minutes": minutes, "slots": slots, "replay": replay, "valkey": valkey,
        "budget": config.budget.as_ref().map(budget),
        "tools": [
            json!(config.tools.allowed), json!(config.tools.messages_via_chat),
            json!(config.tools.checked_chat_streams), json!(config.tools.checked_messages),
        ],
        "caches": [cache(config.caches.chat), cache(config.caches.embedding)],
        "stored": stored, "batches": batches,
        "shared_batches": shared.map(|b| json!([b.key.expose(), b.models, b.max_file_bytes, b.max_lines])),
        "key_info": json!([config.discovery.key_info, config.discovery.key_info_clients]),
        "process": [
            json!(process.max_attempts), json!(process.stream_idle_timeout.map(|t| format_seconds(t.as_secs_f64()))),
            json!(process.unversioned_routes), json!(process.litellm_correlation),
            json!(process.metrics_token.as_ref().map(gw_types::Secret::expose)), json!(process.tokenizer_dir),
        ],
    })
}
