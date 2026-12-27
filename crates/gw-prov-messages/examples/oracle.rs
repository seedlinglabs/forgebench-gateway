//! Answers the cases of tests/py/differential.py, one JSON line each.
//!
//! Every stream runs whole, byte by byte and at random cuts. The answer says if they differed.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

#[path = "../tests/common/mod.rs"]
mod common;

use bytes::Bytes;
use common::{Streamed, drive, provider_error};
use gw_prov_messages as p16;
use gw_types::{
    ApiRequest, Destination, Dialect, Family, GatewayError, JsonText, Operation, Outcome, Proof,
    Registry, ReplyHead, Secret, StreamStage, Target, render,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::time::Duration;

/// Bytes travel as text with one character for each.
fn bytes(value: &Value) -> Vec<u8> {
    value.as_str().unwrap().chars().map(|c| c as u8).collect()
}
fn text(bytes: &[u8]) -> Value {
    bytes.iter().map(|b| char::from(*b)).collect::<String>().into()
}
fn names(value: &Value) -> Option<BTreeSet<String>> {
    let names = value.as_array()?;
    Some(names.iter().map(|name| name.as_str().unwrap().to_owned()).collect())
}

fn refused(error: &GatewayError) -> Value {
    refusal(error, Dialect::Anthropic)
}
fn refusal(error: &GatewayError, dialect: Dialect) -> Value {
    let reply = render(error, dialect);
    json!({"status": reply.status, "body": text(&reply.body), "retry": reply.headers.iter().all(|(n, _)| *n != "x-should-retry")})
}
fn proof(outcome: Outcome) -> Value {
    let usage = match outcome.proof {
        Proof::Final(u) => json!([u.prompt, u.completion]),
        _ => Value::Null,
    };
    json!([format!("{:?}", outcome.state).to_lowercase(), usage])
}

struct Dice(u64);
impl Dice {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

fn cuts(whole: &[u8], seed: u64) -> Vec<Vec<Vec<u8>>> {
    let mut all = vec![vec![whole.to_vec()], whole.iter().map(|b| vec![*b]).collect()];
    let mut dice = Dice(seed | 1);
    for n in [1, 4, 25] {
        let mut at: Vec<_> = (0..n).map(|_| dice.below(whole.len() + 1)).collect();
        at.extend([0, whole.len()]);
        at.sort_unstable();
        all.push(at.windows(2).map(|w| whole[w[0]..w[1]].to_vec()).collect());
    }
    all
}

fn stream(
    make: &dyn Fn() -> Box<dyn StreamStage>,
    whole: &[u8],
    complete: bool,
    seed: u64,
) -> Value {
    let mut first: Option<Value> = None;
    for chunks in cuts(whole, seed) {
        let seen = match drive(make(), &chunks, complete) {
            Err(error) => {
                let mut seen = refused(&error);
                seen["outcome"] = json!(["failed", null]);
                seen
            }
            Ok(Streamed { body, clean, outcome }) => {
                json!({"status": 200, "stream": text(&body), "clean": clean, "outcome": proof(outcome)})
            }
        };
        match &first {
            None => first = Some(seen),
            Some(old) if *old != seen => return json!({"split": [old, seen]}),
            _ => {}
        }
    }
    first.unwrap()
}

/// A stage that passes everything on and always settles alike.
struct Plain;
impl StreamStage for Plain {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        out.extend_from_slice(chunk);
        Ok(())
    }
    fn finish(&mut self, _: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        Ok(Outcome { state: gw_types::State::Complete, status: Some(200), proof: Proof::Unknown })
    }
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
}

fn call(case: &Value, registry: &Registry) -> Value {
    let Ok(body) = JsonText::client(Bytes::from(bytes(&case["body"]))) else {
        return json!({"unparsed": true});
    };
    let headers: Vec<(String, String)> = serde_json::from_value(case["headers"].clone()).unwrap();
    let native = case["family"] == "anthropic";
    let op = if case["count"] == true { Operation::CountTokens } else { Operation::Messages };
    let mut offered = None;
    if let Some(allowed) = names(&case["allowed"]) {
        let plain = p16::require_plain_messages("checked Messages", &headers, false);
        match plain.and_then(|()| p16::request_tools(&body, &allowed)) {
            Ok(names) => offered = Some(names),
            Err(error) => return refused(&error),
        }
    }
    if !native && let Err(error) = p16::require_customer_messages(&headers, false) {
        return refused(&error);
    }
    let target = Target {
        family: Family(if native { "anthropic" } else { "anthropic_compatible" }),
        model: case["model"].as_str().unwrap().into(),
        key: Secret::new(case["key"].as_str().unwrap()),
        destination: if native {
            Destination::Fixed
        } else {
            Destination::Customer { host: case["host"].as_str().unwrap().into() }
        },
        timeout: Duration::from_secs(5),
        replicas: Vec::new(),
    };
    let is_stream = body.member_value("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    let request = ApiRequest {
        op,
        alias: case["alias"].as_str().unwrap().into(),
        stream: is_stream,
        text: body.clone(),
        upload: None,
        headers,
    };
    let translator = registry.get(target.family, op).unwrap();
    let prepare = || translator.prepare(&request, &target);
    let prepared = match prepare() {
        Ok(prepared) => prepared,
        Err(error) => return refused(&error),
    };
    let c = &prepared.call;
    let full = p16::deployment_input_tokens(&body, c).ok();
    let first = prepared.out.body.to_bytes();
    let mut sent = vec![text(&first)];
    let mut replies = case["replies"].as_array().unwrap().iter();
    let mut reply = replies.next().unwrap();
    let failed = |reply: &Value| {
        let status = reply["status"].as_u64().unwrap() as u16;
        (status >= 300)
            .then(|| provider_error(status, &[], &bytes(&reply["body"]), target.key.expose()))
    };
    let mut error = failed(reply);
    if let Some(refusal) = &error
        && let Some(body) = translator.recover(refusal, &first)
    {
        sent.push(text(&body));
        reply = replies.next().unwrap();
        error = failed(reply);
    }
    let head = ReplyHead { status: reply["status"].as_u64().unwrap() as u16, headers: vec![] };
    let data = bytes(&reply["body"]);
    let mut seen = if let Some(error) = error {
        let mut seen = refused(&error);
        seen["outcome"] = json!(["failed", null]);
        seen
    } else if is_stream {
        let make = || {
            let stage = prepare().unwrap().reply.stream(&head);
            match &offered {
                Some(offered) => p16::check_messages_stream(stage, offered.clone()),
                None => stage,
            }
        };
        stream(&make, &data, reply["complete"] == true, case["seed"].as_u64().unwrap())
    } else {
        match prepared.reply.buffered(&head, data.into()) {
            Err(error) => {
                let mut seen = refused(&error);
                seen["outcome"] = match error.proof {
                    Proof::Final(u) => json!(["complete", [u.prompt, u.completion]]),
                    // Python had settled it when it could not be encoded.
                    _ if error.message.contains("encoded") => json!(["complete", null]),
                    _ => json!(["failed", null]),
                };
                seen
            }
            Ok(reply) => {
                let checked = match (&offered, op) {
                    (None, _) => Ok(reply.body.clone()),
                    (_, Operation::CountTokens) => p16::check_count_reply(&reply.body),
                    (Some(offered), _) => {
                        p16::check_messages_reply(&reply.body, offered).map(|()| reply.body.clone())
                    }
                };
                let mut seen = match checked {
                    Ok(body) => json!({"status": reply.status, "body": text(&body), "retry": true}),
                    Err(error) => refused(&error),
                };
                seen["outcome"] = proof(reply.outcome);
                seen
            }
        }
    };
    seen["sent"] = sent.into();
    seen["url"] = prepared.out.url.clone().into();
    seen["headers"] = json!(prepared.out.headers);
    let bound = &c.bound;
    seen["call"] = json!([
        c.prompt_tokens,
        c.completion_tokens,
        bound.text,
        bound.unbounded,
        bound.has_media,
        bound.cache_writes,
        c.requested_output
    ]);
    seen["full"] = json!(full);
    seen
}

fn chat(case: &Value) -> Value {
    let offered = names(&case["allowed"]).unwrap();
    let named = case["named"] == true;
    let data = bytes(&case["body"]);
    let family = Family(match case["family"].as_str().unwrap() {
        "azure" => "azure",
        "openai" => "openai",
        _ => "openai_compatible",
    });
    if case["stream"] == true {
        let make = || p16::check_chat_stream(Box::new(Plain), offered.clone(), family, named);
        return stream(&make, &data, case["complete"] == true, case["seed"].as_u64().unwrap());
    }
    let result = if family.0 == "openai_compatible" {
        p16::check_customer_chat_reply(&data, &offered, named)
    } else {
        p16::check_chat_reply(&data, &offered).map(|()| data.clone().into())
    };
    match result {
        Ok(body) => json!({"status": 200, "body": text(&body), "retry": true}),
        Err(error) => refusal(&error, Dialect::OpenAi),
    }
}

fn main() {
    let mut registry = Registry::new();
    assert!(p16::register(&mut registry));
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for line in std::io::stdin().lock().lines() {
        let case: Value = serde_json::from_str(&line.unwrap()).unwrap();
        let answer = if case["kind"] == "chat" { chat(&case) } else { call(&case, &registry) };
        writeln!(out, "{answer}").unwrap();
        out.flush().unwrap();
    }
}
