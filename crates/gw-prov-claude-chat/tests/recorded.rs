//! Random requests, replies, streams, tool patterns and error texts in `recorded.jsonl`, with what
//! the Python gateway made of them.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use bytes::Bytes;
use gw_prov_claude_chat::AnthropicChat;
use gw_types::{
    ApiRequest, AuthStyle, Clock, Destination, Family, GatewayError, JsonText, Operation, Prepared,
    Proof, ReplyHead, Secret, Target, Translator,
};
use gw_wire::regex::{self, Bad};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;

struct Fixed;
impl Clock for Fixed {
    fn mono(&self) -> Duration {
        Duration::ZERO
    }
    fn wall(&self) -> f64 {
        1_700_000_000.0
    }
}

fn cases(name: &str) -> Vec<Value> {
    let all = include_str!("recorded.jsonl").lines();
    let all = all.map(|line| serde_json::from_str::<Value>(line).unwrap());
    let cases: Vec<Value> = all.filter(|case| case["set"] == name).collect();
    assert!(cases.len() >= 250, "{name}");
    cases
}

/// Equal JSON values. Integers must stay integers, member order is free.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => {
            let (a, b) = (a.to_string(), b.to_string());
            let whole = |n: &str| !n.contains(['.', 'e', 'E']);
            whole(&a) == whole(&b)
                && (a == b
                    || a.parse::<f64>().unwrap() == b.parse::<f64>().unwrap() && !whole(&a)
                    || a.trim_start_matches('-') == "0" && b.trim_start_matches('-') == "0")
        }
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, v)| b.get(k).is_some_and(|w| same(v, w)))
        }
        _ => a == b,
    }
}

/// Output has to pass the strict reader: no repeated key, NaN or lone surrogate.
fn strict(text: &[u8]) -> Value {
    JsonText::client(Bytes::copy_from_slice(text)).unwrap();
    serde_json::from_slice(text).unwrap()
}

fn prepare(model: &str, secret: &str, body: &str) -> Result<Prepared, GatewayError> {
    let text = JsonText::client(body.to_owned().into()).unwrap();
    let alias = text.member_value("model");
    let request = ApiRequest {
        op: Operation::Chat,
        alias: alias.as_ref().and_then(|a| a.as_str()).unwrap_or_default().into(),
        stream: text.member_value("stream").and_then(|s| s.as_bool()) == Some(true),
        text,
        upload: None,
        headers: Vec::new(),
    };
    let target = Target {
        family: Family("anthropic"),
        model: model.into(),
        key: Secret::new(secret),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(1),
        replicas: Vec::new(),
    };
    AnthropicChat::new(Arc::new(Fixed)).prepare(&request, &target)
}

/// A reader for a reply to this alias.
fn asked(case: &Value, stream: bool) -> Prepared {
    let body = serde_json::json!({
        "model": case["alias"], "messages": [{"role": "user", "content": "x"}], "stream": stream,
        "stream_options": {"include_usage": case["include_usage"]},
    });
    let mut body = body;
    if !stream {
        body.as_object_mut().unwrap().remove("stream_options");
    }
    let secret = case["secret"].as_str().unwrap_or("secret-key-123");
    prepare("claude-x", secret, &body.to_string()).unwrap()
}

fn refused(expect: &Value, error: &GatewayError) -> bool {
    expect.get("python_crash").is_some()
        || expect["message"] == *error.message && expect["status"] == error.http_status()
}

/// Messages of the whole gateway where the fixtures have those of an inner function: checks that
/// come before the translation, and one that comes after it.
fn sooner_or_later(expect: &Value, error: &GatewayError) -> bool {
    let inner = match &*error.message {
        "Expected messages" | "Invalid stream option" => {
            "Invalid or unsupported Anthropic chat request"
        }
        "Upstream response could not be encoded as JSON" => "Invalid Anthropic response",
        _ => return false,
    };
    expect["message"] == inner && expect["status"] == error.http_status()
}

fn report(name: &str, total: usize, failed: &[String]) {
    println!("{name}: {} of {total}", total - failed.len());
    assert!(
        failed.is_empty(),
        "{name}: {} differ\n{}",
        failed.len(),
        failed[..failed.len().min(5)].join("\n")
    );
}

#[test]
fn chat_to_messages() {
    let cases = cases("chat_to_messages");
    let (mut failed, mut unset) = (Vec::new(), 0);
    for case in &cases {
        let (expect, body) = (&case["expect"], case["body"].as_str().unwrap());
        let good = match prepare(case["model"].as_str().unwrap(), "k", body) {
            Err(error) => refused(expect, &error) || sooner_or_later(expect, &error),
            Ok(p) => {
                let beta = p.out.headers.iter().any(|(name, _)| *name == "anthropic-beta");
                assert_eq!(p.out.auth, AuthStyle::XApiKey);
                same(&expect["body"], &strict(&p.out.body.to_bytes()))
                    && expect["stream"] == p.call.stream
                    && expect["structured"] == beta
            }
        };
        // The gateway drops options that are null. The recorded inner function refuses them.
        let sent: Value = serde_json::from_str(body).unwrap();
        let null = sent.as_object().is_some_and(|b| b.values().any(Value::is_null));
        if !good && null && expect.get("message").is_some() {
            unset += 1;
        } else if !good {
            failed.push(case.to_string());
        }
    }
    println!("chat_to_messages: {unset} with null options, taken as in the whole gateway");
    report("chat_to_messages", cases.len(), &failed);
}

#[test]
fn message_to_chat() {
    let cases = cases("message_to_chat");
    let mut failed = Vec::new();
    for case in &cases {
        let body = case["body"].as_str().unwrap().to_owned();
        let head = ReplyHead { status: 200, headers: Vec::new() };
        let expect = &case["expect"];
        let good = match asked(case, false).reply.buffered(&head, body.into()) {
            Ok(reply) => same(&expect["body"], &strict(&reply.body)),
            Err(error) => refused(expect, &error) || sooner_or_later(expect, &error),
        };
        if !good {
            failed.push(case.to_string());
        }
    }
    report("message_to_chat", cases.len(), &failed);
}

fn base64(text: &str) -> Vec<u8> {
    let value = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        _ => 63,
    };
    let digits: Vec<u8> = text.trim_end_matches('=').bytes().map(value).collect();
    let group = |g: &[u8]| {
        let bits = g.iter().fold(0u32, |b, d| b << 6 | u32::from(*d)) << (6 * (4 - g.len()));
        bits.to_be_bytes()[1..g.len()].to_vec()
    };
    digits.chunks(4).flat_map(group).collect()
}

type Read = (Vec<u8>, Result<Proof, (u16, String)>);

fn read<'a>(case: &Value, chunks: impl IntoIterator<Item = &'a [u8]>) -> Read {
    let head = ReplyHead { status: 200, headers: Vec::new() };
    let (mut stage, mut out) = (asked(case, true).reply.stream(&head), Vec::new());
    let fed = chunks.into_iter().try_for_each(|chunk| stage.feed(chunk, &mut out));
    let end = fed.and_then(|()| stage.finish(&mut out));
    (out, end.map(|o| o.proof).map_err(|e| (e.http_status(), e.message)))
}

#[test]
fn message_stream_to_chat() {
    let cases = cases("message_stream_to_chat");
    let mut failed = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let stream = match case["stream_base64"].as_str() {
            Some(text) => base64(text),
            None => case["stream"].as_str().unwrap().as_bytes().to_vec(),
        };
        let (out, end) = read(case, [&*stream]);
        assert_eq!(read(case, stream.chunks(1)), (out.clone(), end.clone()), "bytes, case {i}");
        // Each cut in two, for a tenth of the streams.
        for at in (0..stream.len()).filter(|_| i % 10 == 0) {
            let (a, b) = stream.split_at(at);
            assert_eq!(read(case, [a, b]), (out.clone(), end.clone()), "cut at {at}, case {i}");
        }
        let expect = &case["expect"];
        let mut events = Vec::new();
        for event in std::str::from_utf8(&out).unwrap().split_terminator("\n\n") {
            let data = event.strip_prefix("data: ").unwrap();
            let data = if data == "[DONE]" { data.into() } else { strict(data.as_bytes()) };
            events.push(Value::Array(vec![Value::Null, data]));
        }
        let ended = match &end {
            Err((status, message)) => expect["message"] == **message && expect["status"] == *status,
            Ok(Proof::Final(used)) => {
                expect["usage_final"] == true
                    && expect["usage"]["prompt_tokens"] == used.prompt
                    && expect["usage"]["completion_tokens"] == used.completion
            }
            Ok(_) => expect["usage_final"] == false,
        };
        if !ended || !same(&expect["events"], &Value::Array(events)) {
            failed.push(format!("{case}\n got {end:?} {}", String::from_utf8_lossy(&out)));
        }
    }
    report("message_stream_to_chat", cases.len(), &failed);
}

#[test]
fn patterns() {
    let cases = cases("regex");
    let mut failed = Vec::new();
    for case in &cases {
        let got = match regex::check(case["pattern"].as_str().unwrap()).result {
            Ok(()) => "Fine",
            Err(Bad::Pattern) => "Bad",
            Err(Bad::Other) => "TooManyRepeats",
        };
        let want = case["expect"].as_str().unwrap();
        if got != want && !want.starts_with("crash") {
            failed.push(format!("{case} got {got}"));
        }
    }
    report("regex", cases.len(), &failed);
}

/// Everything that `got` shows is in `want` too. `Bearer` before a mask is no secret.
fn shows_no_more(got: &str, want: &str) -> bool {
    let (got, want) = (got.to_lowercase().replace("bearer ***", "***"), want.to_lowercase());
    got.split("***").all(|part| want.contains(part))
}

/// The shared function hides more than Python, never less.
#[test]
fn masking() {
    let cases = cases("mask");
    let (mut failed, mut more) = (Vec::new(), 0);
    for case in &cases {
        let text = |value: &Value| value.as_str().unwrap().to_owned();
        let (want, secret) = (text(&case["expect"]["text"]), text(&case["secret"]));
        let got = gw_types::mask(&text(&case["text"]), [&*secret]);
        more += usize::from(got != want);
        if got != want && !shows_no_more(&got, &want) {
            failed.push(format!("{case} got {got}"));
        }
    }
    println!("mask: {more} of {} hide more than Python", cases.len());
    report("mask", cases.len(), &failed);
}
