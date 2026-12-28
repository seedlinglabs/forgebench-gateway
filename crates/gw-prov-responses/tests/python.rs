//! Compares random requests and replies with the Python gateway. Needs PYTHONPATH; without it the
//! test does nothing. RESPONSES_SEED and RESPONSES_CASES choose the cases.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use base64::Engine;
use common::{Answer, End, run};
use gw_golden::sse;
use gw_prov_responses::{PAIRS, Responses};
use gw_types::{
    Destination, JsonText, Operation, Proof, PyStyle, ReplyHead, Secret, State, Target, Value,
    py_dumps,
};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::process::Command;
use std::time::Duration;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str {
    value.get(name).and_then(Value::as_str).unwrap_or_default()
}

fn bytes(value: Option<&Value>) -> Vec<u8> {
    let text = value.and_then(Value::as_str).unwrap();
    base64::engine::general_purpose::STANDARD.decode(text).unwrap()
}

/// The meaning of JSON text: numbers and escapes in one form, members in order.
fn meaning(json: &[u8]) -> String {
    JsonText::provider(json.to_vec().into())
        .ok()
        .and_then(|json| py_dumps(&json.value(), PyStyle::CompactUnicode).ok())
        .unwrap_or_else(|| String::from_utf8_lossy(json).into_owned())
}

/// What a client reads from a stream.
fn events(stream: &[u8]) -> Vec<(String, String)> {
    let (events, tail) = sse::events(stream);
    let mut all: Vec<_> =
        events.into_iter().map(|e| (e.name, meaning(e.data.as_bytes()))).collect();
    if !tail.is_empty() {
        // An event that was never finished. Clients drop it.
        let (tail, _) = sse::events(&[&tail, &b"\n\n"[..]].concat());
        all.extend(tail.into_iter().map(|e| ("tail".into(), meaning(e.data.as_bytes()))));
    }
    all
}

fn target(case: &Value) -> Target {
    let place = case.get("destination").unwrap();
    let get = |name| text(place, name).to_owned();
    let family = PAIRS.iter().find(|(f, _)| f.0 == text(case, "family")).unwrap().0;
    let destination = match family.0 {
        "azure" => {
            Destination::Azure { resource: get("resource"), api_version: Some(get("api_version")) }
        }
        "bedrock_mantle" => Destination::Mantle { region: get("region") },
        "openai_compatible_responses" => Destination::Customer { host: get("host") },
        _ => Destination::Fixed,
    };
    Target {
        family,
        model: text(case, "model").into(),
        key: Secret::new(text(case, "key")),
        destination,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

/// Whether two texts share a run of this many bytes.
fn share(haystack: &[u8], secret: &str, run: usize) -> bool {
    let set: std::collections::HashSet<&[u8]> = secret.as_bytes().windows(run).collect();
    haystack.windows(run).any(|w| set.contains(w))
}

/// Checks one case. The result names what was compared, or says what differs.
fn check(case: &Value, chunks: &[Vec<u8>]) -> Result<&'static str, String> {
    let expected = case.get("expected").unwrap();
    let crash = expected.get("crash").is_some_and(|c| *c != Value::Bool(false));
    let target = target(case);
    let op = match text(case, "path") {
        "/v1/responses" => Operation::Responses,
        "/v1/responses/compact" => Operation::Compact,
        _ => Operation::InputTokens,
    };
    let reply = case.get("reply").unwrap();
    let pairs = |value: &Value| -> Vec<(String, String)> {
        let list = value.as_array().unwrap().iter().map(|pair| pair.as_array().unwrap());
        list.map(|p| (p[0].as_str().unwrap().into(), p[1].as_str().unwrap().into())).collect()
    };
    let head = ReplyHead {
        status: reply.get("status").and_then(Value::as_u64).unwrap() as u16,
        headers: pairs(reply.get("headers").unwrap()),
    };
    let end = if text(reply, "end") == "clean" { End::Clean } else { End::Broken };
    let body = JsonText::client(text(case, "body").to_owned().into()).map_err(|e| e.to_string())?;
    let seen =
        run(Responses::new(target.family, op).unwrap(), &target, body, Some((&head, chunks, end)));
    let seen = match seen {
        Ok(seen) => seen,
        Err(error) => {
            if case.get("sent").is_some_and(|sent| !sent.is_null()) {
                return Err(format!("refused: {error}, but Python sent it"));
            }
            if crash {
                return Ok("Python crashed, refused here");
            }
            let same = expected.get("error").and_then(Value::as_u64) == error.status.map(u64::from)
                && text(expected, "message") == error.message;
            return if same { Ok("refusal") } else { Err(format!("other refusal: {error}")) };
        }
    };
    let sent = case.get("sent").filter(|sent| !sent.is_null()).ok_or("sent, but Python refused")?;
    let mut headers = seen.headers.clone();
    headers.sort();
    if text(sent, "url") != seen.url || pairs(sent.get("headers").unwrap()) != headers {
        return Err(format!("url or headers: {} {headers:?}", seen.url));
    }
    let body = bytes(sent.get("body"));
    if meaning(&body) != meaning(&seen.body) {
        return Err(format!("provider body: {}", String::from_utf8_lossy(&seen.body)));
    }
    let call = expected.get("call").ok_or("no call")?;
    let number = |n: Option<u64>| n.map_or(Value::Null, Value::from);
    let ours = [
        ("stream", seen.call.stream.into()),
        ("prompt", seen.call.prompt_tokens.into()),
        ("completion", seen.call.completion_tokens.into()),
        ("text", seen.call.bound.text.into()),
        ("unbounded", seen.call.bound.unbounded.into()),
        ("cache_writes", seen.call.bound.cache_writes.into()),
        ("requested", number(seen.call.requested_output)),
        ("model", (&*seen.call.upstream_model).into()),
        ("full", number(seen.call.full_input)),
    ];
    for (name, value) in ours {
        // Beyond 64 bits the limit becomes the largest one, which no budget covers.
        let huge = |v: &Value| v.as_number().is_some_and(|n| n.as_u64().is_none() && n.is_int());
        if name == "requested" && value == u64::MAX.into() && call.get(name).is_some_and(huge) {
            continue;
        }
        // Intended: a web search doesn't make a request unbounded any more. The server counts,
        // limits and prices it apart, as Python does since da69989.
        let search = || text(case, "body").contains("\"web_search\"");
        if name == "unbounded"
            && value == false.into()
            && call.get(name) == Some(&true.into())
            && search()
        {
            continue;
        }
        if call.get(name) != Some(&value) {
            return Err(format!("call.{name}: {value:?} instead of {:?}", call.get(name)));
        }
    }
    let Some(answer) = seen.answer else {
        // The provider client makes this error.
        let same = expected.get("error").is_some_and(Value::is_null);
        return if same { Ok("lost reply") } else { Err("no answer".into()) };
    };
    leaks(case, &answer)?;
    if crash {
        let refused = answer.error.is_some()
            || !answer.clean
            || target.family.0 == "openai_compatible_responses";
        return if refused {
            Ok("Python crashed, refused here")
        } else {
            Err("Python crashed".into())
        };
    }
    outcome(expected, &answer)?;
    if let Some(error) = &answer.error {
        let field = |name: &str| expected.get(name).and_then(Value::as_str).map(str::to_owned);
        let rejected = error.kind == gw_types::ErrorKind::ReplyRejected;
        let same = expected.get("error").and_then(Value::as_u64) == error.status.map(u64::from)
            && text(expected, "message") == error.message
            && expected.get("rejected") == Some(&rejected.into())
            && field("code") == error.code
            && field("type") == error.provider_type
            && field("retry") == error.retry_after;
        return if same { Ok("error") } else { Err(format!("other error: {error:?}")) };
    }
    if answer.stream {
        if expected.get("stream").is_none() {
            return Err("a stream, but Python refused".into());
        }
        if expected.get("clean") != Some(&answer.clean.into()) {
            return Err(format!("clean: {}", answer.clean));
        }
        let (a, b) = (events(&bytes(expected.get("stream"))), events(&answer.body));
        if a != b {
            let at = a.iter().zip(&b).position(|(a, b)| a != b).unwrap_or(a.len().min(b.len()));
            return Err(format!("event {at}:\n  {:?}\n  {:?}", a.get(at), b.get(at)));
        }
        return Ok("stream");
    }
    if expected.get("status").and_then(Value::as_u64) != Some(answer.status.into()) {
        return Err("status".into());
    }
    let theirs = bytes(expected.get("body"));
    if meaning(&theirs) == meaning(&answer.body) {
        Ok("reply")
    } else {
        Err(format!("body: {}", String::from_utf8_lossy(&answer.body)))
    }
}

fn outcome(expected: &Value, answer: &Answer) -> Result<(), String> {
    let theirs = expected.get("outcome").ok_or("no outcome")?;
    let state = match answer.outcome.state {
        State::Complete => "complete",
        State::Failed => "failed",
        State::Interrupted => "interrupted",
        State::Incomplete => "incomplete",
    };
    let proof = match answer.outcome.proof {
        Proof::Final(usage) => Value::Array(vec![usage.prompt.into(), usage.completion.into()]),
        Proof::Unknown => Value::Null,
        other => return Err(format!("{other:?}")),
    };
    if theirs.get("proof") != Some(&proof) {
        return Err(format!("proof: {proof:?} instead of {:?}", theirs.get("proof")));
    }
    // GatewayError has no place for the state of a reply that only the client can't have.
    let encoding = text(expected, "message").contains("could not be encoded");
    if !encoding && text(theirs, "state") != state {
        return Err(format!("state: {state} instead of {}", text(theirs, "state")));
    }
    Ok(())
}

/// No failure may show the key or a payload, nor 31 bytes of one.
fn leaks(case: &Value, answer: &Answer) -> Result<(), String> {
    let sealed = case.get("sealed").and_then(Value::as_array).unwrap();
    // A finished compaction returns payloads on purpose.
    if text(case, "path") == "/v1/responses/compact" && answer.error.is_none() {
        return Ok(());
    }
    // Events that report no failure pass as they came, comments included.
    let failures: Vec<u8> = if answer.stream {
        let (events, _) = sse::events(&answer.body);
        let failed = |data: &str| {
            let some = |v: Option<&Value>| v.is_some_and(|v| !v.is_null());
            JsonText::client(data.to_owned().into()).is_ok_and(|json| {
                let event = json.value();
                let response = event.get("response").cloned().unwrap_or(Value::Null);
                ["error", "response.error", "response.failed"].contains(&text(&event, "type"))
                    || some(event.get("error"))
                    || some(response.get("error"))
                    || text(&response, "status") == "failed"
            })
        };
        events.into_iter().filter(|e| failed(&e.data)).flat_map(|e| e.data.into_bytes()).collect()
    } else {
        answer.body.clone()
    };
    for value in sealed.iter().filter_map(Value::as_str) {
        if share(&failures, value, 31) {
            return Err(format!("LEAK of a payload: {}", String::from_utf8_lossy(&failures)));
        }
    }
    if share(&failures, text(case, "key"), text(case, "key").len()) {
        return Err(format!("LEAK of the key: {}", String::from_utf8_lossy(&failures)));
    }
    Ok(())
}

/// Python shows the key or a quote of a payload in a failure. This crate hides it on purpose.
fn python_leaks(case: &Value) -> bool {
    let expected = case.get("expected").unwrap();
    let shown = match (expected.get("stream"), expected.get("body")) {
        (Some(_), _) => bytes(expected.get("stream")),
        (_, Some(_)) => bytes(expected.get("body")),
        _ => ["code", "type", "message"].map(|name| text(expected, name)).concat().into_bytes(),
    };
    let sealed = case.get("sealed").and_then(Value::as_array).unwrap();
    let key = text(case, "key");
    share(&shown, key, key.len())
        || share(&shown, "sk-abcdefgh12345", 16)
        || sealed.iter().filter_map(Value::as_str).any(|value| share(&shown, value, 16))
}

#[test]
fn python_agrees() {
    if std::env::var_os("PYTHONPATH").is_none() {
        println!("PYTHONPATH is not set: nothing compared");
        return;
    }
    let out = std::env::temp_dir().join(format!("responses-{}.jsonl", std::process::id()));
    let status = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle.py"))
        .arg(&out)
        .args([env("RESPONSES_SEED", "1"), env("RESPONSES_CASES", "3000")])
        .status()
        .unwrap();
    assert!(status.success());
    let mut kinds = BTreeMap::<String, usize>::new();
    let mut found = Vec::new();
    let (mut total, mut runs) = (0, 0);
    for line in BufReader::new(std::fs::File::open(&out).unwrap()).lines() {
        let line = line.unwrap();
        let case = JsonText::client(line.clone().into()).unwrap().value();
        total += 1;
        let chunks: Vec<Vec<u8>> = case
            .get("reply")
            .and_then(|r| r.get("chunks"))
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .map(|chunk| bytes(Some(chunk)))
            .collect();
        let whole = chunks.concat();
        let huge = String::from_utf8_lossy(&whole).contains("100000000000000000000");
        let single = whole.iter().map(|b| vec![*b]).collect();
        let odd = whole.chunks(1 + total % 97).map(<[u8]>::to_vec).collect();
        let mut result = Ok("");
        for chunks in [chunks, vec![whole], single, odd] {
            runs += 1;
            let checked = std::panic::AssertUnwindSafe(|| check(&case, &chunks));
            result = std::panic::catch_unwind(checked).unwrap_or(Err("panicked".into()));
            if result.is_err() {
                break;
            }
        }
        let family = format!("{:28}", text(&case, "family"));
        match result {
            Ok(kind) => *kinds.entry(format!("{family} {kind}")).or_default() += 1,
            Err(what)
                if ["event", "body", "other error", "clean", "proof", "state"]
                    .iter()
                    .any(|kind| what.starts_with(kind))
                    && python_leaks(&case) =>
            {
                *kinds.entry(format!("{family} hidden here, shown by Python")).or_default() += 1;
            }
            // Python counts without a limit. Here such a counter is no proof, and a customer's
            // event with such a number is refused.
            Err(what)
                if huge
                    && (what.starts_with("proof: Null")
                        || text(&case, "family") == "openai_compatible_responses") =>
            {
                *kinds.entry(format!("{family} counter beyond 64 bits")).or_default() += 1;
            }
            Err(what) => found.push((what, line)),
        }
    }
    println!("{total} cases, {runs} runs, {} differences", found.len());
    for (kind, n) in &kinds {
        println!("{n:7} {kind}");
    }
    let mut differences = BTreeMap::<String, usize>::new();
    for (what, _) in &found {
        let start: String = what.chars().take(110).collect();
        *differences.entry(start.replace('\n', " ")).or_default() += 1;
    }
    for (what, n) in &differences {
        println!("{n:7} DIFFERENT {what}");
    }
    for (what, line) in found.iter().take(8) {
        let case = JsonText::client(line.clone().into()).unwrap().value();
        let chunks = case.get("reply").and_then(|r| r.get("chunks")).and_then(Value::as_array);
        let raw = chunks.unwrap().iter().flat_map(|c| bytes(Some(c))).collect::<Vec<_>>();
        println!("\n### {what:.900}\n{} {:.500}", text(&case, "family"), text(&case, "body"));
        println!("reply: {:.1200}", format!("{:?}", String::from_utf8_lossy(&raw)));
    }
    let _ = std::fs::remove_file(&out);
    assert!(found.is_empty());
}
