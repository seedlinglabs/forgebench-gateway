//! The gateway around a translator, as far as the tests need it: Python's stages before and
//! after `providers/*.py`, without a network, a budget or a policy.

#![allow(dead_code)]

use gw_golden::case::{Accounting, End, Headers};
use gw_golden::{Attempt, Call, Case, Observed, Reply, Response, Sent};
use gw_types::{
    ApiRequest, AuthStyle, Destination, Dialect, Family, GatewayError, JsonText, Operation,
    Outbound, Outcome, Prepared, Proof, PyStyle, Registry, ReplyHead, Secret, State, Target, Value,
    py_dumps, render,
};
use gw_wire::observe::{Ending, Evidence, UsageObserver};
use gw_wire::sse::SseEvents;
use std::time::Duration;

/// What the client gets.
#[derive(Debug, Default)]
pub struct Answer {
    pub status: u16,
    pub headers: Headers,
    pub body: Vec<u8>,
    /// False if the connection was broken off.
    pub clean: bool,
    pub outcome: Option<Outcome>,
}

pub fn registry() -> Registry {
    let mut table = Registry::new();
    assert!(gw_prov_cloud::register(&mut table));
    table
}

/// Signed Gemini turns, made fit for another provider. The gateway does this for OpenAI, Azure,
/// Anthropic and Mistral before any translator sees them.
fn portable(request: ApiRequest, family: Family) -> Result<ApiRequest, GatewayError> {
    let messages = request.text.member_value("messages");
    let messages = messages.as_ref().and_then(Value::as_array).unwrap_or_default();
    if family != Family("azure") {
        return Ok(request);
    }
    let Some(history) = gw_prov_gemini::portable_history(messages)? else { return Ok(request) };
    let mut body = request.text.value();
    body.set("messages", Value::Array(history));
    let body = py_dumps(&body, PyStyle::CompactUnicode).unwrap();
    Ok(ApiRequest { text: JsonText::client(body.into()).unwrap(), ..request })
}

/// Parse a client's body. Correlation fields never reach a translator.
pub fn request(body: &[u8]) -> Result<ApiRequest, GatewayError> {
    let refuse = |_| GatewayError::request("Expected JSON");
    let mut text = JsonText::client(body.to_vec().into()).map_err(refuse)?;
    if ["source", "trace_id"].iter().any(|name| text.member(name).is_some()) {
        let mut value = text.value();
        for name in ["source", "trace_id"] {
            if value.remove(name).is_some_and(|v| !v.is_null() && v.as_str().is_none()) {
                return Err(GatewayError::request(format!("Expected a string for {name}")));
            }
        }
        let clean = py_dumps(&value, PyStyle::CompactUnicode).unwrap();
        text = JsonText::client(clean.into()).unwrap();
    }
    let alias = text.member_value("model");
    let Some(alias) = alias.as_ref().and_then(Value::as_str) else {
        return Err(GatewayError::request("Expected a model"));
    };
    Ok(ApiRequest {
        op: Operation::Chat,
        alias: alias.into(),
        stream: text.member_value("stream") == Some(Value::Bool(true)),
        text,
        upload: None,
        headers: Vec::new(),
    })
}

/// The headers a provider gets, credential included.
pub fn provider_headers(out: &Outbound, target: &Target) -> Headers {
    let mut headers: Headers =
        out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    let key = target.key.expose();
    headers.push(match out.auth {
        // Until gw-types has a style for it. See INTERFACE_NOTES.md.
        AuthStyle::ApiKey => ("api-key".into(), key.into()),
        AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
        other => panic!("unexpected credential style {other:?}"),
    });
    headers
}

pub fn refusal(error: &GatewayError) -> Answer {
    let shown = render(error, Dialect::OpenAi);
    let mut headers: Headers = vec![("content-type".into(), "application/json".into())];
    headers.extend(shown.headers.into_iter().map(|(n, v)| (n.to_owned(), v)));
    Answer {
        status: shown.status,
        headers,
        body: shown.body.to_vec(),
        clean: true,
        outcome: Some(Outcome { state: State::Failed, status: error.status, proof: error.proof }),
    }
}

/// The error of the HTTP client when a body doesn't end by itself.
fn lost(end: End) -> GatewayError {
    // Python has no status here. gw-http-client says 502.
    let message = match end {
        End::Idle => "ReadTimeout: Provider stream idle timeout",
        _ => "RemoteProtocolError: peer closed connection without sending complete message body",
    };
    GatewayError { status: None, ..GatewayError::reply_rejected(message) }
}

pub fn buffered(prepared: Prepared, chunks: &[Vec<u8>], end: End) -> Answer {
    let head = ReplyHead { status: 200, headers: Vec::new() };
    let result = match end {
        End::Clean => prepared.reply.buffered(&head, chunks.concat().into()),
        _ => Err(lost(End::Cut)),
    };
    match result {
        Ok(reply) => Answer {
            status: reply.status,
            headers: vec![("content-type".into(), reply.mime.into())],
            body: reply.body.to_vec(),
            clean: true,
            outcome: Some(reply.outcome),
        },
        Err(error) => {
            let mut answer = refusal(&error);
            // The provider answered and is paid, though nobody can read it.
            if let Some(outcome) = &mut answer.outcome
                && error.message == "Upstream response could not be encoded as JSON"
            {
                (outcome.state, outcome.status) = (State::Complete, Some(200));
            }
            answer
        }
    }
}

/// Run a stream. `hide_usage` is what the client didn't ask for.
pub fn stream(prepared: Prepared, chunks: &[Vec<u8>], end: End, hide_usage: bool) -> Answer {
    let family = prepared.call.family;
    let head = ReplyHead { status: 200, headers: Vec::new() };
    let mut stage = prepared.reply.stream(&head);
    let mut observer = UsageObserver::new(Operation::Chat, family).unwrap();
    let mut all = Vec::new();
    let mut failed = None;
    for chunk in chunks {
        let mut out = Vec::new();
        let result = stage.feed(chunk, &mut out);
        observer.feed(&out).unwrap();
        all.extend(out);
        if let Err(error) = result {
            failed = Some(error);
            break;
        }
    }
    let mut proved = None;
    let mut out = Vec::new();
    if failed.is_none() {
        match end {
            End::Clean => match stage.finish(&mut out) {
                Ok(outcome) => proved = Some(outcome),
                Err(error) => failed = Some(error),
            },
            _ => failed = Some(lost(end)),
        }
    }
    observer.feed(&out).unwrap();
    all.extend(out);
    let mut clean = true;
    if let Some(error) = failed {
        if all.is_empty() {
            return refusal(&error);
        }
        let mut last = Vec::new();
        stage.failure(&error, &mut last);
        // A stream that says how it failed ends in order. Any other is cut.
        clean = !last.is_empty();
        observer.feed(&last).unwrap();
        all.extend(last);
    }
    let private = |outcome: &Outcome| match outcome.proof {
        Proof::Final(usage) => Some(Value::Object(vec![
            ("prompt_tokens".into(), usage.prompt.into()),
            ("completion_tokens".into(), usage.completion.into()),
        ])),
        _ => None,
    };
    let ending = match &proved {
        Some(outcome) if family == Family("bedrock") => Ending::Clean(Evidence {
            usage_final: private(outcome).is_some(),
            private_usage: private(outcome),
        }),
        _ if clean => Ending::Clean(Evidence::default()),
        _ => Ending::Failed,
    };
    let seen = observer.end(ending).outcome(Some(200));
    if let Some(proved) = proved {
        // The stage and an outside observer must agree.
        let counts = |outcome: &Outcome| (outcome.state, private(outcome));
        assert_eq!(counts(&proved), counts(&seen));
    }
    Answer {
        status: 200,
        headers: vec![("content-type".into(), "text/event-stream; charset=utf-8".into())],
        body: if hide_usage { without_usage(&all) } else { all },
        clean,
        outcome: Some(seen),
    }
}

/// Remove usage-only events, which the client didn't ask for.
fn without_usage(stream: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut events = SseEvents::new();
    let mut keep = |frame: gw_wire::sse::SseFrame<'_>| {
        let event = frame.data().and_then(|data| {
            let event: serde_json::Value = serde_json::from_slice(&data).ok()?;
            Some(event.as_object()?.clone())
        });
        let hidden = event.is_some_and(|event| {
            const ENVELOPE: [&str; 9] = [
                "id",
                "object",
                "created",
                "model",
                "system_fingerprint",
                "service_tier",
                "obfuscation",
                "usage",
                "choices",
            ];
            event.keys().all(|key| ENVELOPE.contains(&key.as_str()))
                && event.get("choices").and_then(|c| c.as_array()).is_some_and(Vec::is_empty)
                && event.get("usage").is_some_and(serde_json::Value::is_object)
        });
        if !hidden {
            out.extend_from_slice(frame.raw);
        }
    };
    events.feed(stream, &mut keep).unwrap();
    if let Some(raw) = events.finish() {
        keep(gw_wire::sse::SseFrame { raw: &raw });
    }
    out
}

/// Whether the client asked for a usage event.
pub fn wants_usage(req: &ApiRequest) -> bool {
    req.text
        .member_value("stream_options")
        .is_some_and(|options| options.get("include_usage").and_then(Value::as_bool) == Some(true))
}

pub fn target(case: &Case) -> Target {
    let env = |name: &str| {
        let found = case.env.iter().find(|(n, _)| n == name);
        found.map(|(_, value)| value.clone()).unwrap_or_default()
    };
    let routes: serde_json::Value =
        serde_json::from_str(&env("FORGEBENCH_GATEWAY_MODELS")).unwrap();
    let route = &routes["public-alias"];
    if let Some(list) = route.as_array() {
        let mut all: Vec<_> = list.iter().map(|route| azure_replica(route, &env)).collect();
        let first = all.remove(0);
        return Target { replicas: all, ..first };
    }
    let route = route.as_str().unwrap();
    let (family, model) = route.split_once('/').unwrap();
    let (family, destination) = match family {
        "azure" => {
            let resource = env("AZURE_OPENAI_RESOURCE");
            ("azure", Destination::Azure { resource, api_version: None })
        }
        "azureai" => ("azureai", Destination::AzureAi { resource: env("AZURE_AI_RESOURCE") }),
        "bedrock" => ("bedrock", Destination::Bedrock { region: env("BEDROCK_REGION") }),
        "cohere" => ("cohere", Destination::Fixed),
        other => panic!("{other}"),
    };
    Target {
        family: Family(family),
        model: model.into(),
        key: Secret::new(&env(&format!("{}_API_KEY", family.to_uppercase()))),
        destination,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

fn azure_replica(route: &serde_json::Value, env: &dyn Fn(&str) -> String) -> Target {
    let parts: Vec<_> = route.as_str().unwrap().split('/').collect();
    let key = format!("AZURE_API_KEY_{}", parts[1].to_uppercase().replace('-', "_"));
    Target {
        family: Family("azure"),
        model: parts[2].into(),
        key: Secret::new(&env(&key)),
        destination: Destination::Azure { resource: parts[1].into(), api_version: None },
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

/// The recorder had no reply for the call that Python made, so what it recorded after admission is
/// the recorder's own failure. Only the admission says something. With an ordinary reply, Python
/// sends each of these requests.
pub fn unscripted(case: &Case) -> bool {
    case.provider.is_empty()
        && case.response.status == 500
        && case.response.body == b"Internal Server Error"
}

/// The message of a refusal that comes from the pipeline around the translator.
pub fn elsewhere(case: &Case) -> Option<&'static str> {
    if !case.provider.is_empty() {
        return None;
    }
    let body = String::from_utf8_lossy(&case.response.body).into_owned();
    [
        "Gateway budget exceeded",
        "Operation is not permitted",
        "with a budget",
        "A budget covers",
        "Set an output limit in the request",
        "Provide one positive output limit and a valid choice count",
        "Model is not configured",
        "Invalid gateway token",
        "Routing is configured by the gateway operator",
        // The rules for tool allowlists come before the translator's.
        "Checked Chat requires one choice and no logprobs",
    ]
    .into_iter()
    .find(|message| body.contains(message))
}

fn call_record(call: &gw_types::Call) -> Call {
    Call {
        op: "chat".into(),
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

fn outcome_record(outcome: &Outcome) -> gw_golden::Outcome {
    gw_golden::Outcome {
        state: match outcome.state {
            State::Complete => "complete",
            State::Failed => "failed",
            State::Interrupted => "interrupted",
            State::Incomplete => "incomplete",
        }
        .into(),
        status: outcome.status,
        proof: match outcome.proof {
            Proof::Unsent => gw_golden::Proof::Unsent,
            Proof::Final(usage) => {
                gw_golden::Proof::Final { prompt: usage.prompt, completion: usage.completion }
            }
            _ => gw_golden::Proof::Unknown,
        },
    }
}

fn response(answer: &Answer) -> Response {
    let mut headers = answer.headers.clone();
    headers.push(("x-request-id".into(), "0".repeat(32)));
    Response { status: answer.status, headers, body: answer.body.clone(), clean: answer.clean }
}

pub fn run(case: &Case, replies: &[Reply]) -> Result<Observed, String> {
    if elsewhere(case).is_some() {
        return Ok(Observed::default());
    }
    let table = registry();
    let target = target(case);
    let translator = table.get(target.family, Operation::Chat).unwrap();
    let parsed = request(&case.request.body).and_then(|request| portable(request, target.family));
    let prepared = parsed
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|request| translator.prepare(request, &target));
    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            if error.proof != Proof::Unsent {
                return Err("a local refusal must prove that nothing was sent".into());
            }
            return Ok(Observed {
                provider: Some(Vec::new()),
                response: Some(response(&refusal(&error))),
                // Python admits these first. Its hook-only recordings show no proof, so no
                // ruling covers them.
                attempts: (case.accounting != Accounting::Hooks).then(Vec::new),
            });
        }
    };
    let send = |out: &Outbound, target: &Target| Sent {
        method: "POST".into(),
        url: out.url.clone(),
        headers: provider_headers(out, target),
        body: out.body.to_bytes().to_vec(),
    };
    // The HTTP client decides whether a replica is tried. Follow the recording.
    let mut sent = vec![send(&prepared.out, &target)];
    for other in target.replicas.iter().take(replies.len().saturating_sub(1)) {
        let out = gw_prov_cloud::replica(&prepared.out, &target, other).map_err(|e| e.message)?;
        sent.push(send(&out, other));
    }
    let sized = call_record(&prepared.call);
    let answer = match replies.last() {
        Some(Reply::Answer { status: 200, chunks, end, .. }) => {
            let request = parsed.map_err(|e| e.message)?;
            Some(if prepared.call.stream {
                stream(prepared, chunks, *end, !wants_usage(&request))
            } else {
                buffered(prepared, chunks, *end)
            })
        }
        // Errors without a 2xx belong to the HTTP client.
        _ => None,
    };
    let admitted = case.attempts.first();
    let attempt = answer.as_ref().and_then(|answer| {
        // Held and charged amounts are the price book's work.
        let recorded = admitted?;
        Some(Attempt {
            call: sized.clone(),
            held: recorded.held,
            outcome: answer.outcome.as_ref().map(outcome_record),
            charged: recorded.charged,
        })
    });
    if attempt.is_none()
        && let Some(recorded) = admitted
        && recorded.call != sized
    {
        return Err(format!("sized {sized:?}, expected {:?}", recorded.call));
    }
    Ok(Observed {
        provider: (!unscripted(case)).then_some(sent),
        // Tool allowlists rewrite these streams after the translator.
        response: answer.as_ref().filter(|_| !case.id.contains("/checked-stream/")).map(response),
        attempts: attempt.map(|attempt| vec![attempt]),
    })
}
