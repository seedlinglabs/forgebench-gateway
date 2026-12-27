//! Random requests and replies against the Python adapters. `UNITS_CASES` and `UNITS_SEED` set how
//! many and which. Without PYTHONPATH there is nothing to compare with, and the test says so.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use base64::Engine as _;
use bytes::Bytes;
use common::{headers, json, request, same, target, translator};
use gw_prov_units::{cache_key, measure};
use gw_types::{
    Dialect, GatewayError, JsonText, Outcome, Proof, ReplyHead, Translator, UnitKind, Value, render,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn env(name: &str, default: &str) -> String {
    std::env::var(name).ok().filter(|v| !v.is_empty()).unwrap_or_else(|| default.to_owned())
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap()
}

/// What Python would answer to this error.
fn check_error(error: &GatewayError, answer: &Value) -> Result<(), String> {
    let shown = render(error, Dialect::OpenAi);
    let retry = shown.headers.iter().find(|(n, _)| *n == "x-should-retry").map(|(_, v)| &**v);
    let Some(want) = answer.get("error").and_then(Value::as_str) else {
        return Err(format!("refused: {error}"));
    };
    let status = answer.get("status").and_then(Value::as_u64);
    if status != Some(shown.status.into())
        || !same(&json(want.to_owned()), &json(shown.body))
        || retry != answer.get("retry").and_then(Value::as_str)
    {
        return Err(format!("error {error}, expected {status:?} {want}"));
    }
    Ok(())
}

fn check(case: &Value) -> Result<&'static str, String> {
    let (path, want) = (text(case, "path"), case.get("want").unwrap());
    let destination = case.get("destination").unwrap();
    let setting = |n: &str| destination.get(n).and_then(Value::as_str).map(str::to_owned);
    let key = text(case, "key");
    let target = target(text(case, "family"), text(case, "model"), key, &setting);
    let metered = case.get("metered").and_then(Value::as_bool).unwrap();
    let body = JsonText::client(text(case, "request").to_owned().into()).unwrap();
    let request = request(path, body);
    let answer = want.get("answer").unwrap();
    let sent = want.get("sent").filter(|s| !s.is_null());

    let prepared = match translator(&target, path, metered).prepare(&request, &target) {
        Ok(prepared) => prepared,
        Err(error) if sent.is_none() => {
            if error.proof != Proof::Unsent {
                return Err("a refusal without proof".into());
            }
            return check_error(&error, answer).map(|()| "refused");
        }
        Err(error) => return Err(format!("refused what Python sends: {error}")),
    };
    let Some(sent) = sent else { return Err(format!("sent what Python refuses: {answer:?}")) };

    if prepared.out.url != text(sent, "url") {
        return Err(format!("url {}", prepared.out.url));
    }
    let list = sent.get("headers").and_then(Value::as_array).unwrap();
    let pair = |h: &Value| {
        let h = h.as_array().unwrap();
        (h[0].as_str().unwrap().to_owned(), h[1].as_str().unwrap().to_owned())
    };
    if headers(&prepared.out, key) != list.iter().map(pair).collect::<Vec<_>>() {
        return Err(format!("headers {:?}", prepared.out.headers));
    }
    let body = prepared.out.body.to_bytes();
    if !same(&json(body.clone()), &json(text(sent, "body").to_owned())) {
        return Err(format!("body {body:?}\n  not {}", text(sent, "body")));
    }
    if let Some([unit, quantity]) = want.get("call").and_then(Value::as_array) {
        let name = |kind| if kind == UnitKind::Pages { "pages" } else { "tokens" };
        let units = prepared.call.units.map(|(kind, n)| (name(kind), n.to_string()));
        let expected = (unit.as_str().unwrap(), quantity.as_str().unwrap().to_owned());
        if units.as_ref() != Some(&expected) {
            return Err(format!("units {units:?}, expected {expected:?}"));
        }
    }

    let raw = base64::engine::general_purpose::STANDARD.decode(text(case, "reply")).unwrap();
    let status = case.get("status").and_then(Value::as_u64).unwrap() as u16;
    let reply = match prepared.reply.buffered(&ReplyHead { status, headers: vec![] }, raw.into()) {
        Ok(reply) => reply,
        Err(error) => {
            if error.proof != Proof::Unknown {
                return Err("a rejected reply with proof".into());
            }
            return check_error(&error, answer).map(|()| "rejected");
        }
    };
    let Some(expected) = answer.get("body").and_then(Value::as_str) else {
        return Err(format!("accepted what Python rejects: {answer:?}"));
    };
    let mut got = json(reply.body.clone());
    let expected = json(expected.to_owned());
    if expected.get("id").is_some_and(|id| id.as_str() == Some("UUID")) {
        if got.get("id").and_then(Value::as_str).is_none_or(|id| id.len() != 36) {
            return Err("no identifier".into());
        }
        got.set("id", "UUID".into());
    }
    if !same(&got, &expected) {
        return Err(format!("answer {:?}\n  not {:?}", reply.body, text(answer, "body")));
    }
    if Some(u64::from(reply.status)) != answer.get("status").and_then(Value::as_u64) {
        return Err(format!("status {}", reply.status));
    }
    if let Some(outcome) = want.get("outcome").filter(|o| !o.is_null()) {
        check_outcome(&reply.outcome, &measure(request.op, &reply.body).unwrap(), outcome)?;
    }
    Ok("answered")
}

fn check_outcome(
    got: &Outcome,
    measured: &gw_prov_units::Measured,
    want: &Value,
) -> Result<(), String> {
    let number = |name: &str| want.get(name).and_then(Value::as_str).map(str::to_owned);
    let proof = match got.proof {
        Proof::Final(usage) if usage.completion == 0 => Some(usage.prompt.to_string()),
        Proof::Unknown => None,
        other => return Err(format!("{other:?}")),
    };
    // Counts above 64 bits can't be charged here. See the notes.
    let expected = number("proof").filter(|n| n.parse::<u64>().is_ok());
    let shown = |n: Option<u128>| n.map(|n| n.to_string());
    let clip = |n: Option<String>| n.map(|n| if n.len() > 38 { i128::MAX.to_string() } else { n });
    let pairs = [
        ("proof", proof, expected),
        ("actual", shown(measured.actual), number("actual")),
        ("prompt", shown(measured.prompt), number("prompt")),
        ("completion", shown(measured.completion), number("completion")),
        ("total", shown(measured.total), number("total")),
        ("search_units", shown(measured.search_units), number("search_units")),
        (
            "unverified",
            Some(measured.unverified.to_string()),
            want.get("unverified").and_then(Value::as_bool).map(|b| b.to_string()),
        ),
    ];
    for (name, got, want) in pairs {
        if got != clip(want.clone()) {
            return Err(format!("{name} {got:?}, expected {want:?}"));
        }
    }
    Ok(())
}

#[test]
fn agrees_with_python() {
    if std::env::var_os("PYTHONPATH").is_none() {
        println!("PYTHONPATH is not set: nothing compared");
        return;
    }
    let (seed, cases) = (env("UNITS_SEED", "1"), env("UNITS_CASES", "5000"));
    let mut child = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle.py"))
        .args([&seed, &cases])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut counts = BTreeMap::<&str, usize>::new();
    let mut wrong = Vec::new();
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        let line = line.unwrap();
        let case = json(line.clone());
        match check(&case) {
            Ok(kind) => *counts.entry(kind).or_default() += 1,
            Err(what) => {
                *counts.entry("different").or_default() += 1;
                if wrong.len() < 12 {
                    let reply = base64::engine::general_purpose::STANDARD;
                    let reply = reply.decode(text(&case, "reply")).unwrap();
                    wrong.push(format!(
                        "{} {} {} metered={:?}\n  {what}\n  request {}\n  reply {}",
                        text(&case, "family"),
                        text(&case, "path"),
                        text(&case, "model"),
                        case.get("metered"),
                        text(&case, "request"),
                        String::from_utf8_lossy(&reply),
                    ));
                }
            }
        }
    }
    assert!(child.wait().unwrap().success());
    println!("seed {seed}: {counts:?}");
    assert_eq!(counts.values().sum::<usize>().to_string(), cases);
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[test]
fn cache_keys_agree_with_python() {
    if std::env::var_os("PYTHONPATH").is_none() {
        return;
    }
    let script = "
from forgebench_gateway.gateway_core.embedding_cache import EmbeddingCache
for client in ('', 'client-a', 'é' * 40):
    print(EmbeddingCache.key(bytes(range(32)), bytes(32), client, b'{\"input\": \"a\"}').hex())";
    let out = Command::new("python3").args(["-c", script]).output().unwrap();
    let scope: [u8; 32] = std::array::from_fn(|i| i as u8);
    let keys = ["", "client-a", &"é".repeat(40)].map(|client| {
        let key = cache_key(&scope, &[0; 32], client, br#"{"input": "a"}"#);
        key.iter().map(|b| format!("{b:02x}")).collect::<String>()
    });
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), keys.join("\n"));
}

#[test]
fn random_bytes_never_panic() {
    let names = [("openai", "/v1/embeddings"), ("mistral", "/v1/ocr"), ("cohere", "/v1/rerank")];
    let mut state = 7u64;
    let mut next = move || {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (state >> 33) as usize
    };
    let whole = br#"{"model":"a","input":["x\u00e9",1],"documents":[{"text":"b"}],"query":"q","results":[]}"#;
    for _ in 0..20_000 {
        let mut raw = whole.to_vec();
        for _ in 0..1 + next() % 3 {
            let at = next() % raw.len();
            raw[at] = br#"{}[]",:\ 0e"#[next() % 11];
        }
        let raw = Bytes::from(raw);
        let (family, path) = names[next() % 3];
        let target = target(family, "m", "k", &|_| None);
        if let Ok(body) = JsonText::client(raw.clone()) {
            let _ = translator(&target, path, true).prepare(&request(path, body), &target);
        }
        let _ = measure(common::operation(path), &raw);
    }
}
