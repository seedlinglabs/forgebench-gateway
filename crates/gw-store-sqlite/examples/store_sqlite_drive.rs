//! Test driver. `serve` answers JSON lines, so a Python test can compare both languages.
//! `load` reserves and settles as fast as it can and logs what it was told.

use gw_store_sqlite::reconcile::{self, Evidence, Settlement};
use gw_store_sqlite::{
    ClientAccess, KeyError, KeyInfo, KeyRegistry, LedgerError, ScopeCap, SettleError, SqliteBudget,
    SqliteKeys, calendar, prepare_budget_db, provision_budget_db,
};
use gw_types::{AttemptId, BudgetStore, Caller, Cap, Hold, KeyStore, StoreError, Units};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn text<'a>(v: &'a Value, name: &str) -> &'a str {
    v[name].as_str().unwrap_or("")
}
fn units(v: &Value) -> Units {
    // Amounts travel as text because JSON numbers stop at 2^64.
    Units(v.as_str().and_then(|s| s.parse().ok()).unwrap_or(0))
}
fn digest(v: &Value) -> [u8; 32] {
    let hex = text(v, "digest");
    let mut out = [0; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = hex.get(2 * i..2 * i + 2).and_then(|h| u8::from_str_radix(h, 16).ok()).unwrap_or(0);
    }
    out
}
fn strings(v: &Value) -> Option<BTreeSet<String>> {
    Some(v.as_array()?.iter().filter_map(|x| Some(x.as_str()?.to_owned())).collect())
}
fn access(v: &Value) -> ClientAccess {
    ClientAccess {
        client_id: text(v, "client").into(),
        models: strings(&v["models"]).unwrap_or_default(),
        operations: strings(&v["operations"]),
        expires_at: v["expires"].as_i64(),
    }
}
fn hold(v: &Value) -> Hold {
    let caps: Vec<Cap> = v["caps"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Cap {
            scope: text(c, "scope").into(),
            daily: c["daily"].as_str().map(|_| units(&c["daily"])),
            monthly: c["monthly"].as_str().map(|_| units(&c["monthly"])),
        })
        .collect();
    Hold {
        attempt: AttemptId(text(v, "attempt").into()),
        estimate: units(&v["estimate"]),
        caps: caps.into(),
    }
}
fn info(i: &KeyInfo) -> Value {
    json!({"key_id": i.key_id, "client": i.access.client_id, "models": i.access.models,
           "operations": i.access.operations, "expires": i.access.expires_at, "blocked": i.blocked})
}
fn caller(c: &Caller) -> Value {
    let sorted = |s: &std::collections::HashSet<String>| s.iter().cloned().collect::<BTreeSet<_>>();
    json!({"client": c.client.as_deref(), "models": sorted(&c.models),
           "operations": c.operations.as_deref().map(sorted), "expires": c.expires_at})
}
fn ledger_error(e: &LedgerError) -> Value {
    json!({"error": match e {
        LedgerError::Exceeded(_) => "exceeded",
        LedgerError::Conflict => "conflict",
        LedgerError::Missing => "missing",
        LedgerError::Overflow => "overflow",
        _ => "unavailable",
    }})
}
fn store_error(e: StoreError) -> Value {
    json!({"error": match e {
        StoreError::Exceeded(_) => "exceeded",
        StoreError::Conflict => "conflict",
        StoreError::Missing => "missing",
        StoreError::Overflow => "overflow",
        StoreError::Unavailable => "unavailable",
        StoreError::WrongDay(_) => "another day",
    }})
}
fn key_error(e: KeyError) -> Value {
    json!({"error": match e { KeyError::Invalid(_) => "invalid", KeyError::Unavailable => "unavailable" }})
}

fn ledger<T>(r: Result<T, LedgerError>, ok: impl FnOnce(T) -> Value) -> Value {
    r.map_or_else(|e| ledger_error(&e), ok)
}
fn store<T>(r: Result<T, StoreError>, ok: impl FnOnce(T) -> Value) -> Value {
    r.map_or_else(store_error, ok)
}
fn keys<T>(r: Result<T, KeyError>, ok: impl FnOnce(T) -> Value) -> Value {
    r.map_or_else(key_error, ok)
}

#[derive(Default)]
struct Stores {
    keys: HashMap<String, (KeyRegistry, SqliteKeys)>,
    budgets: HashMap<String, SqliteBudget>,
}

async fn step(s: &mut Stores, v: &Value) -> Value {
    let at = text(v, "path").to_owned();
    let path = Path::new(text(v, "path"));
    let command = text(v, "do");
    let settlement = || {
        let evidence = if text(v, "evidence") == "exact_spend" {
            Evidence::ExactSpend
        } else {
            Evidence::ConfirmedNonSpend
        };
        Settlement::new(units(&v["actual"]), evidence, "record-1")
    };
    let scope = || ScopeCap { scope: text(v, "scope").into(), cap: units(&v["cap"]) };
    match command {
        "keys_open" => {
            let create = v["create"] == true;
            let made = KeyRegistry::open(path, create)
                .and_then(|r| Ok((r, SqliteKeys::open(path, false)?)));
            return keys(made, |made| {
                s.keys.insert(at, made);
                json!(true)
            });
        }
        "prepare" => {
            let made = prepare_budget_db(path, v["pin"].as_str());
            return ledger(made, |id| match SqliteBudget::new(path, &id) {
                Ok(store) => {
                    s.budgets.insert(at, store);
                    json!(id)
                }
                Err(_) => json!({"error": "unavailable"}),
            });
        }
        "provision" => return ledger(provision_budget_db(path), |id| json!(id)),
        "labels" => {
            let labels = calendar::Labels::at(v["time"].as_i64().unwrap_or(0));
            return json!([labels.day, labels.month]);
        }
        "scope" => {
            let label = text(v, "label");
            let name = calendar::scope_name(
                calendar::CLIENT_NAMESPACE,
                text(v, "owner"),
                calendar::Period::Day,
                label,
            );
            return json!([name, calendar::parse_scope(&name).is_some()]);
        }
        "pending" => {
            return ledger(reconcile::pending(path, text(v, "cursor")), |page| {
                let records: Vec<_> = page
                    .records
                    .iter()
                    .map(|r| json!({"attempt": r.attempt, "estimate": r.estimate.0.to_string()}))
                    .collect();
                json!({"records": records, "conflicts": page.conflicts, "cursor": page.cursor})
            });
        }
        "inspect" | "apply" => {
            let (id, estimate) = (text(v, "attempt"), units(&v["estimate"]));
            let report = if command == "inspect" {
                reconcile::inspect(path, id, estimate)
            } else {
                settlement().and_then(|s| reconcile::apply(path, id, estimate, s))
            };
            return ledger(report, |r| {
                let mut out = json!({"status": if r.pending > 0 { "pending" } else { "settled" },
                                     "scopes": r.scopes, "pending": r.pending});
                if let Some((provider, id)) = r.provider_request {
                    out["provider"] = json!(provider);
                    out["provider_request_id"] = json!(id);
                }
                if r.operation_owned {
                    out["operation_owned"] = json!(true);
                }
                out
            });
        }
        "inspect_scope" => {
            return ledger(
                reconcile::inspect_scope(path, &scope()),
                |r| json!({"pending": r.pending, "held": r.held.0.to_string()}),
            );
        }
        "inspect_scope_attempt" => {
            let estimate = units(&v["estimate"]);
            return ledger(
                reconcile::inspect_scope_attempt(path, &scope(), text(v, "attempt"), estimate),
                |pending| json!({"status": if pending { "pending" } else { "settled" }}),
            );
        }
        "apply_scope" => {
            let estimate = units(&v["estimate"]);
            let done = settlement().and_then(|s| {
                reconcile::apply_scope(path, &scope(), text(v, "attempt"), estimate, s)
            });
            return ledger(done, |()| json!({"status": "settled"}));
        }
        _ => {}
    }
    if let Some(budget) = s.budgets.get(&at) {
        let hold = hold(v);
        match command {
            "reserve" => return store(budget.reserve(&hold).await, |fresh| json!(fresh)),
            "settle" => {
                return store(budget.settle(&hold, units(&v["actual"])).await, |()| Value::Null);
            }
            "note" => {
                budget.note_request(&hold, text(v, "provider"), text(v, "id")).await;
                return Value::Null;
            }
            "reserve_operation" | "settle_operation" => {
                let (id, works) = (hold.attempt.0.clone(), v["works"] == true);
                let table = "CREATE TABLE IF NOT EXISTS test_operations (attempt TEXT, step TEXT)";
                let note = move |step: &'static str| {
                    let id = id.clone();
                    Box::new(move |db: &rusqlite::Connection| {
                        db.execute_batch(table)?;
                        db.execute("INSERT INTO test_operations VALUES (?, ?)", [&id, step])?;
                        Ok(works)
                    })
                };
                let done = if command == "reserve_operation" {
                    budget.reserve_operation(&hold, note("create"), note("abort")).await
                } else {
                    let actual = units(&v["actual"]);
                    budget
                        .settle_operation(&hold, actual, note("finish"))
                        .await
                        .map_err(StoreError::from)
                };
                return store(done, |done| json!(done));
            }
            "balances" => {
                return store(budget.balances(&hold.caps).await, |list| {
                    list.iter()
                        .map(|(period, b)| {
                            json!([
                                period,
                                b.cap.0.to_string(),
                                b.committed.0.to_string(),
                                b.pending.0.to_string(),
                                b.remaining.to_string()
                            ])
                        })
                        .collect()
                });
            }
            _ => {}
        }
    }
    if let Some((registry, lookups)) = s.keys.get(&at) {
        let (key, id) = (text(v, "key"), text(v, "key_id"));
        match command {
            "lookup" => {
                return store(lookups.lookup(&digest(v)).await, |c| {
                    c.as_ref().map_or(Value::Null, caller)
                });
            }
            "lookup_active" => {
                return store(lookups.lookup_active(&digest(v)).await, |i| {
                    i.as_ref().map_or(Value::Null, info)
                });
            }
            "register" => return keys(registry.register(key, &access(v)), |id| json!(id)),
            "update" => return keys(registry.update(id, &access(v)), |b| json!(b)),
            "rotate" => return keys(registry.rotate(key, text(v, "new")), |b| json!(b)),
            "rotate_id" => return keys(registry.rotate_id(id, text(v, "new")), |b| json!(b)),
            "revoke" => return keys(registry.revoke(key), |_| Value::Null),
            "revoke_id" => return keys(registry.revoke_id(id), |b| json!(b)),
            "block" => return keys(registry.set_blocked(id, v["blocked"] == true), |b| json!(b)),
            "block_key" => {
                return keys(registry.block_key(key, v["blocked"] == true), |b| json!(b));
            }
            "describe" => {
                return keys(registry.describe(id), |i| i.as_ref().map_or(Value::Null, info));
            }
            "keys" => return keys(registry.keys(), |list| list.iter().map(info).collect()),
            _ => {}
        }
    }
    json!({"error": format!("no store or command: {command}")})
}

async fn serve() -> Res<()> {
    let mut stores = Stores::default();
    let mut out = std::io::stdout();
    for line in std::io::stdin().lock().lines() {
        let answer = step(&mut stores, &serde_json::from_str(&line?)?).await;
        writeln!(out, "{answer}")?;
        out.flush()?;
    }
    Ok(())
}

/// Same behaviour as `load` in tests/py/common.py. One log line before and after each call.
async fn load(path: &str, id: &str, seconds: u64, tasks: u64, log: &str) -> Res<()> {
    let store = Arc::new(SqliteBudget::new(Path::new(path), id)?);
    let log =
        Arc::new(Mutex::new(std::fs::OpenOptions::new().append(true).create(true).open(log)?));
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut running = Vec::new();
    for task in 0..tasks {
        let (store, log) = (store.clone(), log.clone());
        running.push(tokio::spawn(async move {
            let write = |line: Value| {
                if let Ok(mut log) = log.lock() {
                    // One write per line, so a kill can't cut a line in half.
                    let _ = log.write_all(format!("{line}\n").as_bytes());
                }
            };
            let mut n = task;
            while Instant::now() < end {
                let attempt = store.new_attempt();
                let random = u128::from_str_radix(&attempt.0, 16).unwrap_or(0);
                n += 1;
                let caps = load_caps(n);
                let hold = Hold { attempt, estimate: Units(random % 1000), caps };
                let answer = store.reserve(&hold).await;
                let scopes: Vec<_> = hold.caps.iter().map(|c| c.scope.clone()).collect();
                write(json!({"op": "reserve", "attempt": hold.attempt.0, "scopes": scopes,
                             "estimate": hold.estimate.0.to_string(),
                             "answer": store_name(answer)}));
                if answer != Ok(true) || random >> 20 & 15 == 0 {
                    continue; // Leave one in sixteen pending.
                }
                let actual = Units((random >> 32) % 1100);
                // As the pipeline should: keep the hold and repeat what can be repeated.
                let start = Instant::now();
                let mut answer = store.try_settle(&hold, actual).await;
                let mut retries = 0;
                while answer.is_err_and(SettleError::retryable) && retries < 20 {
                    retries += 1;
                    answer = store.try_settle(&hold, actual).await;
                }
                write(json!({"op": "settle", "attempt": hold.attempt.0,
                             "actual": actual.0.to_string(), "retries": retries,
                             "seconds": start.elapsed().as_secs_f64(),
                             "answer": store_name(answer.map(|()| true).map_err(StoreError::from))}));
            }
        }));
    }
    for task in running {
        task.await?;
    }
    store.close(Duration::from_secs(10)).await;
    Ok(())
}
fn store_name(answer: Result<bool, StoreError>) -> Value {
    store(answer, |fresh| json!(fresh))
}
/// Clients c0 to c4 in teams t0 and t1. c4 has a small cap that runs out.
fn load_caps(n: u64) -> Arc<[Cap]> {
    let client = n % 5;
    let cap = if client == 4 { 200_000 } else { 1_000_000_000_000_000_000_000_000 };
    let large = Units(2_000_000_000_000_000_000_000_000);
    [
        Cap { scope: format!("client:c{client}"), daily: Some(Units(cap)), monthly: Some(large) },
        Cap { scope: format!("team:t{}", client % 2), daily: Some(large), monthly: None },
    ]
    .into()
}

/// Look one key up in a loop. The writer keeps the highest committed generation in a file
/// name that is renamed after each commit, so a stale answer is one below what we saw first.
async fn freshness(path: &str, seconds: u64, hex: &str, counter: &str) -> Res<()> {
    // Opening needs the write lock for a moment, and the test's writer may hold it.
    let mut opened = SqliteKeys::open(Path::new(path), false);
    for _ in 0..5 {
        if opened.is_err() {
            opened = SqliteKeys::open(Path::new(path), false);
        }
    }
    let store = Arc::new(opened?);
    let digest = digest(&json!({ "digest": hex }));
    let end = Instant::now() + Duration::from_secs(seconds);
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let (store, counter) = (store.clone(), counter.to_owned());
        tasks.push(tokio::spawn(async move {
            let (mut looks, mut stale, mut errors, mut changes, mut last) =
                (0u64, 0u64, 0u64, 0u64, 0);
            while Instant::now() < end {
                let floor: u64 = std::fs::read_to_string(&counter)
                    .ok()
                    .and_then(|s| s.trim().parse().ok())
                    .unwrap_or(0);
                // Odd generations are blocked. Even ones name themselves in the model list.
                match store.lookup(&digest).await {
                    Ok(found) => {
                        looks += 1;
                        let seen = found.and_then(|c| {
                            c.models.iter().next()?.strip_prefix('g')?.parse::<u64>().ok()
                        });
                        match seen {
                            Some(seen) => {
                                stale += u64::from(seen < floor);
                                changes += u64::from(seen != last);
                                last = seen;
                            }
                            // Blocked: the current generation is odd, so it is at least one.
                            None => changes += u64::from(last != u64::MAX),
                        }
                        if seen.is_none() {
                            last = u64::MAX;
                        }
                    }
                    Err(_) => errors += 1,
                }
            }
            (looks, stale, errors, changes)
        }));
    }
    let mut total = [0u64; 4];
    for task in tasks {
        let (a, b, c, d) = task.await?;
        for (sum, n) in total.iter_mut().zip([a, b, c, d]) {
            *sum += n;
        }
    }
    println!(
        "{}",
        json!({"looks": total[0], "stale": total[1], "errors": total[2], "changes": total[3]})
    );
    Ok(())
}

/// Time lookups and money calls on an idle file. Indicative only.
async fn measure(keys: &str, hex: &str, budget: &str) -> Res<()> {
    let digest = digest(&json!({ "digest": hex }));
    let store = SqliteKeys::open(Path::new(keys), false)?;
    let mut times = Vec::new();
    for _ in 0..20_000 {
        let start = Instant::now();
        store.lookup(&digest).await?;
        times.push(start.elapsed());
    }
    times.sort();
    println!("lookup p50 {:?} p99 {:?}", times[10_000], times[19_800]);
    let id = prepare_budget_db(Path::new(budget), None)?;
    let store = Arc::new(SqliteBudget::new(Path::new(budget), &id)?);
    for tasks in [1, 64] {
        let start = Instant::now();
        let mut running = Vec::new();
        for _ in 0..tasks {
            let store = store.clone();
            running.push(tokio::spawn(async move {
                for n in 0..100 {
                    let attempt = store.new_attempt();
                    let hold = Hold { attempt, estimate: Units(5), caps: load_caps(n % 4) };
                    let _ = store.reserve(&hold).await;
                    let _ = store.settle(&hold, Units(3)).await;
                }
            }));
        }
        for task in running {
            task.await?;
        }
        let each = start.elapsed() / (tasks * 100);
        println!("{tasks} at once: {each:?} per reserve and settle");
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Res<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args[..] {
        ["serve"] => serve().await,
        ["load", path, id, seconds, tasks, log] => {
            load(path, id, seconds.parse()?, tasks.parse()?, log).await
        }
        ["freshness", path, seconds, digest, counter] => {
            freshness(path, seconds.parse()?, digest, counter).await
        }
        ["measure", keys, digest, budget] => measure(keys, digest, budget).await,
        _ => Err("usage: drive serve | load | freshness | measure".into()),
    }
}
