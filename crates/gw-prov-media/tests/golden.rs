//! Replays the recorded cases of `gw-golden` for every pair of this crate.
//!
//! The parts of the gateway around a translator are played by the few lines in `Media::pipeline`.
//! Prices, grants and budgets belong to other crates, and so do failed connections: such cases
//! are compared as far as this crate takes part, and counted.
#![allow(clippy::unwrap_used)]

use bytes::Bytes;
use gw_golden::{
    Attempt, Call, Case, Exceptions, Observed, Options, Outcome, Proof, Reply, Response,
};
use gw_golden::{case::End, load_all, replay};
use gw_prov_media::{PAIRS, Settings, quantity, register, upload};
use gw_types::{
    ApiRequest, AuthStyle, Destination, Dialect, Family, GatewayError, JsonText, Operation,
    Registry, ReplyHead, Secret, State, Target, UnitKind, render,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn operation(name: &str) -> Operation {
    match name {
        "image_generations" => Operation::ImageGenerations,
        "image_edits" => Operation::ImageEdits,
        "speech" => Operation::Speech,
        "translations" => Operation::Translations,
        _ => Operation::Transcriptions,
    }
}

/// The pipeline refuses fields that could change the route, before any translator.
const ROUTING: &str = "Routing is configured by the gateway operator";

#[derive(Default)]
struct Counts {
    elsewhere: Vec<String>,
    refused_earlier: usize,
    no_reply: usize,
    unscripted: usize,
}

fn failed(error: &GatewayError) -> Response {
    let shown = render(error, Dialect::OpenAi);
    let mut headers: Vec<_> =
        shown.headers.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect();
    headers.push(("content-type".into(), "application/json".into()));
    response(shown.status, headers, shown.body.to_vec())
}

fn response(status: u16, mut headers: Vec<(String, String)>, body: Vec<u8>) -> Response {
    headers.push(("content-length".into(), body.len().to_string()));
    headers.push(("x-request-id".into(), "0123456789abcdef0123456789abcdef".into()));
    Response { status, headers, body, clean: true }
}

fn env<'a>(case: &'a Case, name: &str) -> Option<&'a str> {
    case.env.iter().find(|(key, _)| key == name).map(|(_, value)| &**value)
}

/// The request as the pipeline hands it over, with the route its alias names.
fn pipeline(case: &Case, op: Operation) -> Result<(ApiRequest, String), GatewayError> {
    let body = Bytes::from(case.request.body.clone());
    let kind = gw_golden::case::header(&case.request.headers, "content-type").unwrap_or_default();
    let form = match op {
        Operation::ImageEdits => Some(upload::images(kind.as_bytes(), &body)?),
        Operation::Transcriptions | Operation::Translations => {
            Some(upload::audio(kind.as_bytes(), &body, upload::MAX_AUDIO_BYTES)?)
        }
        _ => None,
    };
    let text = if form.is_some() { Bytes::from_static(b"{}") } else { body };
    let text = JsonText::client(text).map_err(|_| GatewayError::request("Expected JSON"))?;
    let alias = match &form {
        Some(form) => upload::alias(form).map(str::to_owned),
        None => text.member_value("model").and_then(|v| v.as_str().map(str::to_owned)),
    };
    let alias = alias.ok_or_else(|| GatewayError::request("Expected a model"))?;
    let models = env(case, "FORGEBENCH_GATEWAY_MODELS").unwrap().to_owned();
    let models = JsonText::client(models.into()).unwrap();
    let route = models.member_value(&alias).and_then(|v| v.as_str().map(str::to_owned));
    let Some(route) = route else {
        let mut error = GatewayError::not_found("Model is not configured");
        error.param = Some("model");
        error.code = Some("model_not_found".into());
        return Err(error);
    };
    let stream = text.member_value("stream").and_then(|v| v.as_bool()) == Some(true);
    let request =
        ApiRequest { op, alias: alias.into(), stream, text, upload: form, headers: Vec::new() };
    Ok((request, route))
}

fn units(kind: UnitKind) -> &'static str {
    match kind {
        UnitKind::Images => "images",
        UnitKind::Characters => "characters",
        UnitKind::AudioSeconds => "audio_seconds",
        _ => "",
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

fn run(case: &Case, replies: &[Reply], counts: &mut Counts) -> Result<Observed, String> {
    let op = operation(case.operation());
    let metered = case.accounting != gw_golden::case::Accounting::None;
    let refused = |error: &GatewayError| Observed {
        provider: Some(Vec::new()),
        response: Some(failed(error)),
        attempts: Some(Vec::new()),
    };
    if String::from_utf8_lossy(&case.response.body).contains(ROUTING) {
        counts.elsewhere.push(case.id.clone());
        return Ok(Observed::default());
    }
    let (request, route) = match pipeline(case, op) {
        Ok(found) => found,
        Err(error) => return Ok(refused(&error)),
    };
    let (family, model) = route.split_once('/').ok_or("no family")?;
    let family = PAIRS.iter().find(|(f, _)| *f == family).ok_or("unknown family")?.0;
    let key = env(case, &format!("{}_API_KEY", family.to_uppercase())).ok_or("no key")?;
    let target = Target {
        family: Family(family),
        model: model.to_owned(),
        key: Secret::new(key),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(5),
        replicas: Vec::new(),
    };
    let mut table = Registry::new();
    let settings = Settings { metered, ..Settings::default() };
    assert!(register(&mut table, settings));
    let translator = table.get(target.family, op).ok_or("no translator")?;
    let size = quantity(&request, settings.max_audio_seconds);
    let call = |size: &gw_prov_media::Quantity| Call {
        op: case.operation().to_owned(),
        alias: request.alias.to_string(),
        family: family.to_owned(),
        upstream_model: model.to_owned(),
        stream: false,
        tokens: None,
        units: Some((units(size.kind).to_owned(), size.exact.clone())),
    };
    let prepared = match translator.prepare(&request, &target) {
        Ok(prepared) => prepared,
        Err(error) => {
            let mut seen = refused(&error);
            if let [attempt] = &case.attempts[..] {
                // Python had admitted the call already. We refuse before that.
                let size = size.map_err(|e| e.to_string())?;
                if attempt.call != call(&size)
                    || attempt.outcome.as_ref().is_none_or(|o| o.state != "failed")
                {
                    return Err("the refused call differs".into());
                }
                counts.refused_earlier += 1;
                seen.attempts = None;
            }
            return Ok(seen);
        }
    };
    if case.provider.is_empty() && !unscripted(case) {
        // A grant, a price or a budget refused it.
        counts.elsewhere.push(case.id.clone());
        return Ok(Observed::default());
    }

    let mut headers: Vec<(String, String)> =
        prepared.out.headers.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect();
    if !headers.iter().any(|(name, _)| name == "accept") {
        headers.push(("accept".into(), "*/*".into()));
    }
    headers.push(match prepared.out.auth {
        AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
        AuthStyle::DeepgramToken => ("authorization".into(), format!("Token {key}")),
        AuthStyle::XiApiKey => ("xi-api-key".into(), key.into()),
        other => return Err(format!("{other:?}")),
    });
    let provider = (!unscripted(case)).then(|| {
        vec![gw_golden::Sent {
            method: "POST".into(),
            url: prepared.out.url.clone(),
            headers,
            body: prepared.out.body.to_bytes().to_vec(),
        }]
    });
    let mut call = call(&size.map_err(|e| e.to_string())?);
    // The translator's own size, except for the fraction that `Call` can't hold.
    let (kind, count) = prepared.call.units.ok_or("no size")?;
    if kind != UnitKind::AudioSeconds {
        call.units = Some((units(kind).to_owned(), count.to_string()));
    }

    // The policy of the recorder: 7 for each character of speech.
    let policy = case.accounting == gw_golden::case::Accounting::Policy;
    let held = policy.then(|| u128::from(count) * 7);
    if unscripted(case) {
        counts.unscripted += 1;
        let attempts = case.attempts.first().map(|seen| Attempt { call, held, ..seen.clone() });
        return Ok(Observed {
            attempts: Some(attempts.into_iter().collect()),
            ..Observed::default()
        });
    }
    let (status, headers, chunks, end) = match &replies[0] {
        Reply::Answer { status, headers, chunks, end } => (*status, headers, chunks, *end),
        Reply::Fail(_) => {
            counts.no_reply += 1;
            return Ok(Observed { provider, ..Observed::default() });
        }
    };
    if end != End::Clean {
        counts.no_reply += 1;
        return Ok(Observed { provider, ..Observed::default() });
    }
    let body = chunks.concat();
    let result = if (200..300).contains(&status) {
        let head = ReplyHead { status, headers: headers.clone() };
        prepared.reply.buffered(&head, body.into())
    } else {
        Err(gw_http_client::provider_error(status, headers, &body, [key]))
    };
    let (shown, outcome) = match result {
        Ok(reply) => {
            let headers = vec![("content-type".into(), reply.mime.to_owned())];
            (response(reply.status, headers, reply.body.to_vec()), reply.outcome)
        }
        Err(error) => {
            let status = Some(error.http_status());
            let outcome = gw_types::Outcome { state: State::Failed, status, proof: error.proof };
            (failed(&error), outcome)
        }
    };
    let proof = match outcome.proof {
        gw_types::Proof::FinalUnits(n) => Proof::FinalUnits(n.to_string()),
        gw_types::Proof::Unknown => Proof::Unknown,
        other => return Err(format!("{other:?}")),
    };
    let attempt = Attempt {
        call,
        held,
        charged: held.filter(|_| matches!(proof, Proof::FinalUnits(_))),
        outcome: Some(Outcome {
            state: if outcome.state == State::Complete { "complete" } else { "failed" }.into(),
            status: outcome.status,
            proof,
        }),
    };
    let attempts = Some(if metered { vec![attempt] } else { Vec::new() });
    Ok(Observed { provider, response: Some(shown), attempts })
}

/// The corpus. `GW_GOLDEN` can name another copy with the same layout.
fn root() -> PathBuf {
    std::env::var_os("GW_GOLDEN")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"), PathBuf::from)
}

#[test]
fn golden() {
    let corpus = root().join("corpus");
    let exceptions = Exceptions::load(&corpus.join("../exceptions.toml")).unwrap().without_runner();
    let mut failures = 0;
    for (family, op) in PAIRS {
        let name = match op {
            Operation::ImageGenerations => "image_generations",
            Operation::ImageEdits => "image_edits",
            Operation::Speech => "speech",
            Operation::Translations => "translations",
            _ => "transcriptions",
        };
        let cases = load_all(&corpus, &format!("{family}/{name}/*")).unwrap();
        assert!(!cases.is_empty() || std::env::var_os("GW_GOLDEN").is_some());
        let mut counts = Counts::default();
        let mut subject = |case: &Case, replies: &[Reply]| run(case, replies, &mut counts);
        let report = replay(&cases, &mut subject, &exceptions, &Options::default());
        println!("== {family}/{name}\n{}", report.text(4));
        println!(
            "Refused before admission instead of after: {}. No reply to read: {}. Recorded \
             without a reply: {}. Refused by another crate: {:?}\n",
            counts.refused_earlier, counts.no_reply, counts.unscripted, counts.elsewhere
        );
        failures += report.failed;
    }
    assert_eq!(failures, 0);
}
