//! Replays the recorded Chat cases of these providers.
//!
//! A translator is not a gateway. This file plays the small part of the pipeline around it:
//! routing fields, the search rule, the reply contract, hidden usage and error bodies. Groups
//! that test more of the pipeline than that are listed in `ELSEWHERE`.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use bytes::Bytes;
use gw_golden::case::{Accounting, Attempt, Case, End, Outcome as Settled, Reply, Response, Sent};
use gw_golden::replay::Finding;
use gw_golden::{Observed, Options, Exceptions, TokenCall, load_all, replay};
use gw_prov_openai::{HideUsage, OpenAiChat, families, searches_the_web};
use gw_types::{
    ApiRequest, Destination, Dialect, ErrorKind, Family, GatewayError, JsonText, Operation,
    Outcome, Prepared, Proof, ReplyHead, Secret, State, Target, Translator, Value, render,
};
use gw_wire::contract::{ReplyContract, Verdict, declares_tools, violation_error};
use std::path::Path;
use std::time::Duration;

/// Authentication, limits, retries, pools, replay, headers and tool permission checks.
const ELSEWHERE: [&str; 12] = [
    "auth",
    "refusal",
    "limits",
    "retry",
    "pool",
    "settings",
    "tool-rules",
    "checked-stream",
    "cost-header",
    "header",
    "replicas",
    "money",
];
const ROUTING: [&str; 39] = [
    "api_key",
    "api_base",
    "resource",
    "region",
    "project",
    "location",
    "azure_endpoint",
    "aws_region_name",
    "vertex_project",
    "vertex_location",
    "base_url",
    "extra_headers",
    "models",
    "route",
    "deployment",
    "deployment_id",
    "routing_tag",
    "team_deployment_tags",
    "deployments",
    "strategy",
    "weight",
    "max_parallel_requests",
    "rpm",
    "tpm",
    "key_env",
    "cooldown_seconds",
    "allowed_fails",
    "retry_on_429",
    "disable_fallbacks",
    "num_retries",
    "max_retries",
    "max_attempts",
    "timeout",
    "request_timeout",
    "request_timeout_s",
    "stream_idle_timeout_s",
    "stream_idle_timeout",
    "client_id",
    "team_id",
];

/// Differences that stay, with the part they are in.
///
/// The provider's reply can't be encoded and has no usage. Python calls that `complete`, the
/// pipeline `failed`, because the error can't say which it was. The hold stays pending in both.
const KNOWN: [(&str, &str); 2] = [
    (
        "openai/chat/collected/error-metadata-rejected-provider-success-discourages-sdk-retries.4",
        "outcome.state",
    ),
    (
        "openai/chat/collected/error-metadata-rejected-provider-success-discourages-sdk-retries.4",
        "outcome.status",
    ),
];

/// The recorder had no reply for the call that Python made, so what it recorded after admission
/// is the recorder's own failure. Only the admission says something.
fn unscripted(case: &Case) -> bool {
    case.provider.is_empty()
        && case.response.status == 500
        && case.response.body == b"Internal Server Error"
}

/// The exception on failed connections, for collected cases too. Their names don't say how the
/// provider answered, so `exceptions.toml` can't list them.
fn free_connections(mut exceptions: Exceptions, cases: &[Case]) -> Exceptions {
    let refused = |case: &&Case| {
        group(case) == "collected"
            && matches!(&case.replies()[..], [Reply::Fail(kind)] if kind.starts_with("connect"))
    };
    let ids: Vec<String> = cases.iter().filter(refused).map(|case| case.id.clone()).collect();
    for exception in &mut exceptions.list {
        if exception.id.starts_with("connect-failure-is-free") {
            exception.cases.extend(ids.iter().cloned());
        }
    }
    exceptions
}

fn group(case: &Case) -> &str {
    case.id.split('/').nth(2).unwrap_or_default()
}

fn setting(case: &Case, wanted: impl Fn(&str) -> bool) -> &str {
    case.env.iter().find(|(name, _)| wanted(name)).map(|(_, value)| &**value).unwrap_or_default()
}

fn target(case: &Case, alias: &str) -> Result<Target, String> {
    let models = setting(case, |name| name == "FORGEBENCH_GATEWAY_MODELS").to_owned();
    let models = JsonText::client(models.into()).map_err(|e| e.to_string())?.value();
    let name = models.get(alias).and_then(Value::as_str).ok_or("no single target")?;
    let (family, model) = name.split_once('/').ok_or("no provider")?;
    let family = families().find(|f| f.0 == family).ok_or("another provider")?;
    let host = setting(case, |name| name == "OPENAI_COMPATIBLE_HOST").to_owned();
    Ok(Target {
        family,
        model: model.to_owned(),
        key: Secret::new(setting(case, |name| name.ends_with("_API_KEY"))),
        destination: if host.is_empty() {
            Destination::Fixed
        } else {
            Destination::Customer { host }
        },
        timeout: Duration::from_secs(60),
        replicas: Vec::new(),
    })
}

/// The request ID is not ours.
fn head(case: &Case, mime: &str) -> Vec<(String, String)> {
    let mut headers = vec![("content-type".to_owned(), mime.to_owned())];
    if gw_golden::case::header(&case.response.headers, "x-request-id").is_some() {
        headers.push(("x-request-id".to_owned(), "0".repeat(32)));
    }
    headers
}

fn refused(case: &Case, error: &GatewayError) -> Response {
    let page = render(error, Dialect::OpenAi);
    let mut headers = head(case, "application/json");
    headers.extend(page.headers.into_iter().map(|(name, value)| (name.to_owned(), value)));
    Response { status: page.status, headers, body: page.body.to_vec(), clean: true }
}

fn failed(error: &GatewayError) -> Outcome {
    let broke_contract = error.code.as_deref() == Some("upstream_contract_violation");
    match error.proof {
        // The reply was complete, only the client can't have it.
        Proof::Final(_) if !broke_contract => {
            Outcome { state: State::Complete, status: Some(200), proof: error.proof }
        }
        proof => Outcome { state: State::Failed, status: error.status, proof },
    }
}

fn lost(end: End) -> GatewayError {
    GatewayError::transport(match end {
        End::Idle => "ReadTimeout: Provider stream idle timeout",
        _ => "RemoteProtocolError: peer closed connection without sending complete message body",
    })
}

fn stream(
    case: &Case,
    prepared: Prepared,
    head_of_reply: &ReplyHead,
    text: &JsonText,
    chunks: &[Vec<u8>],
    end: End,
) -> (Response, Outcome) {
    let tools = declares_tools(&text.value());
    let mut stage = prepared.reply.stream(head_of_reply);
    let mut contract = ReplyContract::new(tools);
    let hide = HideUsage::new(text);
    let (mut opened, mut sent) = (false, Vec::new());
    let mut body = Response {
        status: 200,
        headers: head(case, "text/event-stream; charset=utf-8"),
        body: Vec::new(),
        clean: true,
    };
    for chunk in chunks {
        let mut out = Vec::new();
        let result = stage.feed(chunk, &mut out);
        if !out.is_empty() {
            opened = true;
            // One event at a time, so that the verdict doesn't depend on the cut.
            let mut events = gw_wire::sse::SseEvents::new();
            let mut rejected = false;
            events
                .feed(&out, |frame| {
                    rejected |= contract.feed(frame.raw, &mut sent) == Verdict::Reject;
                })
                .unwrap();
            if rejected {
                let error = violation_error();
                return (refused(case, &error), failed(&error));
            }
        }
        if let Err(error) = result {
            if !contract.released() {
                return (refused(case, &error), failed(&error));
            }
            body.body = hide.apply(&sent).into_owned();
            body.clean = false;
            let outcome =
                Outcome { state: State::Failed, status: Some(200), proof: Proof::Unknown };
            return (body, outcome);
        }
    }
    let mut out = Vec::new();
    let outcome = if end == End::Clean {
        match stage.finish(&mut out) {
            Ok(outcome) => outcome,
            Err(error) => return (refused(case, &error), failed(&error)),
        }
    } else {
        let error = lost(end);
        if !opened {
            let error = GatewayError::reply_rejected(error.message);
            return (refused(case, &error), Outcome { status: None, ..failed(&error) });
        }
        stage.failure(&error, &mut out);
        Outcome { state: State::Failed, status: Some(200), proof: Proof::Unknown }
    };
    contract.feed(&out, &mut sent);
    contract.finish(&mut sent);
    body.body = hide.apply(&sent).into_owned();
    (body, outcome)
}

fn call(call: &gw_types::Call) -> gw_golden::Call {
    gw_golden::Call {
        op: "chat".into(),
        alias: call.alias.to_string(),
        family: call.family.to_string(),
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
    }
}

fn settled(outcome: Outcome) -> Settled {
    Settled {
        state: format!("{:?}", outcome.state).to_lowercase(),
        status: outcome.status,
        proof: match outcome.proof {
            Proof::Final(usage) => {
                gw_golden::Proof::Final { prompt: usage.prompt, completion: usage.completion }
            }
            Proof::Unsent => gw_golden::Proof::Unsent,
            _ => gw_golden::Proof::Unknown,
        },
    }
}

fn refusal(case: &Case, error: &GatewayError) -> Observed {
    Observed {
        provider: Some(Vec::new()),
        response: Some(refused(case, error)),
        attempts: Some(Vec::new()),
    }
}

fn run(case: &Case, replies: &[Reply], parse: bool) -> Result<Observed, String> {
    let bad = |text: &str| refusal(case, &GatewayError::local(ErrorKind::Request, 400, text));
    let Ok(text) = JsonText::client(Bytes::from(case.request.body.clone())) else {
        return Ok(bad("Expected JSON"));
    };
    let Some(alias) = text.member_value("model").and_then(|m| m.as_str().map(str::to_owned)) else {
        return Ok(bad("Expected a model"));
    };
    let target = target(case, &alias)?;
    if ROUTING.iter().any(|name| text.member(name).is_some()) {
        return Ok(bad("Routing is configured by the gateway operator"));
    }
    if case.accounting != Accounting::None && searches_the_web(target.family, &target.model) {
        let text = "Search requires unbudgeted standalone chat";
        return Ok(refusal(case, &GatewayError::unsupported(text)));
    }
    let text = match common::portable(text, target.family.0) {
        Ok(text) => text,
        Err(why) => return Ok(bad(why)),
    };
    let request = ApiRequest {
        op: Operation::Chat,
        alias: alias.into(),
        stream: text.member_value("stream").and_then(|s| s.as_bool()).unwrap_or_default(),
        text: text.clone(),
        upload: None,
        headers: Vec::new(),
    };
    let mut chat = OpenAiChat::new(target.family.0).unwrap();
    if parse {
        chat = chat.always_parse();
    }
    assert!(chat.supports(&target.model) || case.response.status == 400);
    let prepared = match chat.prepare(&request, &target) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(refusal(case, &error)),
    };
    let mut headers: Vec<(String, String)> =
        prepared.out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    headers.push(("authorization".into(), format!("Bearer {}", target.key.expose())));
    let sent = Sent {
        method: "POST".into(),
        url: prepared.out.url.clone(),
        headers,
        body: prepared.out.body.to_bytes().to_vec(),
    };
    let call = call(&prepared.call);
    let seen = match replies {
        [Reply::Answer { status: 200, headers, chunks, end }] => {
            let head_of_reply = ReplyHead { status: 200, headers: headers.clone() };
            if request.stream {
                Some(stream(case, prepared, &head_of_reply, &text, chunks, *end))
            } else if *end == End::Clean {
                Some(match prepared.reply.buffered(&head_of_reply, chunks.concat().into()) {
                    Ok(reply) => {
                        let body = Response {
                            status: reply.status,
                            headers: head(case, reply.mime),
                            body: reply.body.to_vec(),
                            clean: true,
                        };
                        (body, reply.outcome)
                    }
                    Err(error) => (refused(case, &error), failed(&error)),
                })
            } else {
                None
            }
        }
        // An error status or no answer at all is the provider client's work.
        _ => None,
    };
    let (response, outcome) = seen.unzip();
    let expected = case.attempts.first();
    // The provider client proves that nothing was sent. See exceptions.toml.
    let unsent = matches!(replies, [Reply::Fail(kind)] if kind.starts_with("connect"));
    let attempt = Attempt {
        call,
        held: expected.and_then(|a| a.held),
        outcome: match outcome {
            Some(outcome) => Some(settled(outcome)),
            None => expected.and_then(|a| a.outcome.clone()).map(|seen| Settled {
                proof: if unsent { gw_golden::Proof::Unsent } else { seen.proof },
                ..seen
            }),
        },
        charged: expected.and_then(|a| if unsent { a.held.map(|_| 0) } else { a.charged }),
    };
    let unscripted = unscripted(case);
    Ok(Observed {
        provider: (!unscripted).then(|| vec![sent]),
        response,
        attempts: Some(if case.accounting == Accounting::None { vec![] } else { vec![attempt] }),
    })
}

#[test]
fn every_recorded_chat_case() {
    // The recorder replaces the corpus while it runs. Set this to work on a copy.
    let root = std::env::var_os("GW_GOLDEN").map_or_else(
        || Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"),
        std::path::PathBuf::from,
    );
    let exceptions = Exceptions::load(&root.join("exceptions.toml")).unwrap().without_runner();
    let mut cases = Vec::new();
    let mut elsewhere = 0;
    for Family(family) in families() {
        let all = load_all(&root.join("corpus"), &format!("{family}/chat/*")).unwrap();
        // A copy may hold only a part.
        assert!(!all.is_empty() || std::env::var_os("GW_GOLDEN").is_some(), "{family}");
        let before = cases.len() + all.len();
        cases.extend(all.into_iter().filter(|case| {
            // A budget can refuse a request before any translator sees it.
            let unpaid = case.provider.is_empty() && case.response.status == 429;
            !ELSEWHERE.contains(&group(case)) && !unpaid
        }));
        elsewhere += before - cases.len();
    }
    let exceptions = free_connections(exceptions, &cases);
    let unscripted = cases.iter().filter(|case| unscripted(case)).count();
    println!("{unscripted} cases have no recorded reply. Only their admission is compared.");
    for parse in [false, true] {
        let mut subject = |case: &Case, replies: &[Reply]| run(case, replies, parse);
        let report = replay(&cases, &mut subject, &exceptions, &Options::default());
        println!("always parse: {parse}. {elsewhere} cases belong to the pipeline.");
        println!("{}", report.text(200));
        let known = |f: &Finding| KNOWN.contains(&(&*f.case, &*f.difference.part));
        assert!(report.findings.iter().all(known));
    }
}
