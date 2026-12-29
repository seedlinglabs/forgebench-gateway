//! Every recorded case of the three Gemini families, replayed at every split.
//!
//! What belongs to the pipeline, the stores or the HTTP client is stood in for or left out, and
//! counted. `cargo test --test golden -- --nocapture` prints the table.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use bytes::Bytes;
use common::{hide_usage, target, value};
use gw_golden::case::End;
use gw_golden::{
    Attempt, Call, Case, Observed, Options, Outcome, Proof, Reply, Response, Exceptions, Sent,
    TokenCall, load_all, replay,
};
use gw_types::{
    ApiRequest, AuthStyle, Dialect, GatewayError, JsonText, Operation, Prepared, PyStyle,
    ReplyHead, State, Value, py_dumps, render,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

type Table = BTreeMap<(String, &'static str), Vec<String>>;

fn json(status: u16, headers: Vec<(String, String)>, body: Vec<u8>) -> Response {
    let mut headers = headers;
    headers.push(("content-type".into(), "application/json".into()));
    Response { status, headers, body, clean: true }
}

fn error_response(error: &GatewayError) -> Response {
    let shown = render(error, Dialect::OpenAi);
    let headers = shown.headers.into_iter().map(|(n, v)| (n.to_owned(), v)).collect();
    json(shown.status, headers, shown.body.to_vec())
}

/// Step 13 of the pipeline takes correlation fields out of a Chat body.
fn body(case: &Case) -> Option<JsonText> {
    let text = JsonText::client(Bytes::from(case.request.body.clone())).ok()?;
    let mut value = text.value();
    let mut changed = false;
    for field in ["source", "trace_id"] {
        match value.get(field) {
            None => {}
            Some(Value::Null | Value::String(_)) => changed |= value.remove(field).is_some(),
            Some(_) => return None,
        }
    }
    if !changed {
        return Some(text);
    }
    let text = py_dumps(&value, PyStyle::CompactUnicode).unwrap();
    Some(JsonText::client(text.into()).unwrap())
}

fn sent(prepared: &Prepared, key: &str) -> Sent {
    let out = &prepared.out;
    let mut headers: Vec<_> =
        out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    headers.push(match out.auth {
        AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
        AuthStyle::ApiKey => ("api-key".into(), key.into()),
        AuthStyle::GoogApiKey => ("x-goog-api-key".into(), key.into()),
        other => panic!("{other:?}"),
    });
    Sent {
        method: "POST".into(),
        url: out.url.clone(),
        headers,
        body: out.body.to_bytes().to_vec(),
    }
}

fn call(call: &gw_types::Call) -> Call {
    let units = call.units.map(|(_, n)| ("tokens".to_owned(), n.to_string()));
    Call {
        op: if units.is_some() { "embeddings" } else { "chat" }.into(),
        alias: call.alias.to_string(),
        family: call.family.to_string(),
        upstream_model: call.upstream_model.to_string(),
        stream: call.stream,
        tokens: units.is_none().then_some(TokenCall {
            prompt_tokens: call.prompt_tokens,
            completion_tokens: call.completion_tokens,
            bound_text: call.bound.text,
            unbounded: call.bound.unbounded,
            has_media: call.bound.has_media,
            cache_writes: call.bound.cache_writes,
            requested_output: call.requested_output,
        }),
        units,
    }
}

fn outcome(state: State, status: Option<u16>, proof: gw_types::Proof) -> Outcome {
    let state = match state {
        State::Complete => "complete",
        State::Failed => "failed",
        State::Interrupted => "interrupted",
        State::Incomplete => "incomplete",
    };
    let proof = match proof {
        gw_types::Proof::Unsent => Proof::Unsent,
        gw_types::Proof::Final(usage) => {
            Proof::Final { prompt: usage.prompt, completion: usage.completion }
        }
        gw_types::Proof::Unknown => Proof::Unknown,
        other => panic!("{other:?}"),
    };
    Outcome { state: state.into(), status, proof }
}

/// The part of a reply that the translator made, and how the call ended.
fn answer(prepared: Prepared, case: &Case, reply: &Reply) -> Option<(Response, Outcome)> {
    let Reply::Answer { status, headers, chunks, end } = reply else { return None };
    if !(200..300).contains(status) {
        return None;
    }
    let head = ReplyHead { status: *status, headers: headers.clone() };
    let failed_with = |error: &GatewayError| {
        // A reply that is fine for money but can't be written: Python settles it as complete.
        let (state, status) = match error.proof {
            gw_types::Proof::Final(_) => (State::Complete, Some(*status)),
            _ => (State::Failed, error.status),
        };
        (error_response(error), outcome(state, status, error.proof))
    };
    if !prepared.call.stream {
        if *end != End::Clean {
            return None;
        }
        return Some(match prepared.reply.buffered(&head, chunks.concat().into()) {
            Ok(done) => {
                let last = done.outcome;
                let response = json(done.status, vec![], done.body.to_vec());
                (response, outcome(last.state, last.status, last.proof))
            }
            Err(error) => failed_with(&error),
        });
    }
    let mut stage = prepared.reply.stream(&head);
    let mut out = Vec::new();
    let mut result = Ok(None);
    for chunk in chunks {
        if let Err(error) = stage.feed(chunk, &mut out) {
            result = Err(error);
            break;
        }
    }
    if result.is_ok() && *end == End::Clean {
        result = stage.finish(&mut out).map(Some);
    }
    let last = match &result {
        // Nothing was written yet, so the client gets a proper error.
        Err(error) if out.is_empty() => return Some(failed_with(error)),
        Ok(None) if out.is_empty() => return None,
        Ok(Some(done)) => outcome(done.state, done.status, done.proof),
        _ => outcome(State::Interrupted, Some(*status), gw_types::Proof::Unknown),
    };
    if let Err(error) = &result {
        stage.failure(error, &mut out);
    }
    let asked = value(&case.request.body)
        .and_then(|body| body.get("stream_options")?.get("include_usage")?.as_bool());
    let headers = vec![("content-type".into(), "text/event-stream; charset=utf-8".into())];
    let body = if asked == Some(true) { out } else { hide_usage(&out) };
    let clean = matches!(result, Ok(Some(_)));
    Some((Response { status: 200, headers, body, clean }, last))
}

fn run(case: &Case, replies: &[Reply], table: &mut Table) -> Observed {
    let family = format!("{}/{}", case.family(), case.operation());
    let mut count = |what| {
        let ids = table.entry((family.clone(), what)).or_default();
        if ids.last() != Some(&case.id) {
            ids.push(case.id.clone());
        }
    };
    // Python looks for a budget first. We refuse what can't be served before that.
    if case.provider.is_empty() && common::failed(case) {
        count("refused by keys, budgets, prices or the check of the model");
        return Observed::default();
    }
    let Some(text) = body(case) else {
        count("refused as JSON");
        return Observed::default();
    };
    let (target, translator) = target(&case.env, case.operation() == "embeddings");
    let request = ApiRequest {
        op: if case.operation() == "chat" { Operation::Chat } else { Operation::Embeddings },
        alias: "public-alias".into(),
        stream: text.member_value("stream").and_then(|v| v.as_bool()).unwrap_or(false),
        text,
        upload: None,
        headers: vec![],
    };
    // The request ID belongs to the server.
    let id = |mut response: Response| {
        let ours = |(name, _): &&(String, String)| name == "x-request-id";
        if case.response.headers.iter().any(|h| ours(&h)) {
            response.headers.push(("x-request-id".into(), "0".repeat(32)));
        }
        response
    };
    let prepared = match translator.prepare(&request, &target) {
        Ok(prepared) => prepared,
        Err(error) => {
            assert!(!format!("{error:?}").contains(target.key.expose()));
            count("refused");
            let hooks = matches!(
                case.attempts.last().and_then(|a| a.outcome.as_ref()),
                Some(outcome) if outcome.proof == Proof::Unknown
            );
            return Observed {
                provider: Some(vec![]),
                response: Some(id(error_response(&error))),
                // Without a policy, Python doesn't say that nothing was sent. We always do.
                attempts: (!hooks).then(Vec::new),
            };
        }
    };
    let unscripted = unscripted(case);
    let provider = (!unscripted).then(|| vec![sent(&prepared, target.key.expose())]);
    let mut attempt = Attempt {
        call: call(&prepared.call),
        // Money is computed by the price rules, not here.
        held: case.attempts.first().and_then(|a| a.held),
        outcome: None,
        charged: case.attempts.first().and_then(|a| a.charged),
    };
    let policy = case.policy.as_ref();
    let own = |name| policy.is_some_and(|policy| policy.get(name).is_some());
    let answered = replies.first().and_then(|reply| answer(prepared, case, reply));
    match answered {
        Some((response, last)) if !own("tool_allowlists") && !own("response_cost_header") => {
            count("request, reply and proof");
            attempt.outcome = Some(last);
            Observed {
                provider,
                response: Some(id(response)),
                attempts: (!case.attempts.is_empty()).then(|| vec![attempt]),
            }
        }
        _ => {
            count(if unscripted {
                "admission only: recorded without a reply"
            } else {
                "request only: the client, tool rules or cost header made the reply"
            });
            attempt.outcome = case.attempts.first().and_then(|a| a.outcome.clone());
            // The client proves that nothing was sent. The call is compared by hand here.
            let refused =
                matches!(replies.first(), Some(Reply::Fail(why)) if why.starts_with("connect"));
            if let (true, Some(expected)) = (refused, case.attempts.first()) {
                assert_eq!(expected.call, attempt.call, "{}", case.id);
            }
            Observed {
                provider,
                response: None,
                attempts: (!refused && !case.attempts.is_empty()).then(|| vec![attempt]),
            }
        }
    }
}

/// The recorder had no reply for the call that Python made, so what it recorded after admission is
/// the recorder's own failure. Only the admission says something. With an ordinary reply, Python
/// sends each of these requests.
fn unscripted(case: &Case) -> bool {
    case.provider.is_empty()
        && case.response.status == 500
        && case.response.body == b"Internal Server Error"
}

/// The corpus. `GW_GOLDEN` can name another copy with the same layout.
fn root() -> PathBuf {
    std::env::var_os("GW_GOLDEN")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"), PathBuf::from)
}

#[test]
fn corpus() {
    let root = root();
    let exceptions = Exceptions::load(&root.join("exceptions.toml")).unwrap().without_runner();
    let mut table = Table::new();
    let now = 0..=i64::MAX;
    let options = Options { random_splits: 20, clock: Some(now) };
    let mut failures = 0;
    for pattern in [
        "gemini/chat/*",
        "vertex_express/chat/*",
        "vertex/chat/*",
        "gemini/embeddings/*",
        "vertex/embeddings/*",
    ] {
        let mut cases = load_all(&root.join("corpus"), pattern).unwrap();
        let all = cases.len();
        // Partner models on Vertex belong to another package.
        cases.retain(|case| {
            case.family() != "vertex" || case.operation() != "chat" || common::is_gemini(&case.env)
        });
        let mut subject = |case: &Case, replies: &[Reply]| Ok(run(case, replies, &mut table));
        let report = replay(&cases, &mut subject, &exceptions, &options);
        println!(
            "{pattern}: {} of {all} cases are ours, {} runs, {} failed, exceptions {:?}",
            cases.len(),
            report.runs,
            report.failed,
            report.exceptions
        );
        failures += report.failed;
        if report.failed > 0 {
            println!("{}", report.text(3));
        }
    }
    for ((family, what), ids) in &table {
        println!("{family:22} {:5} {what}", ids.len());
    }
    assert_eq!(failures, 0);
}
