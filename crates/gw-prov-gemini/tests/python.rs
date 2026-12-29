//! The same generated inputs through Python and through this crate.
//!
//! Needs `python3` with the gateway on `PYTHONPATH`. Set `GW_DIFF` to
//! multiply the counts and `GW_SEED` for other inputs.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use base64::Engine;
use bytes::Bytes;
use common::{make, translator, value};
use gw_prov_gemini::portable_history;
use gw_types::{
    ApiRequest, AuthStyle, Call, ErrorKind, GatewayError, JsonText, Operation, Proof, ReplyHead,
    State, Value,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};

fn setting(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

/// Run the oracle and hand over each line.
fn oracle(kind: &str, count: u64, mut each: impl FnMut(&Value)) {
    let count = count * setting("GW_DIFF", 1);
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle.py");
    let mut child = Command::new("python3")
        .args([script, kind, &setting("GW_SEED", 1).to_string(), &count.to_string()])
        .env("PYTHONHASHSEED", "0")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut seen = 0;
    for line in BufReader::new(child.stdout.take().unwrap()).lines() {
        seen += 1;
        each(&value(line.unwrap().as_bytes()).unwrap());
    }
    assert!(child.wait().unwrap().success());
    assert!(kind == "options" || seen == count, "{seen} of {count}");
}

fn text<'v>(value: &'v Value, name: &str) -> &'v str {
    value.get(name).and_then(Value::as_str).unwrap()
}

/// The same identifier shape, for the ones each side invents.
fn invented(a: &str, b: &str) -> bool {
    let hex = |text: &str, prefix: &str, len: usize| {
        text.strip_prefix(prefix).is_some_and(|rest| {
            rest.len() == len && rest.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
        })
    };
    let split = |text: &str| -> (String, String) {
        let (id, rest) = text.split_once("__thought__").unwrap_or((text, ""));
        (id.to_owned(), rest.to_owned())
    };
    let ((a, a_rest), (b, b_rest)) = (split(a), split(b));
    a_rest == b_rest
        && [("chatcmpl-", 36), ("call_", 28)]
            .iter()
            .any(|(prefix, len)| hex(&a, prefix, *len) && hex(&b, prefix, *len))
}

/// Equal JSON. `free` ignores the order of members and what each side invents.
fn same(a: &Value, b: &Value, free: bool) -> bool {
    match (a, b) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b, free))
        }
        (Value::Object(a), Value::Object(b)) if free => {
            a.len() == b.len()
                && a.iter().all(|(key, a)| {
                    b.iter().find(|(k, _)| k == key).is_some_and(|(_, b)| {
                        key == "created" && a.as_u64().is_some() && b.as_u64().is_some()
                            || same(a, b, free)
                    })
                })
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|((k, a), (l, b))| k == l && same(a, b, free))
        }
        (Value::String(a), Value::String(b)) => a == b || free && invented(a, b),
        _ => a == b,
    }
}

#[derive(Default)]
struct Tally {
    counts: BTreeMap<String, u64>,
    wrong: Vec<String>,
}

impl Tally {
    fn add(&mut self, what: &str) {
        *self.counts.entry(what.to_owned()).or_default() += 1;
    }
    fn wrong(&mut self, line: &Value, what: String) {
        self.add("WRONG");
        if self.wrong.len() < 5 {
            let show = |name| line.get(name).and_then(Value::as_str).unwrap_or("").to_owned();
            let answer = base64::engine::general_purpose::STANDARD.decode(show("answer")).unwrap();
            self.wrong.push(format!(
                "{what}\n  model {}/{}\n  body {}\n  answer {}",
                show("family"),
                show("model"),
                show("body"),
                String::from_utf8_lossy(&answer),
            ));
        }
    }
    fn finish(self, kind: &str) {
        println!("{kind}: {:?}", self.counts);
        assert!(self.wrong.is_empty(), "{}", self.wrong.join("\n\n"));
    }
}

fn check_error(expected: &Value, error: &GatewayError) -> Result<(), String> {
    if expected.get("crash").is_some() {
        return Ok(());
    }
    let status = expected.get("status").and_then(Value::as_u64).unwrap_or(502);
    let rejected = expected.get("rejected") == Some(&Value::Bool(true));
    if (u64::from(error.http_status()), &*error.message) != (status, text(expected, "message"))
        || rejected != (error.kind == ErrorKind::ReplyRejected)
    {
        return Err(format!("expected {expected:?}\n  got {error:?}"));
    }
    Ok(())
}

fn check_call(expected: &Value, call: &Call) -> Result<(), String> {
    let number = |name| expected.get(name).and_then(Value::as_u64);
    let flag = |name| expected.get(name).and_then(Value::as_bool);
    let good = if let Some(units) = number("units") {
        call.units.map(|(_, n)| n) == Some(units)
    } else {
        // Python's integers have no limit. Ours stop at 64 bits, which no budget covers.
        let capped = |name| match expected.get(name) {
            Some(Value::Number(n)) => Some(n.as_u64().unwrap_or(u64::MAX)),
            _ => None,
        };
        number("prompt") == Some(call.prompt_tokens)
            && capped("completion") == Some(call.completion_tokens)
            && number("text") == Some(call.bound.text)
            && flag("unbounded") == Some(call.bound.unbounded)
            && flag("media") == Some(call.bound.has_media)
            && flag("cache_writes") == Some(call.bound.cache_writes)
            && capped("requested") == call.requested_output
            && number("full").is_none_or(|n| Some(n) == call.full_input)
    };
    if good { Ok(()) } else { Err(format!("expected {expected:?}\n  got {call:?}")) }
}

/// What the recorded outcome proves.
fn proof(outcome: &Value) -> Option<(u64, u64)> {
    if outcome.get("final").and_then(Value::as_bool) == Some(false)
        && outcome.get("stream").is_some()
    {
        return None;
    }
    let usage = outcome.get("usage")?;
    let prompt = usage.get("prompt_tokens")?.as_u64()?;
    let completion = usage.get("completion_tokens")?.as_u64()?;
    let total = usage.get("total_tokens");
    total
        .is_none_or(|t| t.as_u64() == prompt.checked_add(completion))
        .then_some((prompt, completion))
}

fn events(stream: &str) -> Vec<Option<Value>> {
    stream
        .split_terminator("\n\n")
        .map(|event| JsonText::provider(Bytes::from(event[6..].to_owned())).ok().map(|t| t.value()))
        .collect()
}

/// Compare one line. Says what kind of agreement it was.
fn check(line: &Value, set_order: &mut u64) -> Result<&'static str, String> {
    let (family, body) = (text(line, "family"), text(line, "body"));
    let Ok(parsed) = JsonText::client(body.to_owned().into()) else {
        return Ok("not client JSON");
    };
    let embeddings = line.get("call").is_some_and(|call| call.get("units").is_some())
        || value(body.as_bytes()).unwrap().get("input").is_some();
    let key = match family {
        "gemini" => "test-key-1234567",
        "vertex" => "ya29.test-token",
        _ => "test-express-key",
    };
    let target = make(family, text(line, "model"), key, ("my-project", "us-central1"));
    let request = ApiRequest {
        op: if embeddings { Operation::Embeddings } else { Operation::Chat },
        alias: "public-alias".into(),
        stream: false,
        text: parsed,
        upload: None,
        headers: vec![],
    };
    let reply = line.get("reply").unwrap();
    let sent = line.get("sent");
    let prepared = match translator(family, embeddings).prepare(&request, &target) {
        Ok(prepared) => prepared,
        Err(error) => {
            if sent.is_some() {
                return Err(format!("we refused what Python sent: {error:?}"));
            }
            let expected = reply.get("error").unwrap();
            check_error(expected, &error)?;
            return Ok(if expected.get("crash").is_some() {
                "Python crashed, we refused"
            } else {
                "refused"
            });
        }
    };
    let Some(sent) = sent else {
        return Err(format!(
            "we sent what Python refused: {reply:?}\n  {:?}",
            prepared.out.body.to_bytes()
        ));
    };
    check_call(line.get("call").unwrap(), &prepared.call)?;

    let out = &prepared.out;
    let mut headers: Vec<(String, String)> =
        out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone())).collect();
    headers.push(match out.auth {
        AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
        _ => ("x-goog-api-key".into(), key.into()),
    });
    // `accept: */*` is what Python's client adds by itself.
    headers.retain(|(name, value)| (&**name, &**value) != ("accept", "*/*"));
    headers.sort();
    let pairs = sent.get("headers").and_then(Value::as_array).unwrap().iter();
    let expected: Vec<_> = pairs
        .map(|pair| pair.as_array().unwrap().iter().map(|v| v.as_str().unwrap().to_owned()))
        .map(|mut pair| (pair.next().unwrap(), pair.next().unwrap()))
        .collect();
    if out.url != text(sent, "url") || headers != expected {
        return Err(format!(
            "expected {} {expected:?}\n  got {} {headers:?}",
            text(sent, "url"),
            out.url
        ));
    }
    let ours = value(&out.body.to_bytes()).unwrap();
    let theirs = value(text(sent, "body").as_bytes()).unwrap();
    if !same(&theirs, &ours, false) {
        // Python moves members into type branches in the random order of a set.
        if !(same(&theirs, &ours, true) && body.contains("\"type\": [")) {
            return Err(format!(
                "expected {}\n  got {:?}",
                text(sent, "body"),
                out.body.to_bytes()
            ));
        }
        *set_order += 1;
    }

    let answer = base64::engine::general_purpose::STANDARD.decode(text(line, "answer")).unwrap();
    if answer == b"{}" {
        return Ok("sent");
    }
    let head = ReplyHead { status: 200, headers: vec![] };
    let outcome = line.get("outcome").unwrap();
    let stream = prepared.call.stream;
    if !stream {
        let expected = reply.get("body").and_then(Value::as_str);
        return match (prepared.reply.buffered(&head, answer.into()), expected) {
            (Ok(done), Some(expected)) => {
                let theirs = value(expected.as_bytes()).ok_or("we encoded what Python can't")?;
                let ours = value(&done.body).ok_or("our reply isn't JSON")?;
                if !same(&theirs, &ours, true) {
                    return Err(format!("expected {expected}\n  got {:?}", done.body));
                }
                check_proof(proof(outcome), done.outcome.proof)?;
                Ok("reply")
            }
            (Err(error), Some(expected)) if error.message.contains("could not be encoded") => {
                if value(expected.as_bytes()).is_some() {
                    return Err(format!("could not encode {expected}"));
                }
                check_proof(proof(outcome), error.proof)?;
                Ok("reply that JSON can't hold")
            }
            (Err(error), None) => {
                check_error(reply.get("error").unwrap(), &error)?;
                Ok("reply rejected")
            }
            (Ok(done), None) => Err(format!("expected {reply:?}\n  got {:?}", done.body)),
            (Err(error), Some(expected)) => Err(format!("expected {expected}\n  got {error:?}")),
        };
    }
    let mut stage = prepared.reply.stream(&head);
    let mut out = Vec::new();
    let mut result = Ok(());
    // Uneven pieces that depend on nothing but the input.
    let mut rest = &answer[..];
    let mut step = 1 + answer.len() % 7;
    while result.is_ok() && !rest.is_empty() {
        let (piece, tail) = rest.split_at(step.min(rest.len()));
        result = stage.feed(piece, &mut out);
        rest = tail;
        step = step * 5 % 211 + 1;
    }
    let result = result.and_then(|()| stage.finish(&mut out));
    let ours = String::from_utf8(out).unwrap();
    let theirs = text(reply, "stream");
    let (left, right) = (events(theirs), events(&ours));
    let equal = left.len() == right.len()
        && left.iter().zip(&right).all(|(a, b)| match (a, b) {
            (Some(a), Some(b)) => same(a, b, true),
            (None, None) => true,
            _ => false,
        });
    // `dict.update` also takes a list of pairs. We refuse any usage that isn't an object.
    let answer = String::from_utf8_lossy(&answer);
    let listed = ["\"usageMetadata\":[", "\"usageMetadata\": ["].iter().any(|s| answer.contains(s));
    if listed && result.as_ref().is_err_and(|e| e.message.starts_with("malformed")) {
        return Ok("usage as a list, refused");
    }
    if !equal {
        return Err(format!(
            "expected {theirs}\n  got {ours}\n  {result:?} {:?}",
            reply.get("error")
        ));
    }
    match (result, reply.get("error")) {
        (Ok(done), None) => {
            let expected = proof(outcome)
                .filter(|_| outcome.get("final").and_then(Value::as_bool) == Some(true));
            check_proof(expected, done.proof)?;
            if (done.state == State::Complete) != (text(outcome, "state") == "complete") {
                return Err(format!("expected {outcome:?}\n  got {done:?}"));
            }
            Ok(if expected.is_some() { "stream with proof" } else { "stream without proof" })
        }
        (Err(error), Some(expected)) => {
            check_error(expected, &error)?;
            Ok("stream broken off")
        }
        (result, error) => Err(format!("expected {error:?}\n  got {result:?}")),
    }
}

fn check_proof(expected: Option<(u64, u64)>, proof: Proof) -> Result<(), String> {
    let ours = match proof {
        Proof::Final(usage) => Some((usage.prompt, usage.completion)),
        _ => None,
    };
    if ours == expected { Ok(()) } else { Err(format!("proof {expected:?}, got {ours:?}")) }
}

fn compare(kind: &str, count: u64) {
    let mut tally = Tally::default();
    let mut set_order = 0;
    oracle(kind, count, |line| match check(line, &mut set_order) {
        Ok(what) => tally.add(what),
        Err(what) => tally.wrong(line, what),
    });
    println!("{kind}: {set_order} equal but for the order Python takes from a set");
    tally.finish(kind);
}

#[test]
#[ignore = "needs the Python gateway"]
fn schemas() {
    compare("schema", 12_000);
}

#[test]
#[ignore = "needs the Python gateway"]
fn requests() {
    compare("request", 20_000);
}

#[test]
#[ignore = "needs the Python gateway"]
fn replies() {
    compare("reply", 10_000);
}

#[test]
#[ignore = "needs the Python gateway"]
fn streams() {
    compare("stream", 10_000);
}

#[test]
#[ignore = "needs the Python gateway"]
fn embeddings() {
    compare("embedding", 5_000);
}

#[test]
#[ignore = "needs the Python gateway"]
fn history() {
    let mut tally = Tally::default();
    oracle("history", 10_000, |line| {
        let input = value(text(line, "input").as_bytes()).unwrap();
        let ours = portable_history(input.as_array().unwrap());
        let good = match (&ours, line.get("error")) {
            (Err(error), Some(expected)) => expected.as_str() == Some(&error.message),
            (Ok(ours), None) => {
                let theirs = line.get("output").and_then(Value::as_str);
                theirs.map(|t| value(t.as_bytes()).unwrap()) == ours.clone().map(Value::Array)
            }
            _ => false,
        };
        match (good, &ours) {
            (false, _) => tally.wrong(line, format!("{line:?}\n  got {ours:?}")),
            (_, Err(_)) => tally.add("refused"),
            (_, Ok(None)) => tally.add("unchanged"),
            (_, Ok(Some(_))) => tally.add("rewritten"),
        }
    });
    tally.finish("history");
}

#[test]
#[ignore = "needs the Python gateway"]
fn options() {
    let mut seen = 0;
    oracle("options", 1, |line| {
        let (family, model) = (text(line, "family"), text(line, "model"));
        let ours = translator(family, false).chat_options(model);
        let theirs: Vec<_> = line
            .get("options")
            .and_then(Value::as_array)
            .unwrap_or_default()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert_eq!(ours, theirs, "{family}/{model}");
        seen += 1;
    });
    println!("options: {seen} models");
}
