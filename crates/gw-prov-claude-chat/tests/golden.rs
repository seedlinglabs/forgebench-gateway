//! Replays the recorded Chat cases of both families against the translators.
//!
//! The parts of the gateway around a translator are reduced to a few lines here: they start a
//! response at the first output, hide the usage event and render errors.

use gw_golden::case::End;
use gw_golden::{
    Attempt, Call, Case, Observed, Options, Proof, Reply, Response, Rulings, Sent, TokenCall,
};
use gw_prov_claude_chat::{AnthropicChat, VertexChat};
use gw_types as t;
use gw_wire::observe::{Ending, UsageObserver};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

struct Fixed(i64);
impl t::Clock for Fixed {
    fn mono(&self) -> Duration {
        Duration::ZERO
    }
    fn wall(&self) -> f64 {
        self.0 as f64
    }
}

fn env<'a>(case: &'a Case, name: &str) -> &'a str {
    case.env.iter().find(|(n, _)| n == name).map_or("", |(_, v)| v)
}

fn target(case: &Case) -> t::Target {
    let models: serde_json::Value =
        serde_json::from_str(env(case, "FORGEBENCH_GATEWAY_MODELS")).unwrap();
    let (family, model) = models["public-alias"].as_str().unwrap().split_once('/').unwrap();
    let vertex = family == "vertex";
    t::Target {
        family: t::Family(if vertex { "vertex" } else { "anthropic" }),
        model: model.into(),
        key: t::Secret::new(env(
            case,
            if vertex { "VERTEX_ACCESS_TOKEN" } else { "ANTHROPIC_API_KEY" },
        )),
        destination: if vertex {
            t::Destination::Vertex {
                project: env(case, "VERTEX_PROJECT").into(),
                location: env(case, "VERTEX_LOCATION").into(),
            }
        } else {
            t::Destination::Fixed
        },
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

fn headers(list: &[(&'static str, String)]) -> Vec<(String, String)> {
    let mut all: Vec<_> = list.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    all.push(("x-request-id".into(), "0".repeat(32)));
    all
}

fn refusal(error: &t::GatewayError) -> Response {
    let r = t::render(error, t::Dialect::OpenAi);
    let mut headers = headers(&r.headers);
    headers.push(("content-type".into(), "application/json".into()));
    Response { status: r.status, headers, body: r.body.to_vec(), clean: true }
}

fn outcome(o: &t::Outcome) -> gw_golden::Outcome {
    gw_golden::Outcome {
        state: format!("{:?}", o.state).to_lowercase(),
        status: o.status,
        proof: match o.proof {
            t::Proof::Unsent => Proof::Unsent,
            t::Proof::Final(u) => Proof::Final { prompt: u.prompt, completion: u.completion },
            _ => Proof::Unknown,
        },
    }
}

fn failed(error: &t::GatewayError) -> t::Outcome {
    match error.proof {
        // The provider's part was complete. Only the reply can't be shown.
        t::Proof::Final(_) => {
            t::Outcome { state: t::State::Complete, status: Some(200), proof: error.proof }
        }
        proof => t::Outcome { state: t::State::Failed, status: error.status, proof },
    }
}

fn call(c: &t::Call) -> Call {
    Call {
        op: "chat".into(),
        alias: c.alias.to_string(),
        family: c.family.0.into(),
        upstream_model: c.upstream_model.to_string(),
        stream: c.stream,
        tokens: Some(TokenCall {
            prompt_tokens: c.prompt_tokens,
            completion_tokens: c.completion_tokens,
            bound_text: c.bound.text,
            unbounded: c.bound.unbounded,
            has_media: c.bound.has_media,
            cache_writes: c.bound.cache_writes,
            requested_output: c.requested_output,
        }),
        units: None,
    }
}

/// Python hides the usage event after settlement unless the client asked for it.
fn visible(text: &[u8], keep: bool) -> Vec<u8> {
    let text = std::str::from_utf8(text).unwrap();
    let hidden = |e: &&str| !keep && e.contains("\"choices\":[],\"usage\":{");
    text.split_inclusive("\n\n").filter(|e| !hidden(e)).collect::<String>().into_bytes()
}

fn stream(
    case: &Case,
    reply: Box<dyn t::ReplyReader>,
    head: &t::ReplyHead,
    chunks: &[Vec<u8>],
    end: End,
    keep: bool,
) -> (Response, t::Outcome) {
    let family = t::Family(if case.family() == "vertex" { "vertex" } else { "anthropic" });
    let mut observer = UsageObserver::new(t::Operation::Chat, family).unwrap();
    let mut stage = reply.stream(head);
    // A lost connection has no status. An error that the stage finds before that has one.
    let mut lost = false;
    let (mut out, mut error) = (Vec::new(), None);
    for chunk in chunks {
        if let Err(e) = stage.feed(chunk, &mut out) {
            error = Some(e);
            break;
        }
    }
    let mut settled = None;
    if error.is_none() {
        let broken = match end {
            End::Clean => None,
            End::Cut => Some(
                "RemoteProtocolError: peer closed connection without sending complete message body",
            ),
            End::Idle => Some("ReadTimeout: Provider stream idle timeout"),
        };
        match broken {
            Some(what) => {
                lost = true;
                error = Some(t::GatewayError::reply_rejected(what));
            }
            None => match stage.finish(&mut out) {
                Ok(outcome) => settled = Some(outcome),
                Err(e) => error = Some(e),
            },
        }
    }
    if let (Some(e), true) = (&error, out.is_empty()) {
        let status = if lost { None } else { e.status };
        return (refusal(e), t::Outcome { status, ..failed(e) });
    }
    let mut clean = error.is_none();
    if let Some(e) = &error {
        let before = out.len();
        stage.failure(e, &mut out);
        clean = out.len() > before;
    }
    observer.feed(&out).unwrap();
    let outcome = settled.unwrap_or_else(|| observer.end(Ending::Failed).outcome(Some(200)));
    let headers = headers(&[("content-type", "text/event-stream; charset=utf-8".into())]);
    (Response { status: 200, headers, body: visible(&out, keep), clean }, outcome)
}

/// What the pipeline takes out of a body before any translator sees it.
fn tidied(body: &[u8]) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return body.to_vec();
    };
    let before = value.clone();
    let Some(members) = value.as_object_mut() else { return body.to_vec() };
    for name in ["source", "trace_id"] {
        members.shift_remove(name);
    }
    for message in members.get_mut("messages").and_then(|m| m.as_array_mut()).into_iter().flatten()
    {
        let fields = message.get("provider_specific_fields").and_then(|f| f.as_object());
        if fields.is_some_and(|f| f.len() == 1 && f.contains_key("thought_signatures")) {
            message.as_object_mut().unwrap().shift_remove("provider_specific_fields");
        }
    }
    if value == before { body.to_vec() } else { value.to_string().into_bytes() }
}

/// The recorder had no reply for the call that Python made, so what it recorded after admission
/// is the recorder's own failure. Only the admission says something.
fn unscripted(case: &Case) -> bool {
    case.provider.is_empty()
        && case.response.status == 500
        && case.response.body == b"Internal Server Error"
}

/// Why a case says nothing about a translator.
fn unrelated(case: &Case) -> Option<&'static str> {
    let model = target(case).model;
    if model.starts_with("gemini-") || model.starts_with("deep-research-") {
        return Some("Gemini model, another package");
    }
    let reply: serde_json::Value = serde_json::from_slice(&case.response.body).unwrap_or_default();
    let error = &reply["error"];
    if case.provider.is_empty() && error.get("type").is_some() {
        return Some("refused by the pipeline");
    }
    let message = error["message"].as_str().unwrap_or_default();
    let priced = ["with a budget", "A budget covers", "Set an output limit in the request"];
    if case.provider.is_empty() && priced.iter().any(|text| message.contains(text)) {
        return Some("refused by the budget");
    }
    if error["code"] == "tool_response_blocked" {
        return Some("reply blocked by the pipeline");
    }
    let parsed = t::JsonText::client(case.request.body.clone().into());
    parsed.is_err().then_some("body that the native JSON parser refuses, ruling 3.3 or 3.5")
}

fn run(case: &Case, replies: &[Reply]) -> Result<Observed, String> {
    let clock: Arc<dyn t::Clock> = Arc::new(Fixed(case.now));
    let target = target(case);
    let translator: Box<dyn t::Translator> = if case.family() == "vertex" {
        Box::new(VertexChat::new(clock, None))
    } else {
        Box::new(AnthropicChat::new(clock))
    };
    let text = t::JsonText::client(tidied(&case.request.body).into()).map_err(|e| e.to_string())?;
    let flag = |v: Option<t::Value>| v.and_then(|v| v.as_bool()).unwrap_or(false);
    let options = text.member_value("stream_options");
    let keep = flag(options.and_then(|o| o.get("include_usage").cloned()));
    let req = t::ApiRequest {
        op: t::Operation::Chat,
        alias: "public-alias".into(),
        stream: flag(text.member_value("stream")),
        text,
        upload: None,
        headers: Vec::new(),
    };
    let prepared = match translator.prepare(&req, &target) {
        Ok(prepared) => prepared,
        // Refused before admission, so there is no attempt to compare.
        Err(error) => {
            assert_eq!((error.sent, error.proof), (t::Sent::No, t::Proof::Unsent));
            return Ok(Observed {
                provider: Some(Vec::new()),
                response: Some(refusal(&error)),
                attempts: None,
            });
        }
    };
    let mut sent = headers(&prepared.out.headers);
    sent.pop();
    sent.push(match prepared.out.auth {
        t::AuthStyle::Bearer => ("authorization".into(), format!("Bearer {}", target.key.expose())),
        _ => ("x-api-key".into(), target.key.expose().into()),
    });
    let provider = Some(vec![Sent {
        method: "POST".into(),
        url: prepared.out.url.clone(),
        headers: sent,
        body: prepared.out.body.to_bytes().to_vec(),
    }]);
    let recorded = case.attempts.first();
    let mut attempt = Attempt {
        call: call(&prepared.call),
        held: recorded.and_then(|a| a.held),
        outcome: recorded.and_then(|a| a.outcome.clone()),
        charged: recorded.and_then(|a| a.charged),
    };
    // Failed connections and error statuses belong to the provider client.
    let mut response = None;
    if let Some(Reply::Answer { status: status @ 200..300, headers, chunks, end }) = replies.first()
    {
        let head = t::ReplyHead { status: *status, headers: headers.clone() };
        let done = if req.stream {
            Some(stream(case, prepared.reply, &head, chunks, *end, keep))
        } else if *end == End::Clean {
            Some(match prepared.reply.buffered(&head, chunks.concat().into()) {
                Ok(reply) => {
                    let headers = self::headers(&[("content-type", reply.mime.into())]);
                    let body = reply.body.to_vec();
                    (Response { status: reply.status, headers, body, clean: true }, reply.outcome)
                }
                Err(error) => (refusal(&error), failed(&error)),
            })
        } else {
            None
        };
        if let Some((seen, end)) = done {
            response = Some(seen);
            attempt.outcome = Some(outcome(&end));
        }
    }
    Ok(Observed {
        provider: provider.filter(|_| !unscripted(case)),
        response,
        attempts: (!case.attempts.is_empty()).then(|| vec![attempt]),
    })
}

#[test]
fn recorded_cases() {
    // Set this to work on a copy, which may hold only a part.
    let copy = std::env::var_os("GW_GOLDEN").map(PathBuf::from);
    let root = copy.clone().unwrap_or_else(|| "../gw-golden".into()).join("corpus");
    let mut skipped: BTreeMap<&str, usize> = BTreeMap::new();
    let mut cases = Vec::new();
    for pattern in ["anthropic/chat/*", "vertex/chat/*"] {
        for case in gw_golden::load_all(&root, pattern).unwrap() {
            let Some(why) = unrelated(&case) else {
                cases.push(case);
                continue;
            };
            *skipped.entry(why).or_default() += 1;
        }
    }
    println!("skipped: {skipped:?}");
    assert!(copy.is_some() || cases.len() > 900, "{} cases", cases.len());
    let count = cases.iter().filter(|case| unscripted(case)).count();
    println!("{count} cases have no recorded reply. Only their admission is compared.");
    let report = gw_golden::replay(&cases, &mut run, &Rulings::default(), &Options::default());
    println!("{}", report.text(200));
    // A sum beyond 64 bits is no proof here. The hold stays pending.
    let known = ["anthropic/chat/reply/usage-huge-count"];
    assert!(
        report
            .findings
            .iter()
            .all(|f| known.contains(&&*f.case) && f.difference.part == "outcome.proof")
    );
}
