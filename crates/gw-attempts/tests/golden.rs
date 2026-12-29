//! Replays the recorded cases through the whole runner, with a ledger behind it: provider
//! requests, replies, outcomes, holds and charges.
//!
//! `job` stands in for the small part of the application that these cases need. Cases about keys,
//! routes and policies are counted as skipped. The tests of gw-server replay those.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use bytes::Bytes;
use gw_attempts::*;
use gw_golden::case::{Accounting, End, header};
use gw_golden::{Case, Observed, Options, Reply, Response, Exceptions, load_all, replay};
use gw_policy_rules::{PoolConfig, Replica, Strategy, SystemClock as PoolClock, SystemRandom};
use gw_types::*;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::{Model, caps};
use support::{Act, Hooks, Last, Provider, Writer};

const PAIRS: [&str; 15] = [
    "openai/chat/*",
    "openai_compatible/chat/*",
    "groq/chat/*",
    "mistral/chat/*",
    "azure/chat/*",
    "anthropic/chat/*",
    "bedrock/chat/*",
    "gemini/chat/*",
    "anthropic/messages/*",
    "anthropic_compatible/messages/*",
    "openai/responses/*",
    "openai_compatible_responses/responses/*",
    "openai/compact/*",
    "openai/embeddings/*",
    "cohere/rerank/*",
];

/// Groups whose point is the application, its policy or a request that no send follows.
const ELSEWHERE: [&str; 9] = [
    "money",
    "auth",
    "checked",
    "checked-stream",
    "limits",
    "settings",
    "tool-rules",
    "header",
    "body",
];

struct ChatShape(gw_prov_openai::HideUsage);
struct Hide(Box<dyn StreamStage>, gw_prov_openai::HideUsage);
impl Shape for ChatShape {
    fn stream(&self, inner: Box<dyn StreamStage>) -> Box<dyn StreamStage> {
        Box::new(Hide(inner, self.0))
    }
}
impl Hide {
    fn hidden<T>(
        &mut self,
        out: &mut Vec<u8>,
        run: impl FnOnce(&mut dyn StreamStage, &mut Vec<u8>) -> T,
    ) -> T {
        let mut all = Vec::new();
        let result = run(&mut *self.0, &mut all);
        out.extend_from_slice(&self.1.apply(&all));
        result
    }
}
impl StreamStage for Hide {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        self.hidden(out, |inner, all| inner.feed(chunk, all))
    }
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        self.hidden(out, |inner, all| inner.finish(all))
    }
    fn failure(&mut self, error: &GatewayError, out: &mut Vec<u8>) {
        self.hidden(out, |inner, all| inner.failure(error, all));
    }
}

fn operation(name: &str) -> Operation {
    match name {
        "chat" => Operation::Chat,
        "messages" => Operation::Messages,
        "responses" => Operation::Responses,
        "compact" => Operation::Compact,
        "embeddings" => Operation::Embeddings,
        "rerank" => Operation::Rerank,
        other => panic!("{other}"),
    }
}

fn setting<'a>(case: &'a Case, name: &str) -> Option<&'a str> {
    case.env.iter().find(|(n, _)| n == name).map(|(_, v)| &**v)
}

fn target(case: &Case, route: &str, key: Option<&str>) -> Target {
    let (family, model) = route.split_once('/').unwrap();
    let family: &'static str = family.to_owned().leak();
    let name = format!("{}_API_KEY", family.to_uppercase());
    let mut key = key.or_else(|| setting(case, &name)).unwrap_or("golden-key").to_owned();
    let mut model = model.to_owned();
    let destination = match family {
        "azure" => {
            let mut resource =
                setting(case, "AZURE_OPENAI_RESOURCE").unwrap_or_default().to_owned();
            if let Some((own, rest)) = model.clone().split_once('/') {
                let name = own.to_uppercase().replace('-', "_");
                key = setting(case, &format!("AZURE_API_KEY_{name}")).unwrap().to_owned();
                (resource, model) = (own.to_owned(), rest.to_owned());
            }
            Destination::Azure { resource, api_version: None }
        }
        "bedrock" => {
            Destination::Bedrock { region: setting(case, "BEDROCK_REGION").unwrap().to_owned() }
        }
        other if other.contains("_compatible") => {
            let named = |(name, _): &&(String, String)| {
                name.contains("COMPATIBLE") && name.contains("HOST")
            };
            let host = case.env.iter().find(named).map(|(_, host)| host.clone());
            Destination::Customer { host: host.unwrap_or_else(|| "golden.example".into()) }
        }
        _ => Destination::Fixed,
    };
    if family.contains("_compatible")
        && let Some((_, v)) =
            case.env.iter().find(|(n, _)| n.contains("COMPATIBLE") && n.contains("KEY"))
    {
        v.clone_into(&mut key);
    }
    Target {
        family: Family(family),
        model,
        key: Secret::new(&key),
        destination,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

fn route(case: &Case, alias: &str) -> Route {
    let models: serde_json::Value =
        serde_json::from_str(setting(case, "FORGEBENCH_GATEWAY_MODELS").unwrap()).unwrap();
    match &models[alias] {
        serde_json::Value::String(route) => Route::Direct(Arc::new(target(case, route, None))),
        serde_json::Value::Array(all) => {
            let mut all = all.iter().map(|r| target(case, r.as_str().unwrap(), None));
            let mut first = all.next().unwrap();
            first.replicas = all.collect();
            Route::Direct(Arc::new(first))
        }
        pool => {
            let model = pool["model"].as_str().unwrap();
            let deployments = pool["deployments"].as_array().unwrap();
            let targets: Vec<_> = deployments
                .iter()
                .map(|d| target(case, model, setting(case, d["key_env"].as_str().unwrap())))
                .collect();
            let replica = Replica {
                weight: Some(1),
                max_parallel_requests: None,
                rpm: None,
                tpm: None,
                max_input_tokens: None,
                order: None,
                routing_tag: None,
            };
            let config = PoolConfig {
                strategy: Strategy::parse(pool["strategy"].as_str().unwrap()).unwrap(),
                cooldown_seconds: 30,
                allowed_fails: None,
                retry_on_429: pool["retry_on_429"].as_bool().unwrap_or(false),
                replicas: vec![replica; targets.len()],
            };
            let clock: Arc<dyn Clock> = Arc::new(PoolClock::default());
            let random: Arc<dyn gw_policy_rules::RandomSource> = Arc::new(SystemRandom::default());
            let group = config.bind(&clock, &random).unwrap().remove(0);
            Route::Pool { targets: targets.into(), group: Arc::new(group) }
        }
    }
}

fn acts(replies: &[Reply]) -> Vec<Act> {
    let act = |reply: &Reply| match reply {
        Reply::Fail(kind) => Act::Fail(kind.clone()),
        Reply::Answer { status, headers, chunks, end } => Act::Answer {
            status: *status,
            headers: headers.clone(),
            chunks: chunks.iter().map(|c| Bytes::from(c.clone())).collect(),
            last: match end {
                End::Clean => Last::Clean,
                End::Cut => Last::Cut,
                End::Idle => Last::Idle,
            },
        },
    };
    replies.iter().map(act).collect()
}

fn golden_call(call: &Call) -> gw_golden::Call {
    let unit = |kind| match kind {
        UnitKind::Tokens => "tokens",
        UnitKind::Images => "images",
        UnitKind::AudioSeconds => "audio_seconds",
        UnitKind::Characters => "characters",
        UnitKind::Pages => "pages",
    };
    let op = format!("{:?}", call.op).to_lowercase();
    gw_golden::Call {
        op,
        alias: call.alias.to_string(),
        family: call.family.to_string(),
        upstream_model: call.upstream_model.to_string(),
        stream: call.stream,
        tokens: call.units.is_none().then_some(gw_golden::TokenCall {
            prompt_tokens: call.prompt_tokens,
            completion_tokens: call.completion_tokens,
            bound_text: call.bound.text,
            unbounded: call.bound.unbounded,
            has_media: call.bound.has_media,
            cache_writes: call.bound.cache_writes,
            requested_output: call.requested_output,
        }),
        units: call.units.map(|(kind, n)| (unit(kind).into(), n.to_string())),
    }
}

fn golden_outcome(outcome: &Outcome) -> gw_golden::Outcome {
    gw_golden::Outcome {
        state: format!("{:?}", outcome.state).to_lowercase(),
        status: outcome.status,
        proof: match outcome.proof {
            Proof::Unsent => gw_golden::Proof::Unsent,
            Proof::Unknown => gw_golden::Proof::Unknown,
            Proof::Final(u) | Proof::Estimated(u) => {
                gw_golden::Proof::Final { prompt: u.prompt, completion: u.completion }
            }
            Proof::FinalUnits(n) => gw_golden::Proof::FinalUnits(n.to_string()),
            Proof::LocalReplay { delivered } => gw_golden::Proof::LocalReplay { delivered },
        },
    }
}

type Seen = Arc<Mutex<Vec<(Call, Outcome)>>>;

async fn run(case: &Case, replies: &[Reply]) -> Result<Observed, String> {
    let provider = Provider::new(acts(replies), Hooks::default());
    let ledger = Model::new(case.now, Hooks::default());
    let mut text =
        JsonText::client(Bytes::from(case.request.body.clone())).map_err(|e| e.to_string())?;
    if case.operation() == "chat"
        && ["source", "trace_id"].iter().any(|name| text.member(name).is_some())
    {
        // The application removes the correlation fields.
        let mut body = text.value();
        let _ = (body.remove("source"), body.remove("trace_id"));
        text = JsonText::client(py_dumps(&body, PyStyle::CompactUnicode).unwrap().into()).unwrap();
    }
    let alias = text.member_value("model").and_then(|m| m.as_str().map(str::to_owned));
    let alias = alias.ok_or("no model")?;
    let route = route(case, &alias);
    let first = match &route {
        Route::Direct(target) => target.as_ref().clone(),
        Route::Pool { targets, .. } => targets[0].clone(),
    };
    let op = operation(case.operation());
    let mut parts = support::parts(&provider);
    if case.accounting == Accounting::Policy {
        parts.budget = Some(Budget {
            store: Arc::new(ledger.clone()),
            buffered: None,
            caps: [("client-a".to_owned(), caps("client-a", 1_000_000_000_000_000))].into(),
            price: support::prices(&[(first.family.0, &first.model)]),
            unsettled: Unsettled::Withhold,
            early_notes: false,
        });
    }
    let seen: Seen = Arc::default();
    let record = seen.clone();
    let mut settings = support::settings();
    settings.on_settled = Some(Arc::new(move |call, outcome, _| {
        record.lock().unwrap().push((call.clone(), *outcome));
    }));
    settings.max_attempts =
        setting(case, "FORGEBENCH_GATEWAY_MAX_ATTEMPTS").map_or(1, |n| n.parse().unwrap());
    settings.stream_idle = Some(Duration::from_secs(1));
    let rule = |name: &str| case.policy.as_ref().and_then(|p| p.get(name));
    if matches!(rule("response_cost_header"), Some(gw_golden::json::Value::Bool(true))) {
        let units = rule("cost_estimate_units_per_usd").and_then(|v| v.as_int());
        settings.cost_header = units.map(|n| u64::try_from(n).unwrap());
    }
    let attempts = Attempts::new(settings, parts);
    let headers: Vec<(String, Bytes)> =
        case.request.headers.iter().map(|(n, v)| (n.clone(), v.clone().into())).collect();
    let stream = text.member_value("stream") == Some(true.into());
    let shape: Arc<dyn Shape> = if op == Operation::Chat {
        Arc::new(ChatShape(gw_prov_openai::HideUsage::new(&text)))
    } else {
        Arc::new(Plain)
    };
    let dialect = if op == Operation::Messages { Dialect::Anthropic } else { Dialect::OpenAi };
    let ids: &[&str] = match op {
        Operation::Messages => &["x-request-id", "request-id"],
        _ => &["x-request-id"],
    };
    let kept = |n: &str| n == "anthropic-version" || n == "anthropic-beta";
    let job = Job {
        caller: support::caller("client-a"),
        request: ApiRequest {
            op,
            alias: alias.into(),
            stream,
            text,
            upload: None,
            headers: case.request.headers.iter().filter(|(n, _)| kept(n)).cloned().collect(),
        },
        route,
        dialect,
        hints: ClientHints::read(&headers, stream),
        shape,
        idempotency: None,
        cache: None,
        full_input: None,
        headers: ids.iter().map(|n| ((*n).to_owned(), "0".repeat(32))).collect(),
    };
    let mut writer = Writer::new(Hooks::default());
    let got = writer.got.clone();
    let served = attempts.serve(job, &mut writer).await;
    support::settled(&attempts, &provider, None).await;
    let got = got.lock().unwrap().clone();
    assert!(got.whole || !served.delivered);
    let sent = provider.seen().into_iter().map(|mut r| {
        if !r.headers.iter().any(|(n, _)| n == "accept") {
            r.headers.push(("accept".into(), "*/*".into())); // The client's default.
        }
        let (url, headers) = (r.url, r.headers);
        gw_golden::Sent { method: "POST".into(), url, headers, body: r.body.to_vec() }
    });
    let mut headers = got.headers.clone();
    if op == Operation::Compact && got.status >= Some(400) {
        // Added by the server, once. Python adds it even if the reply already has one.
        headers.retain(|(name, _)| name != "x-should-retry");
        headers.push(("x-should-retry".into(), "false".into()));
    }
    let response =
        Response { status: got.status.unwrap_or(0), headers, body: got.body(), clean: got.whole };
    let rows = ledger.rows();
    let seen = seen.lock().unwrap().clone();
    let attempts = seen.iter().enumerate().map(|(i, (call, outcome))| {
        let row = rows.get(i);
        gw_golden::Attempt {
            call: golden_call(call),
            held: row.map(|(held, _)| *held),
            outcome: Some(golden_outcome(outcome)),
            charged: row.and_then(|(_, actual)| *actual),
        }
    });
    let attempts: Vec<_> = attempts.collect();
    Ok(Observed {
        provider: Some(sent.collect()),
        response: Some(response),
        attempts: Some(if case.accounting == Accounting::None { Vec::new() } else { attempts }),
    })
}

#[test]
fn recorded_cases_settle_alike() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden");
    let only = std::env::var("CASES").ok();
    let mut cases = Vec::new();
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    for pair in PAIRS {
        for case in load_all(&root.join("corpus"), only.as_deref().unwrap_or(pair)).unwrap() {
            let group = case.id.split('/').nth(2).unwrap_or_default().to_owned();
            let priced = header(&case.response.headers, "x-ratelimit-limit-requests").is_none();
            let sent = !case.provider.is_empty();
            if ELSEWHERE.contains(&&*group) || !priced || !sent {
                *skipped.entry(if sent { group } else { "never sent".into() }).or_default() += 1;
            } else {
                cases.push(case);
            }
        }
        if only.is_some() {
            break;
        }
    }
    println!("skipped: {skipped:?}");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    let mut subject = |case: &Case, replies: &[Reply]| runtime.block_on(run(case, replies));
    let exceptions = Exceptions::load(&root.join("exceptions.toml")).unwrap_or_default();
    // Some translators read the real clock for `created`.
    let now = i64::try_from(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
    )
    .unwrap();
    let options = Options { random_splits: 3, clock: Some(now..=now + 3600) };
    let report = replay(&cases, &mut subject, &exceptions, &options);
    println!("{}", report.text(4));
    let known: Vec<&str> =
        include_str!("known.txt").lines().filter(|l| !l.starts_with('#')).collect();
    let mut new: Vec<_> = report.findings.iter().map(|f| f.case.clone()).collect();
    new.dedup();
    new.retain(|id| !known.contains(&&**id));
    // A connection that never opened is free. exceptions.toml names the generated cases of that,
    // not the collected ones.
    let mut ruled = 0;
    new.retain(|id| {
        let case = cases.iter().find(|case| case.id == *id).unwrap();
        let unopened = |r: &Reply| matches!(r, Reply::Fail(kind) if kind.starts_with("connect"));
        let free = case.replies().iter().all(unopened)
            && report.findings.iter().filter(|f| f.case == *id).all(|f| {
                let (part, actual) = (&*f.difference.part, &*f.difference.actual);
                (part.ends_with("outcome.proof") && actual == "unsent")
                    || (part.ends_with("charged") && actual == "0")
            });
        ruled += usize::from(free);
        !free
    });
    println!("{ruled} more by the rule on connections");
    for finding in &report.findings {
        let part = &finding.difference.part;
        if ["charged", "held", "outcome.proof", "attempts", "provider.count"]
            .iter()
            .any(|money| part.starts_with(money))
        {
            println!("MONEY {} {:?}", finding.case, finding.difference);
        }
    }
    assert!(new.is_empty(), "{} new: {new:?}", new.len());
}
