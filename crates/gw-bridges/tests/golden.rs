//! Replays the recorded cases of both bridges, with the native Chat translators behind them.
//!
//! This file plays the part of the pipeline around the bridges: the reply contract, error
//! bodies and the short read after a broken conversion. Cases about keys, grants, budgets and
//! headers belong to the pipeline and are listed in `ELSEWHERE`.

use gw_bridges::google::{
    Method, Route, count_reply, count_tokens, credential, google_to_chat, route, supported,
};
use gw_bridges::{Broken, Client, Convert, messages_error, messages_to_chat, require_preserved};
use gw_golden::case::{Accounting, Attempt, Case, End, Outcome as Settled, Reply, Response, Sent};
use gw_golden::{Observed, Options, Rulings, TokenCall, load_all, replay};
use gw_prov_claude_chat::AnthropicChat;
use gw_prov_gemini::{Chat, Host};
use gw_prov_openai::OpenAiChat;
use gw_types::{
    ApiRequest, AuthStyle, Clock, Destination, Dialect, Family, GatewayError, HttpRequest,
    JsonText, Operation, Outcome, Prepared, Proof, Rendered, ReplyHead, Secret, State, Target,
    Translator, Value, render,
};
use gw_wire::contract::{ReplyContract, Verdict, declares_tools, violation_error};
use gw_wire::observe::{Ending, UsageObserver};
use gw_wire::sse::SseEvents;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// Keys, budgets and header rules.
const ELSEWHERE: [&str; 7] = [
    "/header/",
    "/refusal/budget",
    "/refusal/wrong-key",
    "/refusal/bearer",
    "/refusal/alias-unknown",
    "/limits/",
    "/tool-rules/",
];

struct Fixed(i64);

impl Clock for Fixed {
    fn mono(&self) -> Duration {
        Duration::ZERO
    }
    fn wall(&self) -> f64 {
        self.0 as f64
    }
}

fn setting<'a>(case: &'a Case, name: &str) -> &'a str {
    case.env.iter().find(|(key, _)| key == name).map_or("", |(_, value)| value)
}

fn target(case: &Case) -> (Target, Option<Box<dyn Translator>>) {
    let models = JsonText::client(setting(case, "FORGEBENCH_GATEWAY_MODELS").to_owned().into());
    let models = models.unwrap().value();
    let (family, model) =
        models.get("public-alias").and_then(Value::as_str).unwrap().split_once('/').unwrap();
    let (family, key, chat): (_, _, Option<Box<dyn Translator>>) = match family {
        "openai" => {
            ("openai", "OPENAI_API_KEY", OpenAiChat::new("openai").map(|c| Box::new(c) as _))
        }
        "anthropic" => {
            let chat = AnthropicChat::new(Arc::new(Fixed(case.now)));
            ("anthropic", "ANTHROPIC_API_KEY", Some(Box::new(chat)))
        }
        "gemini" => ("gemini", "GEMINI_API_KEY", Some(Box::new(Chat::new(Host::Developer)))),
        "vertex" => ("vertex", "VERTEX_ACCESS_TOKEN", Some(Box::new(Chat::new(Host::Vertex)))),
        "vertex_express" => {
            let chat = Chat::new(Host::Express);
            ("vertex_express", "VERTEX_EXPRESS_API_KEY", Some(Box::new(chat)))
        }
        _ => ("other", "", None),
    };
    let destination = if family == "vertex" {
        Destination::Vertex {
            project: setting(case, "VERTEX_PROJECT").into(),
            location: setting(case, "VERTEX_LOCATION").into(),
        }
    } else {
        Destination::Fixed
    };
    let target = Target {
        family: Family(family),
        model: model.into(),
        key: Secret::new(setting(case, key)),
        destination,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    };
    (target, chat)
}

/// One request on its way through.
struct Run<'a> {
    case: &'a Case,
    google: bool,
    family: &'static str,
}

impl Run<'_> {
    /// The request ID is not ours.
    fn response(&self, status: u16, mime: &str, body: Vec<u8>) -> Response {
        let mut headers = vec![("content-type".to_owned(), mime.to_owned())];
        for name in ["x-request-id", "request-id"] {
            if gw_golden::case::header(&self.case.response.headers, name).is_some() {
                headers.push((name.to_owned(), "0".repeat(32)));
            }
        }
        Response { status, headers, body, clean: true }
    }

    fn refused(&self, error: &GatewayError) -> Response {
        let Rendered { status, headers, body } =
            if self.google { render(error, Dialect::Google) } else { messages_error(error) };
        let mut response = self.response(status, "application/json", body.to_vec());
        response.headers.extend(headers.into_iter().map(|(name, value)| (name.to_owned(), value)));
        response
    }

    fn unsent(&self, error: &GatewayError) -> Observed {
        Observed {
            provider: Some(Vec::new()),
            response: Some(self.refused(error)),
            attempts: Some(Vec::new()),
        }
    }

    fn stream(
        &self,
        prepared: Prepared,
        head: &ReplyHead,
        tools: bool,
        chunks: &[Vec<u8>],
        end: End,
    ) -> (Response, Outcome) {
        let client = if self.google { Client::Google } else { Client::Messages(None) };
        let mut convert = client.converter("public-alias");
        let mut stage = prepared.reply.stream(head);
        // Only the OpenAI translator is held to the contract, which keeps its first events back.
        let holds = self.family == "openai";
        let mut contract = ReplyContract::new(tools);
        let mut observer = UsageObserver::new(Operation::Chat, Family(self.family)).unwrap();
        let mut opened = false;
        let mut out = String::new();
        let done =
            |out: String| self.response(200, "text/event-stream; charset=utf-8", out.into_bytes());
        let refused = |error: &GatewayError, status| {
            let failed = Outcome { state: State::Failed, status, proof: error.proof };
            (self.refused(error), failed)
        };
        for (i, chunk) in chunks.iter().enumerate() {
            let mut chat = Vec::new();
            let result = stage.feed(chunk, &mut chat);
            observer.feed(&chat).unwrap();
            opened |= !chat.is_empty();
            let mut sent = Vec::new();
            if holds {
                let mut rejected = false;
                // One event at a time, so that the verdict doesn't depend on the cut.
                SseEvents::new()
                    .feed(&chat, |frame| {
                        rejected |= contract.feed(frame.raw, &mut sent) == Verdict::Reject;
                    })
                    .unwrap();
                if rejected {
                    let error = violation_error();
                    return refused(&error, error.status);
                }
                opened = contract.released();
            } else {
                sent = chat;
            }
            if let Err(broken) = convert.feed(&sent, &mut out) {
                convert.failure(&mut out);
                if broken == Broken::ReadTail && end == End::Clean {
                    let mut rest = chunks.iter().skip(i + 1);
                    let read = rest.try_for_each(|chunk| stage.feed(chunk, &mut Vec::new()));
                    if let Ok(outcome) = read.and_then(|()| stage.finish(&mut Vec::new())) {
                        return (done(out), outcome);
                    }
                }
                return (done(out), observer.end(Ending::Cancelled).outcome(Some(200)));
            }
            if let Err(error) = result {
                if !opened {
                    return refused(&error, error.status);
                }
                convert.failure(&mut out);
                return (done(out), observer.end(Ending::Cancelled).outcome(Some(200)));
            }
        }
        let (mut chat, mut sent) = (Vec::new(), Vec::new());
        let result = match end {
            End::Clean => stage.finish(&mut chat),
            End::Idle => Err(GatewayError::transport("ReadTimeout: Provider stream idle timeout")),
            End::Cut => Err(GatewayError::transport("RemoteProtocolError: peer closed connection")),
        };
        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) if !opened => return refused(&error, error.status),
            Err(_) => {
                convert.failure(&mut out);
                let ending = if holds { Ending::Broken } else { Ending::Cancelled };
                return (done(out), observer.end(ending).outcome(Some(200)));
            }
        };
        if holds {
            contract.feed(&chat, &mut sent);
            contract.finish(&mut sent);
        } else {
            sent = chat;
        }
        if convert.feed(&sent, &mut out).and_then(|()| convert.finish(&mut out)).is_err() {
            convert.failure(&mut out);
        }
        (done(out), outcome)
    }

    fn buffered(&self, prepared: Prepared, head: &ReplyHead, body: Vec<u8>) -> (Response, Outcome) {
        let outcome = |error: &GatewayError| match error.proof {
            Proof::Final(_) => {
                Outcome { state: State::Complete, status: Some(200), proof: error.proof }
            }
            proof => Outcome { state: State::Failed, status: error.status, proof },
        };
        let reply = match prepared.reply.buffered(head, body.into()) {
            Ok(reply) => reply,
            Err(error) => return (self.refused(&error), outcome(&error)),
        };
        let client = if self.google { Client::Google } else { Client::Messages(None) };
        let convert: Box<dyn Convert> = client.converter("public-alias");
        let response = match convert.buffered(&reply.body) {
            Ok(body) => self.response(200, "application/json", body.into_bytes()),
            Err(error) => self.refused(&error),
        };
        (response, reply.outcome)
    }
}

fn settled(outcome: Outcome) -> Settled {
    Settled {
        state: format!("{:?}", outcome.state).to_lowercase(),
        status: outcome.status,
        proof: match outcome.proof {
            Proof::Final(u) => {
                gw_golden::Proof::Final { prompt: u.prompt, completion: u.completion }
            }
            Proof::Unsent => gw_golden::Proof::Unsent,
            _ => gw_golden::Proof::Unknown,
        },
    }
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

/// Give invented call IDs in a provider request the names that the recording uses. The replayer
/// does this for responses only.
fn named_ids(case: &Case, body: &[u8]) -> Vec<u8> {
    let expected = case.provider.first().map_or(&[][..], |sent| &sent.expect.body);
    let expected = String::from_utf8_lossy(expected);
    let mut names: Vec<&str> = Vec::new();
    for part in expected.split("call_<gen:").skip(1) {
        let name = part.split_once('>').unwrap().0;
        if !names.contains(&name) {
            names.push(name);
        }
    }
    let mut body = String::from_utf8(body.to_vec()).unwrap();
    let is_id = |id: &str| id.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c));
    for name in names {
        let ids = body.match_indices("call_").filter_map(|(at, _)| body.get(at + 5..at + 29));
        if let Some(id) = ids.into_iter().find(|id| is_id(id)).map(str::to_owned) {
            body = body.replace(&id, &format!("<gen:{name}>"));
        }
    }
    body.into_bytes()
}

/// Differences of the OpenAI translator, reported in INTERFACE_NOTES.md. The test fails once
/// one of them is gone.
const OPENAI_TRANSLATOR: [&str; 4] = [
    "openai/google_generate_content/field/signed-text",
    "openai/google_stream_generate_content/field/signed-text",
    "openai/messages_via_chat/reply/tool-bad-arguments-body",
    "openai/messages_via_chat/reply/tool-body",
];

/// The Chat request, or the finished answer.
fn convert(run: &Run<'_>, target: &Target) -> Result<ApiRequest, Observed> {
    let case = run.case;
    let refuse = |error: GatewayError| run.unsent(&error);
    let (path, query) = match case.request.path.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (&*case.request.path, None),
    };
    let body = case.request.body.clone();
    if !run.google {
        let text = JsonText::client(body.into())
            .map_err(|_| refuse(GatewayError::request("Expected JSON")))?;
        let request = ApiRequest {
            op: Operation::Messages,
            alias: "public-alias".into(),
            stream: false,
            text,
            upload: None,
            headers: Vec::new(),
        };
        return messages_to_chat(&request).map_err(refuse);
    }
    let request = HttpRequest {
        method: case.request.method.clone(),
        path: path.into(),
        query: query.map(str::to_owned),
        headers: case.request.headers.iter().map(|(n, v)| (n.clone(), v.clone().into())).collect(),
        body: body.clone().into(),
        peer: ([127, 0, 0, 1], 1).into(),
    };
    credential(&request).map_err(refuse)?;
    let Some(Route::Call(method, alias)) = route("POST", path) else { panic!("{path}") };
    let text = JsonText::client(body.into())
        .map_err(|_| refuse(GatewayError::request("Expected JSON")))?;
    let chat = google_to_chat(method, &alias, query, &text).map_err(refuse)?;
    // The catalog belongs to the configuration. All of these models are in it.
    if !supported(&alias, target.family.0, &target.model, |_, _| true) {
        return Err(refuse(GatewayError::not_found("Model is not configured")));
    }
    if method == Method::Count {
        let (tokens, _) = count_tokens(&chat).map_err(refuse)?;
        return Err(Observed {
            provider: Some(Vec::new()),
            response: Some(run.response(200, "application/json", count_reply(tokens).into())),
            attempts: Some(Vec::new()),
        });
    }
    Ok(chat)
}

fn run(case: &Case, replies: &[Reply]) -> Result<Observed, String> {
    let (target, translator) = target(case);
    let google = case.operation().starts_with("google_");
    let run = Run { case, google, family: target.family.0 };
    let chat = match convert(&run, &target) {
        Ok(chat) => chat,
        Err(answer) => return Ok(answer),
    };
    let translator = translator.ok_or("no translator")?;
    let prepared = match translator.prepare(&chat, &target) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(run.unsent(&error)),
    };
    if !run.google
        && let Err(error) = require_preserved(&chat.text, &prepared.out.body)
    {
        return Ok(run.unsent(&error));
    }
    let key = target.key.expose();
    let mut headers: Vec<(String, String)> =
        prepared.out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    headers.push(match prepared.out.auth {
        AuthStyle::XApiKey => ("x-api-key".into(), key.into()),
        AuthStyle::GoogApiKey => ("x-goog-api-key".into(), key.into()),
        _ => ("authorization".into(), format!("Bearer {key}")),
    });
    let sent = Sent {
        method: "POST".into(),
        url: prepared.out.url.clone(),
        headers,
        body: named_ids(case, &prepared.out.body.to_bytes()),
    };
    let call = call(&prepared.call);
    let tools = declares_tools(&chat.text.value());
    let (response, outcome) = match replies {
        [Reply::Answer { status: 200, headers, chunks, end }] => {
            let head = ReplyHead { status: 200, headers: headers.clone() };
            if chat.stream {
                let (response, outcome) = run.stream(prepared, &head, tools, chunks, *end);
                (Some(response), Some(outcome))
            } else {
                let (response, outcome) = run.buffered(prepared, &head, chunks.concat());
                (Some(response), Some(outcome))
            }
        }
        // The provider client reads error statuses. Only its text is unknown here, and no client
        // of these bridges may see it.
        [Reply::Answer { status, headers, .. }] => {
            let status = if (300..400).contains(status) { 502 } else { *status };
            let mut error = GatewayError::provider(status, "never shown");
            error.retry_after = gw_golden::case::header(headers, "retry-after").map(str::to_owned);
            (Some(run.refused(&error)), None)
        }
        _ => (None, None),
    };
    let expected = case.attempts.first();
    let unsent = matches!(replies, [Reply::Fail(kind)] if kind.starts_with("connect"));
    let attempt = Attempt {
        call,
        held: expected.and_then(|a| a.held),
        outcome: outcome.map(settled).or_else(|| {
            let seen = expected.and_then(|a| a.outcome.clone())?;
            let proof = if unsent { gw_golden::Proof::Unsent } else { seen.proof.clone() };
            Some(Settled { proof, ..seen })
        }),
        charged: expected.and_then(|a| if unsent { a.held.map(|_| 0) } else { a.charged }),
    };
    let none = case.accounting == Accounting::None;
    Ok(Observed {
        provider: Some(vec![sent]),
        response,
        attempts: Some(if none { Vec::new() } else { vec![attempt] }),
    })
}

#[test]
fn every_recorded_case() {
    let root = std::env::var_os("GW_GOLDEN")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden"), PathBuf::from);
    let rulings = Rulings::load(&root.join("rulings.toml")).unwrap();
    let mut failed = std::collections::BTreeSet::new();
    for operation in [
        "messages_via_chat",
        "google_generate_content",
        "google_stream_generate_content",
        "google_count_tokens",
    ] {
        let all = load_all(&root.join("corpus"), &format!("*/{operation}/*")).unwrap();
        let recorded = all.len();
        let cases: Vec<Case> = all
            .into_iter()
            .filter(|case| !ELSEWHERE.iter().any(|part| case.id.contains(part)))
            .collect();
        let report = replay(&cases, &mut run, &rulings, &Options::default());
        println!("{operation}: {recorded} recorded, {} replayed", cases.len());
        println!("{}", report.text(3));
        failed.extend(report.findings.into_iter().map(|finding| finding.case));
    }
    assert_eq!(failed.iter().map(|id| &**id).collect::<Vec<_>>(), OPENAI_TRANSLATOR);
}
