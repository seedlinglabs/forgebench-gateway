//! Replays the recorded cases of this crate's pairs.
//!
//! The subject is a small stand-in for the pipeline: it does the steps before and after the
//! translator that these cases show, and nothing about keys, budgets, pools or replay. Cases
//! about those are listed as skipped, with the reason.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use bytes::Bytes;
use common::drive;
use gw_golden::case::{Accounting, End};
use gw_golden::replay::Finding;
use gw_golden::{
    Attempt, Call as GoldenCall, Case, Exceptions, Observed, Options, Outcome as GoldenOutcome,
    Proof as GoldenProof, Reply, Response, Sent, TokenCall, load_all, replay,
};
use gw_http_client::provider_error;
use gw_prov_messages as p16;
use gw_types::{
    ApiRequest, Destination, Dialect, ErrorKind, Family, GatewayError, JsonText, Operation,
    Outcome, Proof, Registry, ReplyHead, Secret, State, StreamStage, Target, Value, render,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

type Headers = Vec<(String, String)>;

/// Counters whose sum passes 64 bits are no proof in `gw-wire`, so the hold stays pending where
/// Python charges.
const HUGE: &str = "anthropic/messages/reply/usage-huge-count";

/// Python drops the good events that share a read with a bad one, and then answers 502. Cut into
/// events, the same bytes give what this crate always gives: the good ones, then the error. The
/// hold stays pending either way. The corpus marks the first. The others were collected without a
/// content type, so the recorder didn't try other cuts. With one it marks them all.
const ARRIVAL: [&str; 6] = [
    "anthropic_compatible/messages/stream/bad-utf8",
    "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.3",
    "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.4",
    "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.5",
    "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.6",
    "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.7",
];

/// A difference that stays. It covers only the parts named here, never the call or the money.
fn known(finding: &Finding) -> bool {
    let part = &*finding.difference.part;
    match &*finding.case {
        HUGE => part == "outcome.proof",
        case if ARRIVAL.contains(&case) => {
            part.starts_with("response.") || part == "outcome.status"
        }
        _ => false,
    }
}

/// The recorder had no reply for the last call that Python made, so what it recorded after that
/// is the recorder's own failure. Everything before it is compared.
fn unscripted(case: &Case) -> bool {
    case.response.status == 500 && case.response.body == b"Internal Server Error"
}

/// Groups that test other packages.
fn skip(case: &Case) -> Option<&'static str> {
    let group = case.id.split('/').nth(2).unwrap_or_default();
    let name = case.id.rsplit('/').next().unwrap_or_default();
    let status = case.response.status;
    let text = String::from_utf8_lossy(&case.response.body);
    let failed = case.provider.iter().any(|exchange| match &exchange.reply {
        Reply::Fail(_) => true,
        Reply::Answer { status, chunks, end, .. } => {
            let early = *end != End::Clean && chunks.iter().all(Vec::is_empty);
            early || (*end != End::Clean && case_buffered(case)) || *status == 302
        }
    });
    if matches!(group, "limits" | "pool" | "settings" | "retry") {
        return Some("limits, pools, routes and retries");
    }
    let unpriced =
        ["unavailable with a budget", "A budget covers", "Set an output limit in the request"];
    if status == 429 && text.contains("Gateway") || unpriced.iter().any(|t| text.contains(t)) {
        return Some("budget");
    }
    if [401, 404, 405].contains(&status) && case.provider.is_empty() {
        return Some("keys and routes");
    }
    if text.contains("Operation is not permitted") || text.contains("Expected a model") {
        return Some("keys and routes");
    }
    if text.contains("configured by the gateway") {
        return Some("operator fields");
    }
    if group == "header" && name.starts_with("idempotency") && case.provider.len() == 1 {
        return Some("replay");
    }
    if failed || name == "cut-first-byte" {
        return Some("provider client: no usable answer");
    }
    None
}

fn case_buffered(case: &Case) -> bool {
    !String::from_utf8_lossy(&case.request.body).contains("\"stream\":true")
}

fn family(name: &str) -> Family {
    if name == "anthropic" { Family("anthropic") } else { Family("anthropic_compatible") }
}

struct Setup {
    registry: Registry,
    op: Operation,
    target: Target,
    allowed: Option<BTreeSet<String>>,
}

fn setup(case: &Case) -> Setup {
    let env: BTreeMap<_, _> = case.env.iter().cloned().collect();
    let models: serde_json::Value =
        serde_json::from_str(&env["FORGEBENCH_GATEWAY_MODELS"]).unwrap();
    let route = &models["public-alias"];
    let (name, model) = route.as_str().expect("one target").split_once('/').unwrap();
    let key = env.iter().find(|(n, _)| n.starts_with("ANTHROPIC") && n.ends_with("_API_KEY"));
    let destination = match env.get("ANTHROPIC_COMPATIBLE_HOST") {
        Some(host) => Destination::Customer { host: host.clone() },
        None => Destination::Fixed,
    };
    let mut registry = Registry::new();
    assert!(p16::register(&mut registry));
    let policy = case.policy.as_ref().and_then(|p| p.get("tool_allowlists"));
    let checked = case.policy.as_ref().is_some_and(|p| p.get("checked_messages").is_some());
    let names = policy.filter(|_| checked).and_then(|p| p.get("public-alias"));
    let allowed = names.and_then(|names| names.as_array()).map(|names| {
        names.iter().filter_map(|name| name.as_str().map(ToOwned::to_owned)).collect()
    });
    let path = case.request.path.split('?').next().unwrap();
    Setup {
        registry,
        op: if path.ends_with("count_tokens") {
            Operation::CountTokens
        } else {
            Operation::Messages
        },
        target: Target {
            family: family(name),
            model: model.into(),
            key: Secret::new(key.unwrap().1),
            destination,
            timeout: Duration::from_secs(300),
            replicas: Vec::new(),
        },
        allowed,
    }
}

fn refusal(error: &GatewayError) -> Response {
    let rendered = render(error, Dialect::Anthropic);
    let mut headers = vec![
        ("content-type".to_owned(), "application/json".to_owned()),
        ("x-request-id".to_owned(), "0".repeat(32)),
        ("request-id".to_owned(), "0".repeat(32)),
    ];
    headers.extend(rendered.headers.into_iter().map(|(n, v)| (n.to_owned(), v)));
    Response { status: rendered.status, headers, body: rendered.body.to_vec(), clean: true }
}

fn golden_outcome(outcome: Outcome) -> GoldenOutcome {
    let state = match outcome.state {
        State::Complete => "complete",
        State::Failed => "failed",
        State::Interrupted => "interrupted",
        State::Incomplete => "incomplete",
    };
    let proof = match outcome.proof {
        Proof::Unsent => GoldenProof::Unsent,
        Proof::Final(usage) => {
            GoldenProof::Final { prompt: usage.prompt, completion: usage.completion }
        }
        _ => GoldenProof::Unknown,
    };
    GoldenOutcome { state: state.into(), status: outcome.status, proof }
}

fn run(case: &Case, replies: &[Reply]) -> Result<Observed, String> {
    let Setup { registry, op, target, allowed } = setup(case);
    let (_, query) = case.request.path.split_once('?').unwrap_or_default();
    let headers = &case.request.headers;
    let metered = case.accounting != Accounting::None;
    let nothing = |error: &GatewayError| Observed {
        provider: Some(Vec::new()),
        response: Some(refusal(error)),
        attempts: metered.then(Vec::new),
    };
    let Ok(text) = JsonText::client(Bytes::from(case.request.body.clone())) else {
        return Ok(nothing(&GatewayError::request("Expected JSON")));
    };
    let mut offered = None;
    if let Some(allowed) = &allowed {
        let plain = p16::require_plain_messages("checked Messages", headers, !query.is_empty());
        match plain.and_then(|()| p16::request_tools(&text, allowed)) {
            Ok(names) => offered = Some(names),
            Err(error) => return Ok(nothing(&error)),
        }
    }
    if target.family.0 == "anthropic_compatible"
        && let Err(error) = p16::require_customer_messages(headers, !query.is_empty())
    {
        return Ok(nothing(&error));
    }
    let stream = text.member_value("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let translator = registry.get(target.family, op).ok_or("no translator")?;
    let request = ApiRequest {
        op,
        alias: "public-alias".into(),
        stream,
        text: text.clone(),
        upload: None,
        headers: headers.iter().filter(|(n, _)| n.starts_with("anthropic-")).cloned().collect(),
    };
    let prepared = match translator.prepare(&request, &target) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(nothing(&error)),
    };

    let call = &prepared.call;
    let mut sent = Vec::new();
    let mut send = |body: Vec<u8>| {
        let mut headers: Headers =
            prepared.out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
        headers.push(("x-api-key".into(), target.key.expose().into()));
        headers.push(("accept".into(), "*/*".into()));
        sent.push(Sent { method: "POST".into(), url: prepared.out.url.clone(), headers, body });
    };
    let first = prepared.out.body.to_bytes();
    send(first.to_vec());
    let mut replies = replies.iter();
    let admitted = |outcome: Option<GoldenOutcome>| Attempt {
        call: GoldenCall {
            op: if op == Operation::Messages { "messages" } else { "count_tokens" }.into(),
            alias: call.alias.to_string(),
            family: call.family.0.into(),
            upstream_model: call.upstream_model.to_string(),
            stream: call.stream,
            tokens: Some(TokenCall {
                prompt_tokens: call.prompt_tokens,
                completion_tokens: call.completion_tokens,
                bound_text: call.bound.text,
                unbounded: call.bound.unbounded,
                has_media: call.bound.has_media,
                cache_writes: call.bound.cache_writes,
                requested_output: call.requested_output,
            }),
            units: None,
        },
        // Money is the price's business. Take it from the recording.
        held: case.attempts.first().and_then(|a| a.held),
        outcome,
        charged: case.attempts.first().and_then(|a| a.charged),
    };
    if unscripted(case) {
        let outcome = case.attempts.first().and_then(|a| a.outcome.clone());
        let attempts = metered.then(|| vec![admitted(outcome)]);
        let provider = (!case.provider.is_empty()).then_some(sent);
        return Ok(Observed { provider, response: None, attempts });
    }
    let mut answer = replies.next().ok_or("no reply")?;
    let secrets = translator.secrets(&target);
    let failed = |reply: &Reply| match reply {
        Reply::Answer { status, headers, chunks, .. } if !(200..300).contains(status) => {
            let secrets = secrets.iter().map(Secret::expose);
            Some(provider_error(*status, headers, &chunks.concat(), secrets))
        }
        _ => None,
    };
    let mut error = failed(answer);
    let single = headers.iter().any(|(n, v)| n == "x-stainless-retry-count" && v != "0");
    if let Some(refused) = &error
        && !single
        && let Some(body) = translator.recover(refused, &first)
        && let Some(next) = replies.next()
    {
        send(body.to_vec());
        answer = next;
        error = failed(answer);
    }
    let failure = |error: &GatewayError| {
        let state = State::Failed;
        (refusal(error), Outcome { state, status: error.status, proof: error.proof })
    };
    let (response, outcome) = match (error, answer) {
        (Some(error), _) => failure(&error),
        (None, Reply::Fail(_)) => return Err("not for this crate".into()),
        (None, Reply::Answer { status, headers, chunks, end }) => {
            let head = ReplyHead { status: *status, headers: headers.clone() };
            if stream {
                let mut stage = prepared.reply.stream(&head);
                if let Some(offered) = offered {
                    stage = p16::check_messages_stream(stage, offered);
                }
                match drive(stage, chunks, *end == End::Clean) {
                    Err(error) => failure(&error),
                    Ok(done) => {
                        let mut response = refusal(&GatewayError::request(""));
                        response.status = 200;
                        response.headers[0].1 = "text/event-stream; charset=utf-8".into();
                        (response.body, response.clean) = (done.body, done.clean);
                        (response, done.outcome)
                    }
                }
            } else {
                match prepared.reply.buffered(&head, chunks.concat().into()) {
                    Err(error) => {
                        let (response, mut outcome) = failure(&error);
                        if outcome.proof != Proof::Unknown {
                            // It was settled before the reply could not be encoded.
                            (outcome.state, outcome.status) = (State::Complete, Some(*status));
                        }
                        (response, outcome)
                    }
                    Ok(reply) => {
                        let checked = match (&offered, op) {
                            (None, _) => Ok(reply.body.clone()),
                            (Some(_), Operation::CountTokens) => {
                                p16::check_count_reply(&reply.body)
                            }
                            (Some(offered), _) => p16::check_messages_reply(&reply.body, offered),
                        };
                        let mut response = refusal(&GatewayError::request(""));
                        response.status = reply.status;
                        match checked {
                            Ok(body) => response.body = body.to_vec(),
                            Err(error) => response = refusal(&error),
                        }
                        (response, reply.outcome)
                    }
                }
            }
        }
    };

    let cost = cost_header(case, &response, outcome, stream);
    let mut response = response;
    response.headers.extend(cost);
    let attempts = metered.then(|| vec![admitted(Some(golden_outcome(outcome)))]);
    Ok(Observed { provider: Some(sent), response: Some(response), attempts })
}

/// The cost header belongs to the pipeline. Copy it, but only where the outcome allows one.
fn cost_header(case: &Case, seen: &Response, outcome: Outcome, stream: bool) -> Headers {
    let fine = seen.status == 200 && !stream && matches!(outcome.proof, Proof::Final(_));
    let extra = |name: &str| name.contains("cost") || name.starts_with("x-ratelimit");
    case.response.headers.iter().filter(|(n, _)| fine && extra(n)).cloned().collect()
}

#[test]
fn recorded_cases_replay() {
    // Set this to work on a copy.
    let root = std::env::var_os("GW_GOLDEN").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"),
        std::path::PathBuf::from,
    );
    let mut cases = Vec::new();
    let mut skipped: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut total = 0;
    for pair in ["anthropic/messages/*", "anthropic/count_tokens/*", "anthropic_compatible/*"] {
        for case in load_all(&root.join("corpus"), pair).unwrap() {
            total += 1;
            match skip(&case) {
                Some(why) => skipped.entry(why).or_default().push(case.id),
                None => cases.push(case),
            }
        }
    }
    for (why, ids) in &skipped {
        println!("skipped {}: {why}", ids.len());
        if std::env::var_os("SHOW_SKIPPED").is_some() {
            println!("  {}", ids.join("\n  "));
        }
    }
    let exceptions =
        Exceptions::load(&root.join("exceptions.toml")).unwrap_or_default().without_runner();
    let report = replay(&cases, &mut run, &exceptions, &Options::default());
    println!("{total} recorded\n{}", report.text(200));
    let count = cases.iter().filter(|case| unscripted(case)).count();
    println!("{count} cases lack a recorded reply. What comes before it is compared.");
    let new: BTreeSet<&str> =
        report.findings.iter().filter(|f| !known(f)).map(|f| f.case.as_str()).collect();
    assert!(new.is_empty(), "{new:?}");
}

/// Passes the provider's events on with the client's model name. Chat adapters are not here.
struct Plain(Vec<u8>);
impl StreamStage for Plain {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        self.0.extend_from_slice(chunk);
        while let Some(end) = memchr::memmem::find(&self.0, b"\n\n") {
            let event = String::from_utf8(self.0.drain(..end + 2).collect()).unwrap();
            let model = event.find("\"model\":\"").map(|at| at + 9);
            let renamed = model.and_then(|at| {
                let end = at + event[at..].find('"')?;
                Some(format!("{}public-alias{}", &event[..at], &event[end..]))
            });
            out.extend_from_slice(renamed.unwrap_or(event).as_bytes());
        }
        Ok(())
    }
    fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        out.extend_from_slice(&std::mem::take(&mut self.0));
        Ok(Outcome { state: State::Complete, status: Some(200), proof: Proof::Unknown })
    }
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
}

/// Only what the client sees of checked Chat streams. The adapters and the request checks belong
/// to other packages, and so do the four kinds of case left out here.
#[test]
fn recorded_chat_streams_replay() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden");
    let mut cases = Vec::new();
    for family in ["openai", "azure", "openai_compatible"] {
        let all = format!("{family}/chat/checked-stream/*");
        cases.extend(load_all(&root.join("corpus"), &all).unwrap());
    }
    let recorded = cases.len();
    // Refused before the send, or by the reply contract before the first byte.
    cases.retain(|case| case.response.status == 200);
    let mut run = |case: &Case, replies: &[Reply]| -> Result<Observed, String> {
        let request: serde_json::Value = serde_json::from_slice(&case.request.body).unwrap();
        let named = request["tool_choice"]["type"] == "function";
        let tools = request["tools"].as_array().into_iter().flatten();
        let offered = tools.map(|t| t["function"]["name"].as_str().unwrap().to_owned()).collect();
        let family = match case.id.split('/').next().unwrap() {
            "azure" => "azure",
            "openai" => "openai",
            _ => "openai_compatible",
        };
        let stage = Box::new(Plain(Vec::new()));
        let stage = p16::check_chat_stream(stage, offered, Family(family), named);
        let Reply::Answer { chunks, end, .. } = &replies[0] else { return Err("no reply".into()) };
        let done = drive(stage, chunks, *end == End::Clean).map_err(|e| e.message)?;
        let mut body = String::from_utf8(done.body).unwrap();
        if request["stream_options"]["include_usage"] != true {
            // The pipeline hides this event last.
            body = body.split_inclusive("\n\n").filter(|e| !e.contains("\"choices\":[]")).collect();
        }
        let mut response = case.response.clone();
        (response.body, response.clean) = (body.into_bytes(), done.clean);
        Ok(Observed { provider: None, response: Some(response), attempts: None })
    };
    let report = replay(&cases, &mut run, &Exceptions::default(), &Options::default());
    println!("{recorded} recorded\n{}", report.text(200));
    assert!(report.passed());
}

/// The stand-in must not hide a missing kind.
#[test]
fn refusals_keep_their_kind() {
    let mut registry = Registry::new();
    assert!(p16::register(&mut registry) && !p16::register(&mut registry));
    let translator = registry.get(Family("anthropic"), Operation::Messages).unwrap();
    let request = ApiRequest {
        op: Operation::Messages,
        alias: "a".into(),
        stream: false,
        text: JsonText::client(Bytes::from_static(b"{\"model\":\"a\",\"messages\":[]}")).unwrap(),
        upload: None,
        headers: Vec::new(),
    };
    let target = Target {
        family: Family("anthropic"),
        model: "m".into(),
        key: Secret::new("k"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(1),
        replicas: Vec::new(),
    };
    let error = translator.prepare(&request, &target).unwrap_err();
    assert_eq!((error.kind, error.proof), (ErrorKind::Unsupported, Proof::Unsent));
    assert_eq!(Value::Null, request.text.member_value("x").unwrap_or(Value::Null));
}
