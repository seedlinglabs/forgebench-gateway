//! Compares every discovery and estimate route with the Python gateway on generated setups.
//!
//! Needs Python with the gateway on PYTHONPATH. GW_CASES and GW_SEED change
//! the sample.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use common::{number, python_lines};
use gw_discovery::{Discovery, Estimate, Query, Refusal};
use gw_policy_config::Config;
use gw_types::{Balance, Caller, Dialect, ErrorKind, GatewayError, Rendered, Units};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

const MODELS: &str = "/v1/models";
const CHAT: &str = "/v1/chat/completions";

fn strings(value: &Value) -> impl Iterator<Item = String> + '_ {
    value.as_array().unwrap().iter().map(|item| item.as_str().unwrap().to_owned())
}

/// What the minute store says about a client that has no limit while others do.
fn charge(config: &Config, caller: &Caller) -> Result<(), Refusal> {
    let Some(minutes) = &config.limits.minutes else { return Ok(()) };
    let client = caller.client.as_deref().unwrap();
    let known = minutes.clients.as_ref().is_none_or(|clients| clients.contains_key(client))
        && (minutes.teams.is_none() || minutes.membership.contains_key(client));
    let refusal = GatewayError::local(ErrorKind::Limit, 403, "Gateway rate limit unavailable");
    if known { Ok(()) } else { Err(Refusal { error: refusal, headers: Vec::new() }) }
}

/// What the server does around this crate: the operation grant, and routes that are turned off.
fn answer(
    config: &Config,
    discovery: &Discovery,
    request: &Value,
    cooling: &[(String, Option<String>)],
) -> Option<Rendered> {
    let text = |name: &str| request[name].as_str().unwrap();
    let caller = Caller {
        client: request["client"].as_str().map(Arc::from),
        team: None,
        models: Arc::new(strings(&request["models"]).collect()),
        operations: request["operations"]
            .is_array()
            .then(|| Arc::new(strings(&request["operations"]).collect())),
        expires_at: None,
        digest: [0; 32],
    };
    let (op, body) = (text("op"), text("body"));
    let anthropic = request["anthropic"].as_bool().unwrap();
    let dialect = if anthropic { Dialect::Anthropic } else { Dialect::OpenAi };
    let (served, grant) = match op {
        "key" => (discovery.serves_key_info(), "/v1/key/info"),
        "usage" => (discovery.serves_self_usage(), "/v1/usage/self"),
        "count" => (config.process.tokenizer_dir.is_some(), CHAT),
        "quote" => (discovery.serves_quotes(), CHAT),
        _ => (true, MODELS),
    };
    if !served {
        return None;
    }
    if let Some(refusal) = config.access.operation_refusal(&caller, grant) {
        return Some(gw_types::render(&GatewayError::permission(refusal), dialect));
    }
    let query = Query::parse(Some(text("query")));
    let cool = |alias: &str| {
        let tag = config.access.routing_tag(&caller, alias);
        cooling.iter().any(|(name, known)| name == alias && known.as_deref() == tag)
    };
    let has_body = !body.is_empty();
    let answer: Result<Rendered, Refusal> = match op {
        "list" => discovery.list(&caller, &query, anthropic, &cool),
        "retrieve" => discovery.retrieve(&caller, text("alias"), anthropic),
        "params" => discovery.chat_params(&caller, &query),
        "info" => discovery.model_info(&caller, &query, has_body),
        "group" => discovery.model_group_info(&caller, &query, has_body),
        "key" => discovery.key_info(&caller, &query, has_body),
        "usage" => discovery.check_usage(&caller, &query).and_then(|client| {
            assert_eq!(Some(client), caller.client.as_deref());
            let balances = request["balance"].as_array().unwrap().iter().map(|row| {
                let part = |i: usize| -> u128 { row[i].as_str().unwrap().parse().unwrap() };
                let (cap, committed, pending) = (part(1), part(2), part(3));
                let period = if row[0] == "daily" { "daily" } else { "monthly" };
                let balance = Balance {
                    cap: Units(cap),
                    committed: Units(committed),
                    pending: Units(pending),
                    remaining: cap as i128 - committed as i128 - pending as i128,
                };
                (period, balance)
            });
            Discovery::usage(Ok(balances.collect()))
        }),
        "count" => discovery
            .check_estimate(&caller, &query, Estimate::Tokens)
            .and_then(|()| discovery.plan_count(&caller, &query, body.as_bytes()))
            .and_then(|plan| charge(config, &caller).map(|()| plan.reply(7))),
        "quote" => {
            discovery.plan_quote(&caller, &query, &body.to_owned().into()).and_then(|plan| {
                charge(config, &caller)?;
                discovery.quote(&caller, &plan)
            })
        }
        _ => unreachable!(),
    };
    Some(answer.unwrap_or_else(|refusal| refusal.render(dialect)))
}

#[test]
#[ignore = "needs the Python gateway"]
fn answers_match_python() {
    let folder = std::env::temp_dir().join(format!("gw-discovery-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    std::fs::set_permissions(&folder, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let (count, seed) = (number("GW_CASES", 300), number("GW_SEED", 1));
    let arguments = [&count.to_string(), &seed.to_string(), folder.to_str().unwrap()];
    let mut statuses: BTreeMap<(String, u64), u64> = BTreeMap::new();
    let (mut refused, mut problems) = (0, Vec::new());
    python_lines("oracle_discovery.py", &arguments, |case| {
        let env: HashMap<String, String> = serde_json::from_value(case["env"].clone()).unwrap();
        let external = case["external"].as_bool().unwrap();
        let loaded = gw_policy_config::load_with(&|name| env.get(name).cloned(), external);
        let config = match loaded {
            Ok(config) => config,
            Err(error) => {
                refused += 1;
                if case["error"].is_null() {
                    problems.push(format!("only refused here: {error}\n{env:?}"));
                }
                return;
            }
        };
        if !case["error"].is_null() {
            problems.push(format!("only refused by Python: {}", case["error"]));
            return;
        }
        let discovery = Discovery::new(&config);
        let cooling: Vec<(String, Option<String>)> =
            serde_json::from_value(case["cooling"].clone()).unwrap();
        for request in case["requests"].as_array().unwrap() {
            let want = &request["answer"];
            let status = want["status"].as_u64().unwrap();
            *statuses.entry((request["op"].as_str().unwrap().into(), status)).or_default() += 1;
            let Some(got) = answer(&config, &discovery, request, &cooling) else {
                if status != 404 {
                    problems.push(format!("not served here: {request}"));
                }
                continue;
            };
            let mut headers: Vec<(String, String)> =
                serde_json::from_value(want["headers"].clone()).unwrap();
            headers.retain(|(name, _)| name != "content-type");
            // Added here: Python lets caches keep one model and a refused healthy_only.
            let op = request["op"].as_str().unwrap();
            if headers.is_empty() && (op == "retrieve" && status == 200 || status == 422) {
                headers.push(("cache-control".into(), "private, no-store".into()));
            }
            // Added here: a missing key or grant is final, and some clients ask again for minutes. A
            // limit isn't. Only the first kind has a detail.
            let detail = want["body"].as_str().unwrap().contains(r#""detail":"#);
            if matches!(status, 401 | 403) && detail {
                headers.push(("x-should-retry".into(), "false".into()));
                headers.sort();
            }
            let mut ours: Vec<(String, String)> =
                got.headers.iter().map(|(name, value)| ((*name).into(), value.clone())).collect();
            ours.sort();
            let body = std::str::from_utf8(&got.body).unwrap();
            if (u64::from(got.status), body) != (status, want["body"].as_str().unwrap())
                || ours != headers
            {
                problems.push(format!("{request}\ngot {} {ours:?} {body}", got.status));
            }
        }
    });
    let _ = std::fs::remove_dir_all(&folder);
    println!("{count} setups, {refused} refused by both, answers {statuses:?}");
    for problem in problems.iter().take(5) {
        println!("{problem}\n");
    }
    assert!(problems.is_empty(), "{} differences", problems.len());
}
