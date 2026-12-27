//! Compares every function with the Python gateway. See `oracle.py`.
//!
//! `P22_CASES` cases of each kind (default 2,000) with the seed `P22_SEED`. Skipped without
//! `PYTHONPATH`.

use bytes::Bytes;
use gw_bridges::google::{self, Credential, Method};
use gw_bridges::{
    Broken, Client, Convert, chat_to_google, chat_to_message, messages_error, messages_to_chat,
    require_preserved,
};
use gw_types::{
    ApiRequest, Body, ErrorKind, GatewayError, HttpRequest, JsonText, Operation, PyStyle, py_dumps,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::sync::Arc;

const ALIAS: &str = "my \"alias\" é";

/// A small generator for split points. The seed is the case number.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

fn client(text: &str) -> JsonText {
    JsonText::client(Bytes::copy_from_slice(text.as_bytes())).expect("a strict text")
}

fn refusal(error: &GatewayError) -> Value {
    json!({"status": error.status, "message": error.message})
}

/// The same body in Python's compact spelling, so that only the content is compared. Key order
/// and the kind of each number still count.
fn compact(text: &JsonText) -> String {
    py_dumps(&text.value(), PyStyle::CompactUnicode).unwrap()
}

/// Number invented call IDs, because each side invents its own.
fn number_ids(text: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("call_") {
        let (head, tail) = rest.split_at(at);
        out.push_str(head);
        let hex = tail
            .get(5..29)
            .filter(|id| id.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        if let Some(id) = hex {
            let place = seen.iter().position(|old| old == id).unwrap_or_else(|| {
                seen.push(id.to_owned());
                seen.len() - 1
            });
            out.push_str(&format!("<call {place}>"));
            rest = &tail[29..];
        } else {
            out.push_str("call_");
            rest = &tail[5..];
        }
    }
    out.push_str(rest);
    out
}

fn run_stream(convert: &mut dyn Convert, chunks: &[&[u8]]) -> (String, Option<Broken>) {
    let mut out = String::new();
    let mut broken = None;
    for chunk in chunks {
        if let Err(error) = convert.feed(chunk, &mut out) {
            broken = Some(error);
            break;
        }
    }
    if broken.is_none() {
        broken = convert.finish(&mut out).err();
    }
    if broken.is_some() {
        convert.failure(&mut out);
    }
    (out, broken)
}

fn stream(case: &Value, kind: &Client, random: &mut Random) -> Value {
    let body = case["body"].as_str().unwrap().as_bytes();
    let whole = run_stream(&mut *kind.converter(ALIAS), &[body]);
    let bytes: Vec<&[u8]> = body.chunks(1).collect();
    let mut ways = vec![bytes];
    for _ in 0..3 {
        let (mut rest, mut chunks) = (body, Vec::new());
        while !rest.is_empty() {
            let (chunk, tail) = rest.split_at(1 + random.below(rest.len().min(300)));
            chunks.push(chunk);
            rest = tail;
        }
        ways.push(chunks);
    }
    for chunks in ways {
        let split = run_stream(&mut *kind.converter(ALIAS), &chunks);
        assert_eq!(number_ids(&split.0), number_ids(&whole.0), "the split changed the result");
        assert_eq!(split.1, whole.1);
    }
    json!({"body": whole.0, "drained": whole.1 == Some(Broken::ReadTail)})
}

fn answer(case: &Value, random: &mut Random) -> Value {
    let text = |name: &str| case[name].as_str().unwrap_or_default();
    let list = |name: &str| -> Vec<&str> {
        case[name].as_array().into_iter().flatten().filter_map(Value::as_str).collect()
    };
    let methods = |names: &[&str]| -> Vec<Method> {
        Method::ALL.into_iter().filter(|m| names.contains(&m.name())).collect()
    };
    match text("op") {
        "messages_request" => {
            let request = ApiRequest {
                op: Operation::Messages,
                alias: "alias".into(),
                stream: false,
                text: client(text("body")),
                upload: None,
                headers: Vec::new(),
            };
            match messages_to_chat(&request) {
                Ok(chat) => {
                    let stream = chat.text.member_value("stream").is_some();
                    assert_eq!(chat.stream, stream);
                    json!({"body": compact(&chat.text)})
                }
                Err(error) => {
                    assert_eq!(error.kind, ErrorKind::Unsupported);
                    refusal(&error)
                }
            }
        }
        "preserved" => {
            let sent = Body::Owned(Bytes::copy_from_slice(text("sent").as_bytes()));
            match require_preserved(&client(text("chat")), &sent) {
                Ok(()) => json!({"ok": true}),
                Err(error) => refusal(&error),
            }
        }
        "messages_buffered" => match chat_to_message(text("body").as_bytes(), ALIAS, None) {
            Ok(body) => json!({"body": body}),
            Err(error) => refusal(&error),
        },
        "google_buffered" => match chat_to_google(text("body").as_bytes(), ALIAS) {
            Ok(body) => json!({"body": body}),
            Err(error) => refusal(&error),
        },
        "messages_stream" => {
            let names = case["offered"].as_array().map(|_| {
                let names: BTreeSet<String> =
                    list("offered").into_iter().map(str::to_owned).collect();
                Arc::new(names)
            });
            stream(case, &Client::Messages(names), random)
        }
        "google_stream" => stream(case, &Client::Google, random),
        "google_request" => {
            let method = methods(&[text("method")])[0];
            let body = client(text("body"));
            match google::google_to_chat(method, text("alias"), Some(text("query")), &body) {
                Ok(chat) => {
                    assert_eq!(chat.stream, method == Method::Stream);
                    let mut answer = json!({"body": compact(&chat.text)});
                    if method == Method::Count {
                        answer["tokens"] = google::count_tokens(&chat).unwrap().0.into();
                    }
                    answer
                }
                Err(error) => refusal(&error),
            }
        }
        "discovery" => {
            let (aliases, methods) = (list("aliases"), methods(&list("methods")));
            let result = match case["alias"].as_str() {
                Some(alias) => google::get_model(alias, &aliases, &methods),
                None => google::list_models(&aliases, &methods, Some(text("query"))),
            };
            result.map_or_else(|error| refusal(&error), |body| json!({"body": body}))
        }
        "credentials" => {
            let headers = list("headers");
            let request = HttpRequest {
                method: "GET".into(),
                path: "/v1beta/models".into(),
                query: Some(text("query").into()),
                headers: headers.iter().map(|n| ((*n).into(), Bytes::from_static(b"v"))).collect(),
                body: Bytes::new(),
                peer: ([127, 0, 0, 1], 1).into(),
            };
            match google::credential(&request) {
                Ok(Credential::ApiKey) => json!({"found": "x-api-key"}),
                Ok(Credential::Authorization) => json!({"found": "authorization"}),
                Err(error) => refusal(&error),
            }
        }
        "support" => {
            let listed = list("listed");
            let ok = google::supported(text("alias"), text("family"), text("model"), |f, _| {
                listed.contains(&f)
            });
            json!({"ok": ok})
        }
        "error" => {
            let status = case["status"].as_u64().unwrap() as u16;
            let mut error = match text("kind") {
                "provider" => GatewayError::provider(status, text("detail")),
                "unsupported" => GatewayError::unsupported(text("detail")),
                "transport" => GatewayError::transport(text("detail")),
                "contract" => gw_wire::contract::violation_error(),
                _ => GatewayError::reply_rejected(text("detail")),
            };
            error.code = error.code.or(Some("c".into()));
            error.provider_type = Some("t".into());
            error.retry_after = case["retry"].as_str().map(str::to_owned);
            let shown = messages_error(&error);
            let headers: BTreeMap<_, _> = shown.headers.into_iter().collect();
            json!({"status": shown.status, "headers": headers,
                "body": String::from_utf8(shown.body.to_vec()).unwrap()})
        }
        other => panic!("unknown case {other}"),
    }
}

#[test]
fn agrees_with_python() {
    if std::env::var_os("PYTHONPATH").is_none() {
        eprintln!("skipped: set PYTHONPATH to the Python gateway");
        return;
    }
    let setting = |name, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_owned());
    let shown = setting("P22_SHOW", "3").parse().unwrap();
    let mut python = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle.py"))
        .args([setting("P22_SEED", "1"), setting("P22_CASES", "2000")])
        .env("PYTHONHASHSEED", "0") // The same seed gives the same cases.
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    // For each kind: cases, cases Python accepted, intended refusals, and other differences.
    let mut counts: BTreeMap<String, [usize; 4]> = BTreeMap::new();
    let lines = BufReader::new(python.stdout.take().unwrap()).lines();
    for (i, line) in lines.enumerate() {
        let mut case: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let mut want = case["want"].take();
        let mut got = answer(&case, &mut Random(i as u64 + 1));
        for side in [&mut want, &mut got] {
            if let Some(body) = side["body"].as_str().map(number_ids) {
                side["body"] = body.into();
            } else {
                side.as_object_mut().unwrap().remove("body");
            }
        }
        let count = counts.entry(case["op"].as_str().unwrap().to_owned()).or_default();
        count[0] += 1;
        let refused = want["message"].is_string()
            || want["body"].as_str().is_some_and(|body| body.contains("Upstream stream failed"));
        count[1] += usize::from(!refused);
        let failed = got["message"].is_string()
            || got["body"].as_str().is_some_and(|body| body.contains("Upstream stream failed"));
        if got != want && failed && case["strange"] == true {
            count[2] += 1;
        } else if got != want {
            count[3] += 1;
            if count[3] <= shown {
                // Show both sides from where they part.
                let (got, want) = (got.to_string(), want.to_string());
                let same = got.bytes().zip(want.bytes()).take_while(|(a, b)| a == b).count();
                let tail = |text: &str| {
                    let bytes = text.as_bytes().get(same.saturating_sub(200)..).unwrap_or_default();
                    String::from_utf8_lossy(bytes).chars().take(900).collect::<String>()
                };
                eprintln!("\n  input  {case}\n  python {}\n  rust   {}", tail(&want), tail(&got));
            }
        }
    }
    assert!(python.wait().unwrap().success());
    for (op, [all, accepted, intended, different]) in &counts {
        eprintln!(
            "{op}: {all} cases, {accepted} accepted by Python, {intended} refused on purpose, \
             {different} differ"
        );
    }
    assert_eq!(counts.len(), 11);
    assert!(counts.values().all(|count| count[3] == 0));
}
