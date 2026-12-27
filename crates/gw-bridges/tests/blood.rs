//! The fixtures in `../../../blood/translate/fixtures`, recorded from Python for the Blood port.
//! Requests and replies go through the native OpenAI translator, as in the gateway.
//!
//! `P22_SPLIT_STEP=1` cuts each stream at every offset instead of at every 97th.

use bytes::Bytes;
use gw_bridges::{BridgedReader, Client, messages_error, messages_to_chat, require_preserved};
use gw_prov_openai::OpenAiChat;
use gw_types::{
    ApiRequest, Destination, Family, GatewayError, JsonText, Operation, ReplyHead, ReplyReader,
    Secret, Target, Translator,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

fn request(op: Operation, alias: &str, stream: bool, body: &str) -> Option<ApiRequest> {
    let text = JsonText::client(Bytes::copy_from_slice(body.as_bytes())).ok()?;
    Some(ApiRequest { op, alias: alias.into(), stream, text, upload: None, headers: Vec::new() })
}

fn target(model: &str) -> Target {
    Target {
        family: Family("openai"),
        model: model.into(),
        key: Secret::new("secret-key-123"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(1),
        replicas: Vec::new(),
    }
}

fn refusal(error: &GatewayError) -> Value {
    json!({"status": error.http_status(), "message": error.message})
}

/// The bridge behind the reader of a plain Chat request.
fn reader(alias: &str, stream: bool, offered: Option<BTreeSet<String>>) -> Box<BridgedReader> {
    let body = json!({"model": alias, "stream": stream, "messages": [{"role": "user", "content": "x"}],
        "tools": [{"type": "function", "function": {"name": "a", "parameters": {"type": "object", "properties": {}}}}]});
    let chat = request(Operation::Chat, alias, stream, &body.to_string()).unwrap();
    let prepared = OpenAiChat::new("openai").unwrap().prepare(&chat, &target("gpt-4o")).unwrap();
    Box::new(BridgedReader::new(prepared.reply, &Client::Messages(offered.map(Arc::new)), alias))
}

fn head(mime: &str) -> ReplyHead {
    ReplyHead { status: 200, headers: vec![("content-type".into(), mime.into())] }
}

/// What the client gets, or the refusal if the stream failed before anything was sent.
fn stream(case: &Value, body: &[u8], chunks: &[&[u8]]) -> Result<(Vec<u8>, bool), Value> {
    let offered = case["offered"].as_array().map(|names| {
        names.iter().map(|name| name.as_str().unwrap().to_owned()).collect::<BTreeSet<_>>()
    });
    let mut stage =
        reader(case["alias"].as_str().unwrap(), true, offered).stream(&head("text/event-stream"));
    let mut out = Vec::with_capacity(body.len() * 2);
    let mut result = Ok(());
    for chunk in chunks {
        result = stage.feed(chunk, &mut out);
        if result.is_err() {
            break;
        }
    }
    let result = result.and_then(|()| stage.finish(&mut out).map(drop));
    let failed = result.is_err();
    if let Err(error) = result {
        if out.is_empty() && error.message != "Upstream stream failed" {
            return Err(refusal(&error));
        }
        stage.failure(&error, &mut out);
    }
    Ok((out, failed))
}

fn check_stream(case: &Value, step: usize) -> Value {
    let body = case["stream"].as_str().unwrap().as_bytes();
    let whole = stream(case, body, &[body]);
    let bytes: Vec<&[u8]> = body.chunks(1).collect();
    assert_eq!(stream(case, body, &bytes), whole, "byte by byte: {}", case["id"]);
    for at in (1..body.len()).step_by(step) {
        let (a, b) = body.split_at(at);
        assert_eq!(stream(case, body, &[a, b]), whole, "cut at {at}: {}", case["id"]);
    }
    let (out, failed) = match whole {
        Ok(sent) => sent,
        Err(refusal) => return refusal,
    };
    let text = String::from_utf8(out).unwrap();
    let events = text.split_terminator("\n\n").map(|event| {
        let (name, data) = event.split_once("\ndata: ").unwrap();
        // The strict reader refuses repeated keys.
        JsonText::client(Bytes::copy_from_slice(data.as_bytes())).unwrap();
        json!([name.strip_prefix("event: "), serde_json::from_str::<Value>(data).unwrap()])
    });
    json!({"events": events.collect::<Vec<_>>(), "failed": failed})
}

fn answer(case: &Value, step: usize) -> Value {
    let text = |name: &str| case[name].as_str().unwrap();
    match text("op") {
        "messages_to_chat" | "messages_to_openai" => {
            let Some(messages) = request(Operation::Messages, "fast", false, text("body")) else {
                return json!("not strict");
            };
            let chat = match messages_to_chat(&messages) {
                Ok(chat) => chat,
                Err(error) => return refusal(&error),
            };
            if text("op") == "messages_to_chat" {
                return json!({"body": serde_json::from_slice::<Value>(chat.text.bytes()).unwrap()});
            }
            let openai = OpenAiChat::new("openai").unwrap();
            match openai.prepare(&chat, &target(text("model"))) {
                Err(error) => refusal(&error),
                Ok(sent) => match require_preserved(&chat.text, &sent.out.body) {
                    Err(error) => refusal(&error),
                    Ok(()) => {
                        let body = sent.out.body.to_bytes();
                        json!({"body": serde_json::from_slice::<Value>(&body).unwrap()})
                    }
                },
            }
        }
        "chat_to_message" => {
            let body = Bytes::copy_from_slice(text("body").as_bytes());
            match reader(text("alias"), false, None).buffered(&head("application/json"), body) {
                Ok(reply) => json!({"body": serde_json::from_slice::<Value>(&reply.body).unwrap()}),
                Err(error) => refusal(&error),
            }
        }
        _ => check_stream(case, step),
    }
}

/// `1` and `1.0` are the same here, because the recorder decoded them.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a == b || a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().all(|(k, a)| b.get(k).is_some_and(|b| same(a, b)))
        }
        _ => a == b,
    }
}

#[test]
fn agrees_with_the_recorded_fixtures() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../../../blood/translate/fixtures");
    let step = std::env::var("P22_SPLIT_STEP").map_or(97, |step| step.parse().unwrap());
    let mut bad = 0;
    for name in
        ["messages_to_chat", "messages_to_openai", "chat_to_message", "chat_stream_to_messages"]
    {
        let Ok(text) = std::fs::read_to_string(format!("{root}/{name}.jsonl")) else {
            eprintln!("{name}: no fixtures");
            continue;
        };
        let cases: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let half = cases.len().div_ceil(2);
        let results: Vec<(&'static str, Option<String>)> = std::thread::scope(|scope| {
            let work = |cases: &[Value]| cases.iter().map(|case| judge(case, step)).collect();
            let threads: Vec<_> = cases
                .chunks(half)
                .map(|part| scope.spawn(move || -> Vec<_> { work(part) }))
                .collect();
            threads.into_iter().flat_map(|thread| thread.join().unwrap()).collect()
        });
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (verdict, detail) in results {
            *counts.entry(verdict).or_default() += 1;
            if let Some(detail) = detail {
                bad += 1;
                if bad % 1000 <= 4 {
                    eprintln!("{detail}");
                }
            }
        }
        eprintln!("{name}: {} cases {counts:?}", cases.len());
    }
    assert_eq!(bad, 0);
}

fn judge(case: &Value, step: usize) -> (&'static str, Option<String>) {
    if case["op"] == "chat_stream_to_messages" && !case["stream"].is_string() {
        return ("not run: invalid UTF-8", None);
    }
    let (got, want) = (answer(case, step), &case["expect"]);
    if same(&got, want) {
        return ("equal", None);
    }
    if got["status"].is_number() && want["python_crash"].is_string() {
        return ("refused where Python crashes", None);
    }
    if want["message"] == "Invalid OpenAI Chat reply" && got["status"] == 502 {
        let message = got["message"].as_str().unwrap();
        let shown = messages_error(&GatewayError::reply_rejected(message));
        let shown = serde_json::from_slice::<Value>(&shown.body).unwrap();
        // standalone_dispatch.py replaces Python's own text with this one.
        if shown["error"]["message"] == "Upstream response could not be converted" {
            return ("equal, with the text that clients see", None);
        }
    }
    // The recorder cut Python's parser detail off this message. gw-prov-openai has its own test.
    let start = "non-JSON response from the provider";
    if want["message"] == start && got["message"].as_str().is_some_and(|m| m.starts_with(start)) {
        return ("equal, up to the parser's detail", None);
    }
    // The native translators refuse a reply that holds NaN, an infinity or half a surrogate pair
    // anywhere. In Python only the members that are read can fail.
    let body = case["body"].as_str().unwrap_or_default();
    if got["message"] == "Upstream response could not be encoded as JSON"
        && JsonText::provider(Bytes::copy_from_slice(body.as_bytes())).map_or(true, |text| {
            gw_types::py_dumps(&text.value(), gw_types::PyStyle::Compact).is_err()
        })
    {
        return ("refused by the translator: not valid JSON", None);
    }
    if case["repeated_key"] == true && got["failed"] == true {
        return ("repeated key refused", None);
    }
    let cut = |v: &Value| v.to_string().chars().take(700).collect::<String>();
    let input = case["body"].as_str().or(case["stream"].as_str()).unwrap_or_default();
    let detail = format!(
        "  {} {} {}\n    input {:?}\n    want {}\n    got  {}",
        case["op"],
        case["id"],
        case["model"],
        input.chars().take(700).collect::<String>(),
        cut(want),
        cut(&got)
    );
    ("DIFFERENT", Some(detail))
}
