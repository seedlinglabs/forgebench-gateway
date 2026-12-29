//! The recorded cases of this crate's pairs.
//!
//! A translator can't show what the gateway does around it, such as limits, or how the client
//! reports an error status. Those parts are left out and counted.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use common::{headers, json, request, target, translator};
use gw_golden::case::{Accounting, End, header};
use gw_golden::{Attempt, Case, Exceptions, Observed, Options, Reply, Sent, load_all, replay};
use gw_types::{
    Dialect, JsonText, Operation, Proof, ReplyHead, State, Translator, UnitKind, Value, render,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// `EMBEDDINGS_INPUT_PER_TOKEN` of every recorded policy.
const PRICE: u128 = 2;

fn setting(case: &Case, name: &str) -> Option<String> {
    case.env.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone())
}

fn response(case: &Case, status: u16, body: Vec<u8>, retry: bool) -> gw_golden::Response {
    let mut headers = vec![("content-type".to_owned(), "application/json".to_owned())];
    if let Some(id) = header(&case.response.headers, "x-request-id") {
        headers.push(("x-request-id".into(), id.replace("<gen:0:hex32>", &"0".repeat(32))));
    }
    // The pipeline writes these.
    if let Some(cost) = header(&case.response.headers, "x-litellm-response-cost") {
        headers.push(("x-litellm-response-cost".into(), cost.into()));
    }
    if retry {
        headers.push(("x-should-retry".into(), "false".into()));
    }
    gw_golden::Response { status, headers, body, clean: true }
}

/// The recorder had no reply for the call that Python made, so what it recorded after admission is
/// the recorder's own failure. Only the admission says something. With an ordinary reply, Python
/// sends each of these requests.
fn unscripted(case: &Case) -> bool {
    case.provider.is_empty()
        && case.response.status == 500
        && case.response.body == b"Internal Server Error"
}

fn run(case: &Case, replies: &[Reply], seen: &mut &'static str) -> Result<Observed, String> {
    let nothing = Observed::default();
    let models = json(setting(case, "FORGEBENCH_GATEWAY_MODELS").unwrap());
    let (_, full) = &models.as_object().unwrap()[0];
    let (family, model) = full.as_str().unwrap().split_once('/').unwrap();
    let key = match family {
        "vertex" => "VERTEX_ACCESS_TOKEN".to_owned(),
        "openai_compatible_embeddings" => "OPENAI_COMPATIBLE_API_KEY".to_owned(),
        _ => format!("{}_API_KEY", family.to_uppercase()),
    };
    let key = setting(case, &key).unwrap();
    let places = |name: &str| {
        let name = match name {
            "resource" => "AZURE_OPENAI_RESOURCE",
            "project" => "VERTEX_PROJECT",
            "location" => "VERTEX_LOCATION",
            _ => "OPENAI_COMPATIBLE_HOST",
        };
        setting(case, name)
    };
    let target = target(family, model, &key, &places);

    // The server and the pipeline answer these before a translator is asked.
    let body = JsonText::client(case.request.body.clone().into());
    let repeated = body.as_ref().is_err_and(|e| e.what == "duplicate key");
    let known = body
        .as_ref()
        .is_ok_and(|b| b.member_value("model").is_some_and(|m| m.as_str() == Some("public-alias")));
    let refused = case.response.status != 200 && case.provider.is_empty();
    let outer = refused && case.attempts.is_empty() && {
        let shown = JsonText::client(case.response.body.clone().into()).unwrap();
        // A price that is missing is the budget's refusal.
        let priced = String::from_utf8_lossy(&case.response.body).contains("with a budget");
        case.response.status != 400 || shown.member("detail").is_some() || priced
    };
    let (Ok(body), true, false) = (body, known, outer) else {
        *seen = "pipeline";
        // Python takes the last of two equal keys. This gateway refuses the request.
        return if refused || repeated {
            Ok(nothing)
        } else {
            Err("a request that should reach the translator".into())
        };
    };

    let metered = case.accounting != Accounting::None;
    let request = request(&case.request.path, body);
    let prepared = match translator(&target, &case.request.path, metered).prepare(&request, &target)
    {
        Ok(prepared) => prepared,
        Err(error) => {
            *seen = "refused";
            assert_eq!(error.proof, Proof::Unsent);
            let shown = render(&error, Dialect::OpenAi);
            return Ok(Observed {
                provider: Some(vec![]),
                response: Some(response(case, shown.status, shown.body.to_vec(), false)),
                // The exception on early refusals covers calls with a price only. Without one,
                // Python's outcome is unknown, and nothing is left to compare.
                attempts: (case.accounting != Accounting::Hooks || case.attempts.is_empty())
                    .then(Vec::new),
            });
        }
    };
    let mut sent_headers = headers(&prepared.out, &key);
    sent_headers.push(("accept".into(), "*/*".into()));
    let sent = Sent {
        method: "POST".into(),
        url: prepared.out.url.clone(),
        headers: sent_headers,
        body: prepared.out.body.to_bytes().to_vec(),
    };
    let call = &prepared.call;
    let (kind, quantity) = call.units.ok_or("no units")?;
    let unit = if kind == UnitKind::Pages { "pages" } else { "tokens" };
    // OpenAI's moderation is free, so no money is held for it.
    let free = call.op == Operation::Moderations && call.family.0 == "openai";
    let priced = case.accounting == Accounting::Policy && !free;
    let mut attempt = Attempt {
        call: gw_golden::Call {
            op: format!("{:?}", call.op).to_lowercase(),
            alias: call.alias.to_string(),
            family: call.family.0.into(),
            upstream_model: call.upstream_model.to_string(),
            stream: call.stream,
            tokens: None,
            units: Some((unit.into(), quantity.to_string())),
        },
        held: priced.then(|| u128::from(quantity) * PRICE),
        outcome: None,
        charged: None,
    };
    if unscripted(case) {
        *seen = "admission only";
        let recorded = case.attempts.first().ok_or("no attempt")?;
        let attempt = Attempt { outcome: recorded.outcome.clone(), ..attempt };
        return Ok(Observed { attempts: Some(vec![attempt]), ..nothing });
    }
    let provider = Some(vec![sent]);
    let (status, reply_headers, chunks) = match replies.first() {
        Some(Reply::Answer { status, headers, chunks, end: End::Clean })
            if (200..300).contains(status) =>
        {
            (*status, headers.clone(), chunks.concat())
        }
        _ => {
            *seen = "client";
            return Ok(Observed { provider, ..nothing });
        }
    };
    *seen = "answered";

    let mut outcome = |state: State, status, proof| {
        attempt.outcome = Some(gw_golden::Outcome {
            state: format!("{state:?}").to_lowercase(),
            status,
            proof: match proof {
                Proof::Final(usage) => {
                    attempt.charged = priced.then(|| u128::from(usage.prompt) * PRICE);
                    gw_golden::Proof::Final { prompt: usage.prompt, completion: usage.completion }
                }
                Proof::Unknown => gw_golden::Proof::Unknown,
                other => panic!("{other:?}"),
            },
        });
    };
    let head = ReplyHead { status, headers: reply_headers };
    let response = match prepared.reply.buffered(&head, chunks.into()) {
        Ok(reply) => {
            outcome(reply.outcome.state, reply.outcome.status, reply.outcome.proof);
            response(case, reply.status, reply.body.to_vec(), false)
        }
        Err(error) => {
            outcome(State::Failed, error.status, error.proof);
            let shown = render(&error, Dialect::OpenAi);
            response(case, shown.status, shown.body.to_vec(), !shown.headers.is_empty())
        }
    };
    let attempts = metered.then(|| vec![attempt]);
    Ok(Observed { provider, response: Some(response), attempts })
}

/// The corpus. `GW_GOLDEN` can name another copy with the same layout.
fn root() -> PathBuf {
    std::env::var_os("GW_GOLDEN")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"), PathBuf::from)
}

#[test]
fn recorded_cases() {
    let corpus = root().join("corpus");
    let exceptions =
        Exceptions::load(&corpus.with_file_name("exceptions.toml")).unwrap().without_runner();
    let mut counts = BTreeMap::<String, BTreeMap<&str, usize>>::new();
    let mut cases = Vec::new();
    for op in ["embeddings", "rerank", "moderations", "ocr"] {
        cases.extend(load_all(&corpus, &format!("*/{op}/*")).unwrap());
    }
    assert!(!cases.is_empty());
    let mut subject = |case: &Case, replies: &[Reply]| {
        let mut seen = "";
        let result = run(case, replies, &mut seen);
        let row = counts.entry(format!("{}/{}", case.family(), case.operation())).or_default();
        *row.entry(seen).or_default() += 1;
        result
    };
    let report = replay(&cases, &mut subject, &exceptions, &Options::default());
    for (pair, row) in &counts {
        println!("{pair:46} {row:?}");
    }
    println!("{}", report.text(4));
    assert!(counts.len() == 20 || std::env::var_os("GW_GOLDEN").is_some());
    assert!(report.passed());
}

/// Every pair is in the table once, and each model of the corpus is accepted at startup.
#[test]
fn registers() {
    let mut table = gw_types::Registry::new();
    assert!(gw_prov_units::register(&mut table, gw_prov_units::Metering::On));
    assert!(!gw_prov_units::register(&mut table, gw_prov_units::Metering::On));
    assert_eq!(table.pairs().len(), 20);
    let get = |family, op| table.get(gw_types::Family(family), op).unwrap();
    assert!(get("azure", gw_types::Operation::Embeddings).supports("a-b"));
    assert!(!get("azure", gw_types::Operation::Embeddings).supports("a b"));
    assert!(!get("mistral", gw_types::Operation::Ocr).supports(" x"));
}

#[test]
fn errors_hold_no_content() {
    let body = r#"{"model":"a","input":"private","user":7}"#;
    let target = target("openai", "m", "secret-key", &|_| None);
    let request = request("/v1/embeddings", JsonText::client(body.into()).unwrap());
    let error = translator(&target, "/v1/embeddings", true).prepare(&request, &target);
    let shown = format!("{:?}", error.err().unwrap());
    assert!(!shown.contains("private") && !shown.contains("secret"), "{shown}");
    assert_eq!(json(body).get("user").and_then(Value::as_u64), Some(7));
}
