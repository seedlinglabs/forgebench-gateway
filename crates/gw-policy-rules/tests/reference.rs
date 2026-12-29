//! Replays random cases that the Python gateway answered. See reference.py.
//!
//! Needs Python 3.12 with the gateway on PYTHONPATH and fails without it.
//! `GW_CASES` multiplies every case count. `GW_SEED` changes the cases.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io::{BufRead, BufReader},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use gw_policy_rules::{types::*, *};
use serde_json::Value as Json;

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |text| text.parse().unwrap())
}

/// Runs `check` on every case and returns how many there were.
fn replay(mode: &str, count: u64, mut check: impl FnMut(&Json)) -> u64 {
    let mut child = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/reference.py"))
        .arg(mode)
        .arg(setting("GW_SEED", 1).to_string())
        .arg((count * setting("GW_CASES", 1)).to_string())
        .stdout(Stdio::piped())
        .spawn()
        .expect("python3 is required");
    let (mut cases, mut done) = (0, false);
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let case: Json = serde_json::from_str(&line.unwrap()).unwrap();
        if case == "done" {
            done = true;
            break;
        }
        check(&case);
        cases += 1;
    }
    assert!(
        child.wait().unwrap().success() && done,
        "{mode} stopped early"
    );
    println!("{mode}: {cases} cases agree");
    cases
}

fn value(json: &Json) -> Value {
    match json {
        Json::Null => Value::Null,
        Json::Bool(flag) => Value::Bool(*flag),
        Json::Number(number) => Value::Number(Number::new(&number.to_string()).unwrap()),
        Json::String(text) => Value::String(text.clone()),
        Json::Array(items) => Value::Array(items.iter().map(value).collect()),
        Json::Object(members) => {
            Value::Object(members.iter().map(|(k, v)| (k.clone(), value(v))).collect())
        }
    }
}

fn some(json: &Json) -> Option<Value> {
    (!json.is_null()).then(|| value(json))
}

fn wide(json: &Json) -> u128 {
    json.as_str().unwrap().parse().unwrap()
}

fn operation(path: &str) -> Operation {
    match path {
        "/v1/chat/completions" => Operation::Chat,
        "/v1/messages" => Operation::Messages,
        "/v1/messages/count_tokens" => Operation::CountTokens,
        "/v1/responses" => Operation::Responses,
        "/v1/responses/input_tokens" => Operation::InputTokens,
        "/v1/responses/compact" => Operation::Compact,
        "/v1/embeddings" => Operation::Embeddings,
        "/v1/audio/speech" => Operation::Speech,
        "/v1/rerank" => Operation::Rerank,
        "/v1/ocr" => Operation::Ocr,
        other => panic!("{other}"),
    }
}

fn family(name: &str) -> Family {
    Family(
        [
            "openai",
            "anthropic",
            "gemini",
            "azure",
            "elevenlabs",
            "voyage",
        ]
        .into_iter()
        .find(|known| *known == name)
        .unwrap(),
    )
}

// Pools

#[derive(Default)]
struct FakeClock(AtomicU64);
impl Clock for FakeClock {
    fn mono(&self) -> Duration {
        Duration::from_nanos(self.0.load(Ordering::Relaxed))
    }
    fn wall(&self) -> f64 {
        0.0
    }
}

struct SplitMix(AtomicU64);
impl RandomSource for SplitMix {
    fn next_u64(&self) -> u64 {
        let mut z = self
            .0
            .load(Ordering::Relaxed)
            .wrapping_add(0x9e37_79b9_7f4a_7c15);
        self.0.store(z, Ordering::Relaxed);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
}

fn config(json: &Json) -> PoolConfig {
    let weights = json["weights"].as_array().unwrap();
    let column = |name: &str, i: usize| match &json[name] {
        Json::Null => None,
        values => values[i].as_u64(),
    };
    PoolConfig {
        strategy: Strategy::parse(json["strategy"].as_str().unwrap()).unwrap(),
        cooldown_seconds: json["cooldown_seconds"].as_u64().unwrap() as u32,
        allowed_fails: json["allowed_fails"].as_u64().map(|n| n as u32),
        retry_on_429: false,
        replicas: weights
            .iter()
            .enumerate()
            .map(|(i, weight)| Replica {
                weight: weight.as_u64().map(|n| n as u32),
                max_parallel_requests: column("max_parallel_requests", i),
                rpm: column("rpm", i),
                tpm: column("tpm", i),
                max_input_tokens: column("max_input_tokens", i),
                order: json["order"].get(i).and_then(Json::as_i64),
                routing_tag: json["tags"].get(i).map(|t| t.as_str().unwrap().into()),
            })
            .collect(),
    }
}

#[test]
fn pool_configurations() {
    let (mut accepted, mut refused) = (0, 0);
    replay("configs", 20_000, |case| {
        let single = case["single"].as_bool().unwrap();
        let clock = Arc::new(FakeClock::default());
        let random = Arc::new(SystemRandom::default());
        match Pool::new(&config(&case["config"]), single, clock, random) {
            Ok(pool) => {
                accepted += 1;
                let ours = [
                    pool.single_attempt(),
                    pool.rpm_limited(),
                    pool.tpm_limited(),
                    pool.input_limited(),
                    pool.has_order(),
                ];
                assert_eq!(case["result"], serde_json::json!(ours), "{case}");
            }
            Err(ConfigError(message)) => {
                refused += 1;
                let theirs = case["result"].as_str().unwrap_or_else(|| panic!("{case}"));
                let theirs = theirs.replace("Expected a tuple of", "Expected");
                assert_eq!(theirs.replace("deployment weights", "deployments"), message);
            }
        }
    });
    assert!(accepted > 1000 && refused > 1000);
}

#[test]
fn pool_schedules() {
    let mut seen: BTreeMap<String, u64> = BTreeMap::new();
    replay("pools", 600, |case| {
        let config = config(&case["config"]);
        let clock = Arc::new(FakeClock::default());
        let seed = case["seed"].as_str().unwrap().parse().unwrap();
        let random = Arc::new(SplitMix(AtomicU64::new(seed)));
        let pool = Pool::new(&config, false, clock.clone(), random).unwrap();
        let mut live: Vec<Lease> = Vec::new();
        for (step, op) in case["ops"].as_array().unwrap().iter().enumerate() {
            let context = || format!("step {step} of {}: {op}", case["config"]);
            clock.0.store(op["at"].as_u64().unwrap(), Ordering::Relaxed);
            let lease = op["lease"].as_u64().map(|n| n as usize);
            let mut note = |what: &str| {
                let name = format!("{} {what}", config.strategy.name());
                *seen.entry(name).or_default() += 1;
            };
            match op["op"].as_str().unwrap() {
                "acquire" => {
                    let exclude = op["exclude"].as_u64().map(|n| n as usize);
                    match pool.acquire(op["tokens"].as_u64(), op["input"].as_u64(), exclude) {
                        Ok(lease) => {
                            assert_eq!(op["result"], lease.index() as u64, "{}", context());
                            live.push(lease);
                            note("picks");
                        }
                        Err(PoolRefusal::MissingEstimate) => {
                            assert_eq!(op["result"], "missing", "{}", context());
                            note("missing");
                        }
                        Err(refusal) => {
                            let ours = serde_json::json!([
                                refusal.code(),
                                refusal.status(),
                                refusal.message(),
                                refusal.retry_after()
                            ]);
                            assert_eq!(op["result"], ours, "{}", context());
                            note(refusal.code());
                            if op["negative"] == true {
                                note("negative delay shown as zero");
                            }
                        }
                    }
                }
                "observe" => {
                    let seconds = op["seconds"].as_str().unwrap().parse().unwrap();
                    live[lease.unwrap()].observe(seconds);
                }
                "release" => {
                    let lease = live.remove(lease.unwrap());
                    if op["failed"] == true {
                        lease.failed(op["after"].as_u64());
                    }
                }
                _ => assert_eq!(op["result"], pool.all_cooling(), "{}", context()),
            }
        }
    });
    println!("{seen:#?}");
    for strategy in Strategy::ALL {
        assert!(seen[&format!("{} picks", strategy.name())] > 20_000);
    }
}

#[test]
fn team_groups() {
    let mut accepted = 0;
    replay("groups", 10_000, |case| {
        let clock: Arc<dyn Clock> = Arc::new(FakeClock::default());
        let random: Arc<dyn RandomSource> = Arc::new(SystemRandom::default());
        let pools = case["aliases"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(alias, json)| (alias.clone(), config(json).bind(&clock, &random).unwrap()))
            .collect();
        let text = |json: &Json| json.as_str().unwrap().to_owned();
        let grants = case["grants"].as_object().map(|teams| {
            teams
                .iter()
                .map(|(team, tags)| {
                    let tags = tags.as_object().unwrap();
                    let tags = tags.iter().map(|(k, v)| (k.clone(), text(v))).collect();
                    (team.clone(), tags)
                })
                .collect::<BTreeMap<_, BTreeMap<_, _>>>()
        });
        let members = case["members"].as_object().unwrap();
        let members = members.iter().map(|(k, v)| (k.clone(), text(v))).collect();
        let groups = match DeploymentGroups::new(pools, grants.as_ref(), members) {
            Ok(groups) => groups,
            Err(_) => return assert!(case["result"].is_null(), "{case}"),
        };
        accepted += 1;
        for answer in case["result"]
            .as_array()
            .unwrap_or_else(|| panic!("{case}"))
        {
            let ours = match groups.select(answer[0].as_str(), answer[1].as_str().unwrap()) {
                Ok(None) => Json::Null,
                Ok(Some(g)) => serde_json::json!([g.tag, g.members, g.pool.single_attempt()]),
                Err(GroupError::NoClient) => "PermissionError".into(),
                Err(GroupError::NotGranted) => "KeyError".into(),
            };
            assert_eq!(answer[2], ours, "{case}");
        }
    });
    assert!(accepted > 1000);
}

// Prices

#[derive(Default, Debug)]
struct Money {
    refused: u64,
    free: u64,
    charged: u64,
    pending: u64,
    too_large_to_hold: u64,
    too_large_to_charge: u64,
    counter_too_large: u64,
    split_missing_in_proof: u64,
}

impl Money {
    /// Returns true if the call was admitted.
    fn estimate(&mut self, case: &Json, ours: Result<Units, GatewayError>, free: bool) -> bool {
        assert_eq!(case["free"] == true, free, "{case}");
        if free {
            self.free += 1;
            return false;
        }
        let estimate = case["estimate"].as_str();
        match ours {
            Ok(Units(amount)) => {
                assert_eq!(estimate, Some(&*amount.to_string()), "{case}");
                true
            }
            Err(error) => {
                let code = error.code.as_deref().unwrap_or("upstream_error");
                if let Some(text) = estimate {
                    // Python holds more than 128 bits. No cap can cover that here.
                    assert!(text.parse::<u128>().is_err(), "{case}");
                    assert_eq!((error.status, code), (Some(429), "insufficient_quota"));
                    self.too_large_to_hold += 1;
                    return false;
                }
                let ours = serde_json::json!([error.status, error.message, code]);
                assert_eq!(case["refused"], ours, "{case}");
                self.refused += 1;
                false
            }
        }
    }

    fn charge(&mut self, case: &Json, ours: Charge) {
        match (case["charge"].as_str(), ours) {
            (None, Charge::Pending) => self.pending += 1,
            (Some(text), Charge::Exact(Units(amount))) => {
                assert_eq!(text, amount.to_string(), "{case}");
                self.charged += 1;
            }
            (Some(_), Charge::Pending) if case["wide"] == true => self.counter_too_large += 1,
            (Some(text), Charge::Pending) if text.parse::<u128>().is_err() => {
                self.too_large_to_charge += 1;
            }
            _ => panic!("{ours:?} for {case}"),
        }
    }
}

fn call(path: &str, provider: &str) -> Call {
    Call {
        op: operation(path),
        alias: "alias".into(),
        family: family(provider),
        upstream_model: "model".into(),
        stream: false,
        prompt_tokens: 0,
        completion_tokens: 0,
        bound: PromptBound::default(),
        requested_output: None,
        full_input: None,
        units: None,
    }
}

#[test]
fn text_prices() {
    let mut money = Money::default();
    replay("text", 200_000, |case| {
        let rates: Vec<u128> = case["rates"].as_array().unwrap().iter().map(wide).collect();
        let [normal, read, short, long, output] = rates[..] else {
            panic!()
        };
        let cached = CachedRates {
            normal,
            read,
            output,
        };
        let kind = case["kind"].as_str().unwrap();
        let price = match kind {
            "flat" | "reserve" | "capped" => {
                let rates = TextRates {
                    reserve_max_output: kind != "flat",
                    longest: (kind == "capped").then_some(1000),
                    ..TextRates::flat(normal, output)
                };
                TextPrice::Flat(rates)
            }
            "messages" => TextPrice::Messages(MessagesRates {
                normal,
                read,
                short,
                long,
                output,
            }),
            "chat" => TextPrice::OpenAiChat(cached),
            _ => TextPrice::OpenAiResponses(cached),
        };
        let (json, bound, extent) = (&case["call"], &case["bound"], &case["extent"]);
        let provider = json["provider"].as_str().unwrap();
        let call = Call {
            stream: json["stream"].as_bool().unwrap(),
            prompt_tokens: json["prompt"].as_u64().unwrap(),
            completion_tokens: json["completion"].as_u64().unwrap(),
            requested_output: json["requested"].as_u64(),
            bound: PromptBound {
                text: 1,
                unbounded: bound["unbounded"].as_bool().unwrap(),
                has_media: bound["media"].as_bool().unwrap(),
                cache_writes: bound["cache_writes"].as_bool().unwrap(),
                extent: Some(Extent {
                    input: extent["input"].as_u64().unwrap(),
                    images: extent["images"].as_u64(),
                    images_estimated: extent["images_estimated"].as_u64().unwrap(),
                    choices: extent["choices"].as_u64(),
                    surcharge: (bound["media"] == true).then_some(Surcharge::Content),
                    cache: None,
                    most_input: extent["most"][0].as_u64().unwrap(),
                    most_output: extent["most"][1].as_u64().unwrap(),
                }),
                ..PromptBound::default()
            },
            ..call(json["path"].as_str().unwrap(), provider)
        };
        let mut book = PriceBook::default();
        if case["priced"] == true {
            book.text.insert((provider.into(), "model".into()), price);
        }
        // Python has a hook without a route check that no policy can build.
        let ours = if call.op == Operation::Embeddings && case["priced"] == true {
            price.estimate(&call)
        } else if call.op == Operation::Embeddings {
            return;
        } else {
            book.estimate(&call)
        };
        if !money.estimate(case, ours, book.is_free(&call)) {
            return;
        }
        let raw = &case["outcome"];
        let (usage, messages, responses) = (
            some(&raw["usage"]),
            some(&raw["messages_evidence"]),
            some(&raw["responses_evidence"]),
        );
        let seen = TextOutcome {
            unsent: raw["unsent"].as_bool().unwrap(),
            usage_unverified: raw["usage_unverified"].as_bool().unwrap(),
            usage_final: raw["usage_final"].as_bool().unwrap(),
            usage: usage.as_ref(),
            messages_evidence: messages.as_ref(),
            responses_evidence: responses.as_ref(),
            delivered: raw["delivered"].as_u64(),
        };
        let direct = price.settle(&call, &seen);
        money.charge(case, direct);
        let outcome = Outcome {
            state: State::Complete,
            status: Some(200),
            proof: text_proof(&call, &seen),
        };
        let proven = book.charge(&call, &outcome);
        if proven != direct {
            // The shared proof has one count for both kinds of cache writes.
            assert_eq!((proven, kind), (Charge::Pending, "messages"), "{case}");
            assert_ne!(short, long, "{case}");
            money.split_missing_in_proof += 1;
        }
    });
    println!("{money:#?}");
    assert!(money.charged > 20_000 && money.pending > 20_000 && money.refused > 1000);
    assert!(money.too_large_to_hold > 0);
}

fn counter(json: &Json) -> Counter {
    match json {
        Json::Null => Counter::Absent,
        Json::Number(n) => n.as_u64().map_or(Counter::Invalid, Counter::Count),
        _ => Counter::Invalid,
    }
}

#[test]
fn unit_prices() {
    let mut money = Money::default();
    replay("units", 200_000, |case| {
        let (path, provider) = (
            case["path"].as_str().unwrap(),
            case["provider"].as_str().unwrap(),
        );
        let kind = match case["unit"].as_str().unwrap() {
            "tokens" => UnitKind::Tokens,
            "characters" => UnitKind::Characters,
            _ => UnitKind::Pages,
        };
        let call = Call {
            units: case["amount"].as_u64().map(|amount| (kind, amount)),
            bound: PromptBound {
                extent: Some(Extent {
                    input: case["input"].as_u64().unwrap(),
                    images: Some(0),
                    images_estimated: 0,
                    choices: Some(1),
                    surcharge: None,
                    cache: None,
                    most_input: case["most"].as_u64().unwrap(),
                    most_output: case["most"].as_u64().unwrap(),
                }),
                ..PromptBound::default()
            },
            ..call(path, provider)
        };
        let mut book = PriceBook::default();
        let (key, units) = ((provider.into(), "model".into()), wide(&case["price"]));
        if case["priced"] == true && call.op == Operation::Speech {
            book.speech.insert(key, SpeechPrice(units));
        } else if case["priced"] == true {
            let strict = case["strict"].as_bool().unwrap();
            book.embeddings.insert(
                key,
                EmbeddingPrice {
                    per_token: units,
                    strict,
                },
            );
        }
        if !money.estimate(case, book.estimate(&call), book.is_free(&call)) {
            return;
        }
        let raw = &case["outcome"];
        let seen = UnitOutcome {
            state: match raw["state"].as_str().unwrap() {
                "complete" => State::Complete,
                "failed" => State::Failed,
                _ => State::Interrupted,
            },
            status: raw["status"].as_u64().map(|n| n as u16),
            unsent: raw["unsent"].as_bool().unwrap(),
            usage_unverified: raw["usage_unverified"].as_bool().unwrap(),
            actual: match &raw["actual"] {
                Json::Null => Quantity::Missing,
                Json::Number(n) => Quantity::Whole(n.as_u64().unwrap()),
                _ => Quantity::Other,
            },
            prompt_tokens: counter(&raw["prompt"]),
            completion_tokens: counter(&raw["completion"]),
            total_tokens: counter(&raw["total"]),
            search_units: counter(&raw["search"]),
            local_embedding_tokens: counter(&raw["local"]),
        };
        let proof = if call.op == Operation::Speech {
            speech_proof(&call, &seen)
        } else {
            embedding_proof(&seen)
        };
        let outcome = Outcome {
            state: seen.state,
            status: seen.status,
            proof,
        };
        money.charge(case, book.charge(&call, &outcome));
    });
    println!("{money:#?}");
    assert!(money.charged > 20_000 && money.pending > 10_000 && money.refused > 10_000);
}

// Tools and provider state

fn names(json: &Json) -> BTreeSet<String> {
    let items = json.as_array().unwrap().iter();
    items.map(|name| name.as_str().unwrap().into()).collect()
}

#[test]
fn tool_permissions() {
    let mut seen = [0u64; 6];
    replay("tools", 200_000, |case| {
        let raw = value(&case["raw"]);
        match compile_tool_allowlists(Some(&raw), ["m1", "m2", "m3"]) {
            Ok(rules) => {
                assert_eq!(serde_json::to_value(rules).unwrap(), sorted(&case["rules"]));
                seen[0] += 1;
            }
            Err(ConfigError(message)) => {
                assert_eq!(case["rules"], message, "{case}");
                seen[1] += 1;
            }
        }
        let allowed = names(&case["allowed"]);
        let callable = request_tools(&value(&case["body"]), &allowed).ok();
        let theirs = (!case["callable"].is_null()).then(|| names(&case["callable"]));
        seen[2 + usize::from(callable.is_some())] += 1;
        assert_eq!(callable, theirs, "{case}");
        let passed = check_response_tools(&value(&case["reply"]), &allowed).is_ok();
        seen[4 + usize::from(passed)] += 1;
        assert_eq!(case["passed"], passed, "{case}");
    });
    println!(
        "rules accepted, refused, requests refused, accepted, replies refused, accepted: {seen:?}"
    );
    assert!(seen.iter().all(|&count| count > 10_000));
}

fn sorted(json: &Json) -> Json {
    let members: BTreeMap<_, _> = json.as_object().unwrap().iter().collect();
    serde_json::to_value(members).unwrap()
}

#[test]
fn provider_state() {
    let mut bound = 0u64;
    let cases = replay("state", 200_000, |case| {
        let path = case["path"].as_str().unwrap();
        let ours = requires_single_deployment(operation(path), &value(&case["body"]));
        assert_eq!(case["result"], ours, "{case}");
        bound += u64::from(ours);
    });
    println!("{bound} of {cases} are bound to one deployment");
    assert!(bound > cases / 10 && bound < cases / 10 * 9);
}

// Estimates

#[test]
fn cost_estimates() {
    let mut seen = [0u64; 3];
    replay("estimates", 200_000, |case| {
        let rate = |pair: &Json| Rate::new(wide(&pair[0]), pair[1].as_i64().unwrap() as i32);
        let pairs = &case["pairs"];
        let mut rates = QuoteRates {
            input: rate(&pairs[0]),
            output: rate(&pairs[1]),
            read: (!pairs[2].is_null()).then(|| rate(&pairs[2])),
            write: (!pairs[3].is_null()).then(|| rate(&pairs[3])),
        };
        if let Some(flat) = case["flat"].as_array() {
            let units = flat[2].as_u64().unwrap();
            let ours = QuoteRates::from_flat(wide(&flat[0]), wide(&flat[1]), units).unwrap();
            assert_eq!(ours, rates);
            rates = ours;
        }
        let same = |ours: Option<f64>, theirs: &Json| match (ours, theirs.as_str()) {
            (None, None) => theirs.is_null(),
            (Some(ours), Some(text)) => ours.to_bits() == text.parse::<f64>().unwrap().to_bits(),
            _ => false,
        };
        let shown = advertised_rates(Some(&rates));
        let theirs = case["shown"].as_array().unwrap();
        assert_eq!(shown.len(), theirs.len(), "{case}");
        for ((name, rate), theirs) in shown.iter().zip(theirs) {
            assert!(
                theirs[0] == *name && same(Some(*rate), &theirs[1]),
                "{case}"
            );
        }
        let body = value(&serde_json::from_str(case["raw"].as_str().unwrap()).unwrap());
        let result = &case["result"];
        match parse_estimate(&body).and_then(|request| estimate(&request, &rates)) {
            Err(EstimateError::Invalid(message)) => {
                assert_eq!(result["invalid"], message, "{case}");
                seen[0] += 1;
            }
            Err(EstimateError::Unpriced(message)) => {
                assert_eq!(result["unpriced"], message, "{case}");
                seen[1] += 1;
            }
            Ok(quote) => {
                let theirs = result.as_array().unwrap_or_else(|| panic!("{case}"));
                let request = &quote.request;
                assert_eq!(theirs[0], serde_json::json!(["model", request.model]));
                let counts = [
                    ("input_tokens", request.input_tokens),
                    ("output_tokens", request.output_tokens),
                    ("cache_read_input_tokens", request.cache_read_input_tokens),
                    (
                        "cache_creation_input_tokens",
                        request.cache_creation_input_tokens,
                    ),
                ];
                for (ours, theirs) in counts.iter().zip(&theirs[1..5]) {
                    assert_eq!(theirs, &serde_json::json!(ours), "{case}");
                }
                assert_eq!(theirs.len(), 14);
                for ((name, amount), theirs) in quote.amounts().iter().zip(&theirs[5..]) {
                    assert!(
                        theirs[0] == *name && same(*amount, &theirs[1]),
                        "{name} {case}"
                    );
                }
                seen[2] += 1;
            }
        }
    });
    println!("invalid, unpriced, quoted: {seen:?}");
    assert!(seen.iter().all(|&count| count > 10_000));
}

#[test]
fn printable_characters() {
    replay("printable", 1, |line| {
        let theirs = line.as_str().unwrap().as_bytes();
        let all: Vec<char> = (0..=0x10ffff).filter_map(char::from_u32).collect();
        assert_eq!(all.len(), theirs.len());
        for (c, theirs) in all.into_iter().zip(theirs) {
            // The letter avoids the separate refusal of blank names.
            let body = Value::Object(vec![
                ("model".into(), Value::String(format!("a{c}"))),
                (
                    "input_tokens".into(),
                    Value::Number(Number::new("1").unwrap()),
                ),
                (
                    "output_tokens".into(),
                    Value::Number(Number::new("1").unwrap()),
                ),
            ]);
            assert_eq!(parse_estimate(&body).is_ok(), *theirs == b'1', "{c:?}");
        }
    });
}

// Evidence

#[test]
fn request_id_evidence() {
    let mut found = 0u64;
    let cases = replay("evidence", 100_000, |ops| {
        let evidence = Evidence::default();
        for op in ops.as_array().unwrap() {
            let text = |name: &str| op[name].as_str().unwrap();
            let check = |ours: Option<(&'static str, String)>| {
                let ours = serde_json::to_value(ours).unwrap();
                assert_eq!(op["result"], ours, "{op} in {ops}");
                u64::from(!ours.is_null())
            };
            match text("op") {
                "bind" => evidence.bind(
                    text("attempt"),
                    family(text("provider")),
                    operation(text("path")),
                ),
                "sent" => evidence.sent(),
                "observe" => {
                    let headers = op["headers"].as_array().unwrap().iter();
                    let secrets = op["secrets"].as_array().unwrap().iter();
                    let secrets: Vec<_> =
                        secrets.map(|s| Secret::new(s.as_str().unwrap())).collect();
                    let pair = |h| -> (&str, &str) {
                        let h: &Json = h;
                        (h[0].as_str().unwrap(), h[1].as_str().unwrap())
                    };
                    evidence.observe(text("url"), headers.map(pair), &secrets);
                }
                "match" => found += check(evidence.matching(text("attempt"))),
                "arm" => evidence.want_checkpoint(),
                "take" => {
                    let id = evidence.take_checkpoint();
                    if id.is_some() {
                        evidence.checkpoint_saved();
                    }
                    check(id);
                    assert_eq!(op["saved"], evidence.checkpointed(), "{ops}");
                }
                _ => {
                    let mut error = GatewayError::local(ErrorKind::Request, 400, "x");
                    error.status = op["status"].as_u64().map(|n| n as u16);
                    if op["upstream"] == true {
                        error.kind = ErrorKind::Provider;
                    }
                    if op["usage"] == true {
                        error.proof = Proof::Final(TokenUsage::default());
                    }
                    assert_eq!(
                        op["result"],
                        evidence.local_refusal(&error),
                        "{op} in {ops}"
                    );
                }
            }
        }
    });
    println!("{found} IDs matched in {cases} sequences");
    assert!(found > cases / 10);
}

#[test]
fn strategies_are_complete() {
    let names: HashMap<_, _> = Strategy::ALL.iter().map(|s| (s.name(), *s)).collect();
    assert_eq!(names.len(), 5);
    assert_eq!(Strategy::parse("random"), None);
}

// Rules that Python does not have or that need threads

fn small_pool(strategy: Strategy, cap: u64) -> Pool {
    let replica = Replica {
        weight: Some(1),
        max_parallel_requests: Some(cap),
        rpm: Some(1 << 40),
        tpm: Some(1 << 60),
        ..Replica::default()
    };
    let config = PoolConfig {
        strategy,
        cooldown_seconds: 0,
        allowed_fails: None,
        retry_on_429: false,
        replicas: vec![replica; 3],
    };
    let clock = Arc::new(SystemClock::default());
    Pool::new(&config, false, clock, Arc::new(SystemRandom::default())).unwrap()
}

/// Many threads never pass a cap, and dropped leases give every place back.
#[test]
fn concurrent_leases() {
    for strategy in Strategy::ALL {
        let pool = small_pool(strategy, 2);
        let busy: [AtomicU64; 3] = Default::default();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..5_000 {
                        let Ok(mut lease) = pool.acquire(Some(1), None, None) else {
                            continue;
                        };
                        let i = lease.index();
                        assert!(busy[i].fetch_add(1, Ordering::SeqCst) < 2);
                        lease.observe(0.01);
                        busy[i].fetch_sub(1, Ordering::SeqCst);
                        drop(lease);
                    }
                });
            }
        });
        let all: Vec<_> = (0..6).map(|_| pool.acquire(Some(1), None, None)).collect();
        assert!(all.iter().all(Result::is_ok), "{strategy:?}");
        let refused = pool.acquire(Some(1), None, None).err();
        assert_eq!(refused, Some(PoolRefusal::Busy));
    }
}

/// Values at the edge of 64 and 128 bits refuse or stay pending. None wraps.
#[test]
fn money_never_wraps() {
    let flat = |input, output, reserve| {
        TextPrice::Flat(TextRates {
            reserve_max_output: reserve,
            ..TextRates::flat(input, output)
        })
    };
    let mut call = call("/v1/chat/completions", "openai");
    call.prompt_tokens = u64::MAX;
    call.completion_tokens = u64::MAX;
    call.requested_output = Some(u64::MAX);
    // Here the prices must hold by themselves, without the check for impossible usage.
    call.bound.extent = Some(Extent {
        input: u64::MAX,
        images: Some(0),
        images_estimated: 0,
        choices: Some(1),
        surcharge: None,
        cache: None,
        most_input: u64::MAX,
        most_output: u64::MAX,
    });
    let usage = TokenUsage {
        prompt: u64::MAX,
        completion: u64::MAX,
        ..TokenUsage::default()
    };
    let outcome = Outcome {
        state: State::Complete,
        status: Some(200),
        proof: Proof::Final(usage),
    };
    let status = |price: TextPrice| price.estimate(&call).map_err(|e| e.status.unwrap());
    // The largest amounts that fit.
    let half = u128::from(u64::MAX) / 2;
    let exact = u128::from(u64::MAX) * half * 2;
    assert_eq!(status(flat(half, half, false)), Ok(Units(exact)));
    // No store keeps a charge above 2^53 exactly, so it waits for the operator.
    let most = (1u64 << 53) - 1;
    for (prompt, charge) in [
        (most, Charge::Exact(Units(u128::from(most)))),
        (most + 1, Charge::Pending),
    ] {
        let usage = TokenUsage {
            prompt,
            ..TokenUsage::default()
        };
        let outcome = Outcome {
            proof: Proof::Final(usage),
            ..outcome
        };
        assert_eq!(flat(1, 0, false).charge(&call, &outcome), charge);
    }
    assert_eq!(
        flat(half, half, false).charge(&call, &outcome),
        Charge::Pending
    );
    for price in [
        flat(u128::MAX, 0, false),
        flat(0, u128::MAX, false),
        flat(1 << 64, 1 << 64, false),
    ] {
        assert_eq!(status(price), Err(429));
        assert_eq!(price.charge(&call, &outcome), Charge::Pending);
    }
    assert_eq!(status(flat(0, 1, true)), Err(429));
    // More cached than sent, or more reasoning than output, is not a proof.
    let cached = TextPrice::OpenAiChat(CachedRates {
        normal: 3,
        read: 1,
        output: 1,
    });
    for (prompt, completion, cache_read, reasoning) in [
        (5, 5, Some(6), None),
        (5, 5, None, None),
        (5, 5, Some(5), Some(6)),
    ] {
        let proof = Proof::Final(TokenUsage {
            prompt,
            completion,
            cache_read,
            reasoning,
            cache_write: None,
            cache_write_long: None,
            ..TokenUsage::default()
        });
        let outcome = Outcome { proof, ..outcome };
        assert_eq!(cached.charge(&call, &outcome), Charge::Pending);
    }
}

/// Provider replies can repeat a key. The last one counts, as in json.loads.
#[test]
fn repeated_keys_in_replies() {
    let text = |text: &str| Value::String(text.into());
    let message = |role: &str| Value::Object(vec![("role".into(), text(role))]);
    let reply = |first: &str, second: &str| {
        let choice = Value::Object(vec![
            ("message".into(), message(first)),
            ("message".into(), message(second)),
        ]);
        Value::Object(vec![("choices".into(), Value::Array(vec![choice]))])
    };
    let none = BTreeSet::new();
    assert!(check_response_tools(&reply("user", "assistant"), &none).is_ok());
    assert!(check_response_tools(&reply("assistant", "user"), &none).is_err());
}

/// What is not measured, or not known to be free of other charges, never passes a budget.
#[test]
fn strict_prices_fail_closed() {
    let strict = TextPrice::Flat(TextRates {
        reserve_max_output: true,
        longest: Some(500),
        window: 200_000,
        ..TextRates::flat(1, 1000)
    });
    let mut call = call("/v1/chat/completions", "azure");
    let refused = |call: &Call| strict.estimate(call).unwrap_err().status;
    assert_eq!(refused(&call), Some(400));
    let extent = Extent {
        input: 1300,
        images: Some(0),
        images_estimated: 0,
        choices: Some(2),
        surcharge: None,
        cache: None,
        most_input: 1 << 24,
        most_output: 1 << 24,
    };
    call.bound.extent = Some(extent);
    assert_eq!(
        strict.estimate(&call).unwrap(),
        Units(1300 + 2 * 500 * 1000)
    );
    for wrong in [
        Surcharge::Search,
        Surcharge::Tool,
        Surcharge::Tier,
        Surcharge::Content,
        Surcharge::Option,
    ] {
        call.bound.extent = Some(Extent {
            surcharge: Some(wrong),
            ..extent
        });
        assert_eq!(refused(&call), Some(400), "{wrong:?}");
    }
    for unknown in [
        Extent {
            images: None,
            ..extent
        },
        Extent {
            choices: None,
            ..extent
        },
    ] {
        call.bound.extent = Some(unknown);
        assert_eq!(refused(&call), Some(400));
    }
    // Above the hold, but within what the model can do: the bill counts, and the log says so.
    call.bound.extent = Some(extent);
    let (hold, reported) = (strict.estimate(&call).unwrap(), |prompt, completion| {
        Outcome {
            state: State::Complete,
            status: Some(200),
            proof: Proof::Final(TokenUsage {
                prompt,
                completion,
                ..TokenUsage::default()
            }),
        }
    });
    let real = reported(200_000, 1000);
    assert_eq!(strict.charge(&call, &real), Charge::Exact(Units(1_200_000)));
    let remark = strict.remark(&call, hold, &real, strict.charge(&call, &real));
    assert!(remark.unwrap().contains("It is charged as 1200000"));
    for impossible in [reported(200_001, 5), reported(5, 1001)] {
        assert_eq!(strict.charge(&call, &impossible), Charge::Pending);
        let remark = strict.remark(&call, hold, &impossible, Charge::Pending);
        assert!(remark.unwrap().starts_with("stays pending"));
    }
}

/// Published prices of three models, in units of a millionth of a cent for each token where the
/// input price is whole. The sums are worked out by hand from the providers' price lists.
#[test]
fn cached_tokens_cost_what_the_provider_bills() {
    let thousandths = |input: u128, read: u128, short: u128, long: u128, output: u128| ExactRates {
        scale: 1000,
        input: input * 1000,
        read: input * read,
        write_short: input * short,
        write_long: input * long,
        output: output * 1000,
    };
    let sonnet = TextRates {
        tokens: thousandths(2, 50, 1250, 2000, 10),
        ..TextRates::flat(2, 10)
    };
    let mut call = call("/v1/messages", "anthropic");
    let extent = Extent {
        input: 1000,
        images: Some(0),
        images_estimated: 0,
        choices: Some(1),
        surcharge: None,
        cache: Some(CacheLife::Long),
        most_input: 1 << 24,
        most_output: 1 << 24,
    };
    call.bound.extent = Some(extent);
    let usage = |prompt, read, write, long| TokenUsage {
        prompt,
        completion: 100,
        cache_read: read,
        cache_write: write,
        cache_write_long: long,
        reasoning: None,
        searches: None,
    };
    let charge = |rates: TextRates, call: &Call, usage| {
        let proof = Proof::Final(usage);
        let outcome = Outcome {
            state: State::Complete,
            status: Some(200),
            proof,
        };
        match TextPrice::Flat(rates).charge(call, &outcome) {
            Charge::Exact(Units(amount)) => amount,
            Charge::Pending => panic!("pending"),
        }
    };
    // 700 plain at 2, 1000 read at 0.1, 200 written at 2.5 and 100 at 4, 100 output at 10.
    let full = usage(2000, Some(1000), Some(300), Some(100));
    assert_eq!(charge(sonnet, &call, full), 1400 + 100 + 500 + 400 + 1000);
    // One token read costs a tenth. The sum is rounded up once.
    assert_eq!(
        charge(sonnet, &call, usage(11, Some(11), Some(0), Some(0))),
        2 + 1000
    );
    // Written for an unknown time: the longest that was asked for.
    assert_eq!(
        charge(sonnet, &call, usage(100, Some(0), Some(100), None)),
        400 + 1000
    );
    call.bound.extent = Some(Extent {
        cache: Some(CacheLife::Short),
        ..extent
    });
    assert_eq!(
        charge(sonnet, &call, usage(100, Some(0), Some(100), None)),
        250 + 1000
    );
    // Parts that don't add up earn no lower price.
    for wrong in [
        usage(100, Some(101), Some(0), Some(0)),
        usage(100, Some(60), Some(60), Some(0)),
    ] {
        assert_eq!(charge(sonnet, &call, wrong), 250 + 1000);
    }
    // This one shows writes for an hour, although the request asked for five minutes.
    let wrong = usage(100, Some(0), Some(10), Some(11));
    assert_eq!(charge(sonnet, &call, wrong), 400 + 1000);
    // No mark in the request, and no word about a cache: the plain price.
    call.bound.extent = Some(Extent {
        cache: None,
        ..extent
    });
    assert_eq!(
        charge(sonnet, &call, usage(100, None, None, None)),
        200 + 1000
    );

    // At OpenAI the 272,001st token changes the price of all of them.
    let sol = TextRates {
        long_prompt: Some((272_000, thousandths(4, 50, 1250, 2500, 15))),
        tokens: thousandths(2, 50, 1250, 2500, 10),
        writes_unasked: true,
        ..TextRates::flat(2, 10)
    };
    let plain = |prompt| usage(prompt, Some(0), Some(0), Some(0));
    assert_eq!(charge(sol, &call, plain(272_000)), 544_000 + 1000);
    assert_eq!(charge(sol, &call, plain(272_001)), 1_088_004 + 1500);
    // It writes unasked, so a reply that says nothing about writes may have made some.
    assert_eq!(
        charge(sol, &call, usage(1000, Some(0), None, None)),
        2500 + 1000
    );
}

/// Whatever the provider reports within the hold's own bounds, it never costs more than the hold.
#[test]
fn a_strict_hold_covers_every_split_of_the_input() {
    let random = SplitMix(AtomicU64::new(7));
    let next = |most: u64| random.next_u64() % (most + 1);
    let mut above = 0;
    for _ in 0..200_000 {
        let input = u128::from(next(20)) + 1;
        let long_input = input * u128::from(next(4) + 1);
        let ratios = [25, 50, 100, 250, 500, 1000];
        let read = ratios[next(5) as usize];
        let class = |input: u128, output: u128| ExactRates {
            scale: 1000,
            input: input * 1000,
            read: input * read,
            write_short: input * 1250,
            write_long: input * 2500,
            output: output * 1000,
        };
        let limit = next(3000);
        let rates = TextRates {
            tokens: class(input, input * 5),
            long_prompt: (next(1) == 0).then_some((limit, class(long_input, long_input * 5))),
            writes_unasked: next(1) == 0,
            reserve_max_output: true,
            longest: Some(1000),
            window: 1 << 21,
        };
        let price = TextPrice::Flat(rates);
        let mut call = call("/v1/responses", "openai");
        let cache = [None, Some(CacheLife::Short), Some(CacheLife::Long)][next(2) as usize];
        let bound = next(4000);
        call.requested_output = Some(next(999) + 1);
        call.bound.extent = Some(Extent {
            input: bound,
            images: Some(0),
            images_estimated: 0,
            choices: Some(1),
            surcharge: None,
            cache,
            most_input: 1 << 24,
            most_output: 1 << 24,
        });
        let hold = price.estimate(&call).unwrap();
        let prompt = next(bound);
        let read = next(prompt);
        // A provider writes only for as long as somebody asked.
        let life = cache.max(rates.writes_unasked.then_some(CacheLife::Short));
        let written = if life.is_some() {
            next(prompt - read)
        } else {
            0
        };
        let long = if life == Some(CacheLife::Long) {
            next(written)
        } else {
            0
        };
        let usage = TokenUsage {
            prompt,
            completion: next(call.requested_output.unwrap()),
            cache_read: Some(read).filter(|_| next(9) > 0),
            cache_write: Some(written).filter(|_| next(9) > 0),
            cache_write_long: Some(long).filter(|_| next(3) > 0),
            reasoning: None,
            searches: None,
        };
        let outcome = Outcome {
            state: State::Complete,
            status: Some(200),
            proof: Proof::Final(usage),
        };
        let Charge::Exact(charge) = price.charge(&call, &outcome) else {
            panic!("pending: {usage:?}")
        };
        assert!(charge <= hold, "{charge} above {hold}: {usage:?} {rates:?}");
        above += u64::from(rates.long_prompt.is_some_and(|(limit, _)| prompt > limit));
    }
    assert!(above > 1000);
}

/// The bill of a call is known, and the provider reports it in full or with counts missing. The
/// charge is never below the bill. Two things can't be known and are left out: a write that neither
/// the request nor the report shows, and a longer time than was asked for if the report has no time.
#[test]
fn no_report_makes_the_charge_lower_than_the_bill() {
    let random = SplitMix(AtomicU64::new(11));
    let next = |most: u64| random.next_u64() % (most + 1);
    let (mut unasked, mut long_prompts, mut exact) = (0, 0, 0);
    for _ in 0..200_000 {
        let input = u128::from(next(20)) + 1;
        let read = [25, 50, 100, 250, 500, 1000][next(5) as usize];
        let class = |times: u128| ExactRates {
            scale: 1000,
            input: input * times * 1000,
            read: input * times * read,
            write_short: input * times * 1250,
            write_long: input * times * 2500,
            output: input * times * 5000,
        };
        let limit = next(3000);
        let long_prompt = (next(1) == 0).then_some((limit, class(u128::from(next(4)) + 1)));
        let rates = TextRates {
            tokens: class(1),
            long_prompt,
            writes_unasked: next(1) == 0,
            reserve_max_output: true,
            ..TextRates::flat(input, input * 5)
        };
        let mut call = call("/v1/responses", "openai");
        let cache = [None, Some(CacheLife::Short), Some(CacheLife::Long)][next(2) as usize];
        call.requested_output = Some(1000);
        call.bound.extent = Some(Extent {
            input: 4000,
            images: Some(0),
            images_estimated: 0,
            choices: Some(1),
            surcharge: None,
            cache,
            most_input: 1 << 24,
            most_output: 1 << 24,
        });
        let prompt = next(4000);
        let read = next(prompt);
        let written = next(prompt - read);
        let long = next(written);
        let completion = next(1000);
        let life = cache.max(rates.writes_unasked.then_some(CacheLife::Short));
        let told = |known: bool| known || next(3) > 0;
        let usage = TokenUsage {
            prompt,
            completion,
            cache_read: Some(read).filter(|_| told(false)),
            cache_write: Some(written).filter(|_| {
                told(written > 0 && life.is_none() || long > 0 && life != Some(CacheLife::Long))
            }),
            cache_write_long: Some(long)
                .filter(|_| told(long > 0 && life == Some(CacheLife::Short))),
            ..TokenUsage::default()
        };
        let p = match rates.long_prompt {
            Some((limit, long)) if prompt > limit => long,
            _ => rates.tokens,
        };
        let bill = u128::from(prompt - read - written) * p.input
            + u128::from(read) * p.read
            + u128::from(written - long) * p.write_short
            + u128::from(long) * p.write_long
            + u128::from(completion) * p.output;
        let outcome = Outcome {
            state: State::Complete,
            status: Some(200),
            proof: Proof::Final(usage),
        };
        let Charge::Exact(charge) = TextPrice::Flat(rates).charge(&call, &outcome) else {
            panic!("pending: {usage:?}")
        };
        assert!(
            charge.0 * 1000 >= bill,
            "{charge} for {bill}: {usage:?} {rates:?}"
        );
        let full = [usage.cache_read, usage.cache_write, usage.cache_write_long];
        if full.iter().all(Option::is_some) {
            assert_eq!(charge.0, bill.div_ceil(1000), "{usage:?}");
            exact += 1;
        }
        unasked += u64::from(written > 0 && life.is_none());
        long_prompts += u64::from(p != rates.tokens);
    }
    assert!(unasked > 1000 && long_prompts > 1000 && exact > 1000);
}
