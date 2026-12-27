//! Replays the recorded cases. `GOLDEN` narrows them down, such as `azure/responses/stream/*`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{End, run};
use gw_golden::case::{self, Accounting, Sensitive};
use gw_golden::{Attempt, Case, Observed, Options, Reply, Rulings, load_all, replay};
use gw_prov_responses::{PAIRS, Responses};
use gw_types::{
    Destination, Dialect, Family, JsonText, Operation, Proof, ReplyHead, Secret, State, Target,
    render,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn setting<'a>(case: &'a Case, name: &str) -> &'a str {
    case.env.iter().find(|(k, _)| k == name).map_or("", |(_, v)| v)
}

fn target(case: &Case) -> Target {
    let models =
        JsonText::client(setting(case, "FORGEBENCH_GATEWAY_MODELS").to_owned().into()).unwrap();
    let route = models.member_value("public-alias").unwrap();
    let (family, model) = route.as_str().unwrap().split_once('/').unwrap();
    let (key, destination) = match family {
        "openai" => ("OPENAI_API_KEY", Destination::Fixed),
        "openrouter" => ("OPENROUTER_API_KEY", Destination::Fixed),
        "xai" => ("XAI_API_KEY", Destination::Fixed),
        "azure" => (
            "AZURE_API_KEY",
            Destination::Azure {
                resource: setting(case, "AZURE_OPENAI_RESOURCE").into(),
                api_version: Some(
                    setting(case, "FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION").into(),
                ),
            },
        ),
        "bedrock_mantle" => (
            "BEDROCK_MANTLE_API_KEY",
            Destination::Mantle { region: setting(case, "BEDROCK_MANTLE_REGION").into() },
        ),
        "openai_compatible_responses" => (
            "OPENAI_COMPATIBLE_API_KEY",
            Destination::Customer { host: setting(case, "OPENAI_COMPATIBLE_HOST").into() },
        ),
        _ => panic!("{family}"),
    };
    let family = PAIRS.iter().find(|(known, _)| known.0 == family).unwrap().0;
    Target {
        family,
        model: model.into(),
        key: Secret::new(setting(case, key)),
        destination,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

fn operation(case: &Case) -> Operation {
    match case.operation() {
        "responses" => Operation::Responses,
        "compact" => Operation::Compact,
        "input_tokens" => Operation::InputTokens,
        other => panic!("{other}"),
    }
}

/// Refusals that the server, the pipeline and admission make. The translator never sees some of
/// these requests and accepts the rest.
fn elsewhere(case: &Case) -> bool {
    let body = String::from_utf8_lossy(&case.response.body);
    let admission = [
        "Provide one positive output limit",
        "Gateway budget exceeded",
        "Text pricing unavailable",
    ];
    case.provider.is_empty()
        && (body.contains("\"detail\":") || admission.iter().any(|text| body.contains(text)))
}

/// The recorder had no reply for the call that Python made, so what it recorded after admission is
/// the recorder's own failure. Only the admission says something. With an ordinary reply, Python
/// sends each of these requests.
fn unscripted(case: &Case) -> bool {
    case.provider.is_empty()
        && case.response.status == 500
        && case.response.body == b"Internal Server Error"
}

fn price(prompt: u64, completion: u64) -> Option<u128> {
    Some(u128::from(prompt) * 3 + u128::from(completion) * 15)
}

fn admitted(case: &Case, call: &gw_types::Call) -> gw_golden::Call {
    gw_golden::Call {
        op: case.operation().into(),
        alias: call.alias.to_string(),
        family: call.family.0.into(),
        upstream_model: call.upstream_model.to_string(),
        stream: call.stream,
        tokens: Some(gw_golden::TokenCall {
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

fn subject(case: &Case, replies: &[Reply]) -> Result<Observed, String> {
    let target = target(case);
    let translator = Responses::new(target.family, operation(case)).ok_or("no translator")?;
    let text = JsonText::client(case.request.body.clone().into()).map_err(|e| e.to_string())?;
    let head;
    let reply = match replies {
        [] => None,
        [Reply::Fail(_)] => None,
        [Reply::Answer { status, headers, chunks, end }] => {
            head = ReplyHead { status: *status, headers: headers.clone() };
            let end = if *end == case::End::Clean { End::Clean } else { End::Broken };
            Some((&head, &**chunks, end))
        }
        _ => return Err("more than one send".into()),
    };
    let request_id = ("x-request-id".to_owned(), "0123456789abcdef0123456789abcdef".to_owned());
    let seen = match run(translator, &target, text, reply) {
        Ok(seen) => seen,
        Err(error) => {
            let rendered = render(&error, Dialect::OpenAi);
            let mut headers = vec![("content-type".into(), "application/json".into()), request_id];
            if operation(case) == Operation::Compact {
                headers.push(("x-should-retry".into(), "false".into()));
            }
            return Ok(Observed {
                provider: Some(Vec::new()),
                response: Some(case::Response {
                    status: rendered.status,
                    headers,
                    body: rendered.body.to_vec(),
                    clean: true,
                }),
                attempts: Some(Vec::new()),
            });
        }
    };
    let provider = Some(vec![case::Sent {
        method: "POST".into(),
        url: seen.url,
        headers: seen.headers,
        body: seen.body.to_vec(),
    }]);
    if unscripted(case) {
        let Some(recorded) = case.attempts.first() else { return Ok(Observed::default()) };
        let call = admitted(case, &seen.call);
        let held = price(seen.call.prompt_tokens, seen.call.completion_tokens);
        let attempt = Attempt { call, held, ..recorded.clone() };
        return Ok(Observed { provider: None, response: None, attempts: Some(vec![attempt]) });
    }
    let Some(answer) = seen.answer else {
        // The provider client makes this error. Its own fixtures cover the text.
        return Ok(Observed { provider, response: None, attempts: None });
    };
    let price =
        |prompt: u64, completion: u64| Some(u128::from(prompt) * 3 + u128::from(completion) * 15);
    let call = seen.call;
    let (proof, charged) = match answer.outcome.proof {
        Proof::Final(usage) => (
            gw_golden::Proof::Final { prompt: usage.prompt, completion: usage.completion },
            price(usage.prompt, usage.completion),
        ),
        Proof::Unknown => (gw_golden::Proof::Unknown, None),
        other => return Err(format!("{other:?}")),
    };
    let state = match answer.outcome.state {
        State::Complete => "complete",
        State::Failed => "failed",
        State::Interrupted => "interrupted",
        State::Incomplete => "incomplete",
    };
    let attempt = Attempt {
        held: price(call.prompt_tokens, call.completion_tokens),
        call: admitted(case, &call),
        outcome: Some(gw_golden::Outcome {
            state: state.into(),
            status: answer.outcome.status,
            proof,
        }),
        charged,
    };
    let mut headers = answer.headers;
    if operation(case) == Operation::Compact && answer.status >= 400 {
        // The server adds it to every error on this path.
        headers.retain(|(name, _)| name != "x-should-retry");
        headers.push(("x-should-retry".into(), "false".into()));
    }
    if answer.error.is_some() {
        headers.push(("content-type".into(), "application/json".into()));
    }
    headers.push(request_id);
    Ok(Observed {
        provider,
        response: Some(case::Response {
            status: answer.status,
            headers,
            body: answer.body,
            clean: answer.clean,
        }),
        attempts: Some(if case.accounting == Accounting::None {
            Vec::new()
        } else {
            vec![attempt]
        }),
    })
}

/// The corpus. `GW_GOLDEN` can name another copy with the same layout.
fn root() -> PathBuf {
    std::env::var_os("GW_GOLDEN")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"), PathBuf::from)
}

#[test]
fn recorded_cases() {
    let root = root();
    let filter = std::env::var("GOLDEN").unwrap_or_else(|_| "*".into());
    let mut cases = Vec::new();
    for (family, op) in PAIRS {
        let op = match op {
            Operation::Compact => "compact",
            Operation::InputTokens => "input_tokens",
            _ => "responses",
        };
        let Family(family) = family;
        cases.extend(load_all(&root.join("corpus"), &format!("{family}/{op}/*")).unwrap());
    }
    cases.retain(|case| gw_golden::glob(&filter, &case.id));
    let total = cases.len();
    let mut skipped = BTreeMap::<String, usize>::new();
    cases.retain(|case| {
        let skip = elsewhere(case);
        if skip {
            *skipped.entry(case.family().to_owned()).or_default() += 1;
        }
        !skip
    });
    // Rulings 3.3 and 3.5 of PORT_MAP.md: repeated keys and deep nesting are refused before a
    // translator runs. Python accepts them.
    let mut ruled = Vec::new();
    cases.retain(|case| {
        let reads = JsonText::client(case.request.body.clone().into()).is_ok();
        if !reads {
            ruled.push(case.id.clone());
        }
        reads
    });
    // A bad event shares its chunk with a good one, and Python drops the good one. Cut anywhere
    // else, Python hands it over, and so does this crate at every cut.
    let cut = [
        "openai_compatible_responses/responses/stream/bad-utf8",
        "openai_compatible_responses/responses/hosted/customer-responses-stream-rejects-ambiguous-or-non-text-events.11",
    ];
    let dependent: Vec<&Case> = cases.iter().filter(|case| cut.contains(&&*case.id)).collect();
    assert!(dependent.iter().all(|case| case.split_sensitive != Sensitive::No));
    let dependent = dependent.len();
    cases.retain(|case| !cut.contains(&&*case.id));
    let unscripted = cases.iter().filter(|case| unscripted(case)).count();
    println!("{unscripted} recorded without a provider reply: only their call is compared");
    for case in &mut cases {
        // The pipeline makes this header from the settled amount.
        case.response.headers.retain(|(name, _)| name != "x-litellm-response-cost");
    }
    println!("ruled: {ruled:?}, depends on the cut: {dependent}");
    let report = replay(&cases, &mut subject, &Rulings::default(), &Options::default());
    println!("{total} recorded, refused outside the translator: {skipped:?}\n{}", report.text(4));
    assert!(report.passed());
}
