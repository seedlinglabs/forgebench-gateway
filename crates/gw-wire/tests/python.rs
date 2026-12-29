//! Compares this crate with the Python gateway, case by case and cut by cut.
//!
//! With PYTHONPATH set to the Python source, `oracle.py` generates new cases from GW_WIRE_SEED,
//! GW_WIRE_STREAMS and GW_WIRE_OTHERS, and adds every stream in the golden corpus. Without it, the
//! committed `cases.jsonl` is used, or the file that GW_WIRE_CASES names.
#![allow(clippy::unwrap_used)]

use bytes::Bytes;
use gw_types::{Family, JsonText, Operation, Proof, State, Value as Tree};
use gw_wire::aws::EventStreamDecoder;
use gw_wire::contract::{ReplyContract, Verdict, completion_violates, violation_error};
use gw_wire::observe::{Ending, Evidence, Observed, Usage, UsageObserver, buffered};
use gw_wire::sse::SseEvents;
use gw_wire::usage::{CacheSplit, Counts};
use gw_wire::views::ViewMessage;
use gw_wire::{multipart, usage, views};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::Command;

fn env(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn cases() -> PathBuf {
    let here = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    if let Some(saved) = std::env::var_os("GW_WIRE_CASES") {
        return saved.into();
    }
    if std::env::var_os("PYTHONPATH").is_none() {
        println!("PYTHONPATH is not set: committed cases only");
        return here.join("tests/cases.jsonl");
    }
    let out = std::env::temp_dir().join(format!("gw-wire-{}.jsonl", std::process::id()));
    let status = Command::new("python3")
        .arg(here.join("tests/oracle.py"))
        .arg(&out)
        .args([
            env("GW_WIRE_SEED", "1"),
            env("GW_WIRE_STREAMS", "150"),
            env("GW_WIRE_OTHERS", "2000"),
        ])
        .arg(env("GW_WIRE_CORPUS", here.join("../gw-golden/corpus").to_str().unwrap()))
        .status()
        .unwrap();
    assert!(status.success());
    out
}

fn hex(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap().as_bytes();
    text.chunks(2)
        .map(|h| u8::from_str_radix(std::str::from_utf8(h).unwrap(), 16).unwrap())
        .collect()
}

fn unhex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// One member of a case, read from the original text: serde_json would round large integers.
fn tree(case: &Case, name: &str) -> Tree {
    case.text.member_value(name).unwrap()
}

struct Case {
    json: Value,
    text: JsonText,
}

impl std::ops::Deref for Case {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.json
    }
}

/// Python has integers without a limit, and turns large floats into them.
fn beyond_u64(text: &str) -> bool {
    ["18446744073709551616", "1180591620717411303424", "e+"].iter().any(|n| text.contains(n))
}

/// Back to a type that compares numbers by value and objects in any order.
fn plain(value: &Tree) -> Value {
    match value {
        Tree::Null => Value::Null,
        Tree::Bool(b) => json!(b),
        Tree::Number(n) => serde_json::from_str(n.as_str()).unwrap(),
        Tree::String(s) => json!(s),
        Tree::Array(a) => a.iter().map(plain).collect(),
        Tree::Object(o) => {
            o.iter().map(|(k, v)| (k.clone(), plain(v))).collect::<Map<_, _>>().into()
        }
    }
}

fn op(name: &Value) -> Operation {
    match name.as_str().unwrap() {
        "chat" => Operation::Chat,
        "messages" => Operation::Messages,
        "responses" => Operation::Responses,
        "compact" => Operation::Compact,
        _ => Operation::CountTokens,
    }
}

fn family(name: &Value) -> Family {
    Family(name.as_str().unwrap().to_owned().leak())
}

fn counts(c: &Counts, op: Operation) -> Value {
    let mut out = json!({
        "prompt_tokens": c.prompt, "completion_tokens": c.completion,
        "total_tokens": c.prompt + c.completion,
    });
    if let Some(n) = c.cache_read {
        out["cache_read_input_tokens"] = json!(n);
        if op != Operation::Messages {
            out["prompt_tokens_details"] = json!({"cached_tokens": n});
        }
    }
    // Python doesn't read what OpenAI wrote to its cache, and charges the full price for it. The
    // unit tests cover these counts.
    let known = op == Operation::Messages;
    if let Some(n) = c.cache_write.filter(|_| known) {
        out["cache_creation_input_tokens"] = json!(n);
    }
    if let Some(n) = c.cache_write_1h.filter(|_| known) {
        out["prompt_tokens_details"] =
            json!({"cache_creation_token_details": {"ephemeral_1h_input_tokens": n}});
    }
    if let Some(n) = c.reasoning {
        out["completion_tokens_details"] = json!({"reasoning_tokens": n});
    }
    out
}

/// The fields of Python's `Outcome`.
fn outcome(seen: &Observed, op: Operation, stream: bool) -> Value {
    let unverified = !stream && seen.usage.is_some() && !seen.verified;
    json!({
        "state": match seen.state {
            State::Complete => "complete",
            State::Failed => "failed",
            State::Interrupted => "interrupted",
            State::Incomplete => "incomplete",
        },
        "usage": match &seen.usage {
            None => Value::Null,
            Some(Usage::Chat(usage)) => plain(usage),
            Some(Usage::Counts(c)) => counts(c, op),
        },
        "final": stream && seen.verified,
        "unverified": unverified,
        "cache": seen.cache_split.map(|split| match split {
            CacheSplit::Absent => json!({}),
            CacheSplit::Split { five_minutes, one_hour } => json!({"cache_creation": {
                "ephemeral_5m_input_tokens": five_minutes, "ephemeral_1h_input_tokens": one_hour,
            }}),
        }),
        "details": seen.details.map(|d| {
            let pairs = [("cached_tokens", d.cached), ("reasoning_tokens", d.reasoning)];
            pairs.iter().filter_map(|(k, v)| Some(((*k).to_owned(), json!((*v)?)))).collect::<Map<_, _>>()
        }),
    })
}

/// What `text_pricing.py` would charge for: prompt and completion, or nothing.
fn chargeable(python: &Value, stream: bool) -> Option<(u64, u64)> {
    if python["unverified"] == true || stream && python["final"] != true {
        return None;
    }
    let usage = python["usage"].as_object()?;
    let (prompt, completion) =
        (usage.get("prompt_tokens")?.as_u64()?, usage.get("completion_tokens")?.as_u64()?);
    let sum = prompt.checked_add(completion)?;
    usage
        .get("total_tokens")
        .is_none_or(|t| t.as_u64() == Some(sum))
        .then_some((prompt, completion))
}

#[derive(Default)]
struct Report {
    seen: BTreeMap<String, u64>,
    wrong: Vec<String>,
}

impl Report {
    fn count(&mut self, what: &str) {
        *self.seen.entry(what.to_owned()).or_default() += 1;
    }

    fn same(&mut self, what: &str, ours: &Value, python: &Value, case: &dyn Fn() -> String) {
        self.count(what);
        if ours != python && self.wrong.len() < 12 {
            self.wrong.push(format!("{what}\n  ours   {ours}\n  python {python}\n  {}", case()));
        }
    }

    /// Python has counters without a limit, and it crashes on some malformed ones. This crate
    /// must then leave the hold pending.
    fn outcome(
        &mut self,
        seen: &Observed,
        op: Operation,
        stream: bool,
        python: &Value,
        case: &dyn Fn() -> String,
    ) {
        let ours = outcome(seen, op, stream);
        if ours != *python {
            let crash = python.get("raised").is_some();
            if crash && seen.proof() == Proof::Unknown {
                return self.count("python crashed, ours is pending");
            }
            if !crash && beyond_u64(&case()) {
                self.count("outcomes with a counter above u64");
                // Such a counter is not one here. That may only make a hold pending.
                let core = |v: &Value| json!([v["state"], v["final"], chargeable(v, stream)]);
                if seen.proof() != Proof::Unknown {
                    self.same(
                        "outcomes with a counter above u64",
                        &core(&ours),
                        &core(python),
                        case,
                    );
                }
                return;
            }
        }
        self.same(
            if stream { "stream outcomes" } else { "buffered outcomes" },
            &ours,
            python,
            case,
        );
        let proof = match seen.proof() {
            Proof::Final(usage) => json!([usage.prompt, usage.completion]),
            _ => Value::Null,
        };
        if proof != Value::Null {
            self.count("of these chargeable");
        }
        self.same("proofs", &proof, &json!(chargeable(python, stream)), case);
    }
}

/// The chunks for one entry of `cuts`.
fn chunks<'a>(raw: &'a [u8], how: &Value) -> Vec<&'a [u8]> {
    match how {
        Value::String(how) if how == "whole" => vec![raw],
        Value::String(_) => raw.chunks(1).collect(),
        Value::Number(at) => {
            let (a, b) = raw.split_at(at.as_u64().unwrap() as usize);
            vec![a, b]
        }
        at => {
            let at: Vec<usize> =
                at.as_array().unwrap().iter().map(|n| n.as_u64().unwrap() as usize).collect();
            at.windows(2).map(|w| &raw[w[0]..w[1]]).collect()
        }
    }
}

fn each_cut<'a>(
    raw: &'a [u8],
    found: &'a Value,
) -> impl Iterator<Item = (Vec<&'a [u8]>, &'a Value, String)> {
    found["cuts"].as_array().unwrap().iter().map(|cut| {
        (
            chunks(raw, &cut[0]),
            &found["results"][cut[1].as_u64().unwrap() as usize],
            cut[0].to_string(),
        )
    })
}

fn framed(chunks: &[&[u8]], ends: Option<&mut Vec<usize>>) -> Value {
    let (mut events, mut out, mut at, mut seen) = (SseEvents::new(), vec![], vec![], 0);
    for chunk in chunks {
        seen += chunk.len();
        events
            .feed(chunk, |frame| {
                let data = frame.data().map(|d| unhex(&d));
                out.push(json!([frame.raw.len(), data, frame.done()]));
                at.push(seen);
            })
            .unwrap();
    }
    if let Some(ends) = ends {
        *ends = at;
    }
    json!({"frames": out, "tail": events.finish().map(|t| unhex(&t))})
}

fn observed(case: &Case, chunks: &[&[u8]], by_frame: bool) -> Observed {
    let mut observer = UsageObserver::new(op(&case["op"]), family(&case["family"])).unwrap();
    if by_frame {
        // A pipeline that has already split the stream hands over frames.
        let mut events = SseEvents::new();
        for chunk in chunks {
            events.feed(chunk, |frame| observer.observe(frame)).unwrap();
        }
        observer.feed(&events.finish().unwrap_or_default()).unwrap();
    } else {
        for chunk in chunks {
            observer.feed(chunk).unwrap();
        }
    }
    let private = &case["evidence"][1];
    observer.end(match case["ending"].as_str().unwrap() {
        "clean" => Ending::Clean(Evidence {
            usage_final: case["evidence"][0] == true,
            private_usage: (!private.is_null())
                .then(|| tree(case, "evidence").as_array().unwrap()[1].clone()),
        }),
        "broken" => Ending::Broken,
        "failed" => Ending::Failed,
        _ => Ending::Cancelled,
    })
}

fn contracted(case: &Case, chunks: &[&[u8]]) -> Value {
    let (mut contract, mut out) = (ReplyContract::new(case["tools"] == true), Vec::new());
    let (mut held, mut records) = (None, vec![]);
    let failed = matches!(case["ending"].as_str().unwrap(), "failed" | "broken");
    for (i, chunk) in chunks.iter().enumerate() {
        let before = out.len();
        match contract.feed(chunk, &mut out) {
            Verdict::Hold => assert!(out.is_empty()),
            Verdict::Reject => {
                assert!(out.is_empty());
                let mut read = i + 1;
                for chunk in &chunks[read..] {
                    read += 1;
                    if !contract.drain(chunk) {
                        break;
                    }
                }
                let error = violation_error();
                return json!({
                    "rejected": true, "usage": contract.rejected_usage().map(plain), "read": read,
                    "message": error.message, "code": error.code, "records": [["rejected", read]], "sent": 0,
                });
            }
            verdict => {
                if held.is_none() {
                    held = Some(i + 1);
                    assert_eq!(out, chunks[..=i].concat());
                } else {
                    assert_eq!(&out[before..], *chunk);
                }
                if verdict == Verdict::ForwardViolation {
                    records.push(json!(["mid_stream", i + 1]));
                }
            }
        }
    }
    if !failed {
        contract.finish(&mut out);
        held.get_or_insert(chunks.len());
    }
    let mut result = json!({"rejected": false, "records": records, "sent": out.len()});
    if let Some(held) = held {
        result["held"] = json!(held);
    }
    if failed {
        result["cut"] = json!(true);
    }
    result
}

fn stream(case: &Case, report: &mut Report) {
    let raw = hex(&case["raw"]);
    let show = |how: &str| {
        format!(
            "{} {} {} {how}: {:?}",
            case["name"],
            case["op"],
            case["family"],
            String::from_utf8_lossy(&raw)
        )
    };
    let mut ends = Vec::new();
    framed(&raw.chunks(1).collect::<Vec<_>>(), Some(&mut ends));
    report
        .same("events forwarded at the same byte", &json!(ends), &case["ends"], &|| show("bytes"));
    for (chunks, python, how) in each_cut(&raw, &case["framed"]) {
        report.same("framings", &framed(&chunks, None), python, &|| show(&how));
    }
    for (chunks, python, how) in each_cut(&raw, &case["observed"]) {
        let seen = observed(case, &chunks, false);
        assert_eq!(
            outcome(&seen, op(&case["op"]), true),
            outcome(&observed(case, &chunks, true), op(&case["op"]), true)
        );
        report.outcome(&seen, op(&case["op"]), true, python, &|| show(&how));
    }
    if let Some(found) = case.get("contract") {
        for (chunks, python, how) in each_cut(&raw, found) {
            report.same("contract runs", &contracted(case, &chunks), python, &|| show(&how));
            if python["rejected"] == true {
                report.count("of these rejected");
            } else if python["records"] != json!([]) {
                report.count("of these with a late violation");
            }
        }
    }
    // The recorder saw the whole gateway. Compare where the observer gets the provider's events
    // as they are. Azure's adapters (P20, P21) filter and refuse events before it.
    let native = matches!(
        (case["op"].as_str().unwrap(), case["family"].as_str().unwrap()),
        ("chat" | "responses", "openai") | ("messages", "anthropic")
    );
    if let Some(recorded) = case.get("recorded").filter(|_| native) {
        let seen = observed(case, &[&raw], false);
        let proof = match seen.proof() {
            Proof::Final(u) => json!({"final": {"prompt": u.prompt, "completion": u.completion}}),
            _ => json!("unknown"),
        };
        let state = &outcome(&seen, op(&case["op"]), true)["state"];
        for python in recorded.as_array().unwrap() {
            let ours = json!({"state": state, "proof": proof});
            report.same("recorded outcomes", &ours, python, &|| show("recorded"));
        }
    }
}

fn aws(case: &Case, report: &mut Report) {
    let raw = hex(&case["raw"]);
    // Python drops the events before an error in the same chunk. Byte by byte it shows them all.
    let (_, python, _) = each_cut(&raw, case).nth(1).unwrap();
    for (chunks, _, how) in each_cut(&raw, case) {
        let (mut decoder, mut events) = (EventStreamDecoder::new(Vec::new()), vec![]);
        let mut result = Ok(());
        for chunk in chunks {
            result = decoder.feed(chunk, |e| events.push(json!([e.kind, unhex(e.payload)])));
            if result.is_err() {
                break;
            }
        }
        let mut ours = json!({"events": events});
        if let Err(error) = result.and_then(|()| decoder.finish()) {
            ours["status"] = json!(error.status);
            ours["detail"] = json!(error.detail);
        }
        let mut python = python.clone();
        if python.as_object_mut().unwrap().remove("raised").is_some() {
            python["status"] = json!(502);
            ours.as_object_mut().unwrap().remove("detail");
            report.count("aws: python crashed, ours is a 502");
        }
        report.same("aws runs", &ours, &python, &|| {
            format!("{} {how} {}", case["name"], case["raw"])
        });
    }
}

fn upload(case: &Case, report: &mut Report) {
    let limit = |name: &str| case[name].as_u64().unwrap() as usize;
    let limits = multipart::Limits { files: limit("files"), fields: limit("fields") };
    let (header, raw) = (hex(&case["header"]), Bytes::from(hex(&case["raw"])));
    let ours = match multipart::parse(&header, &raw, limits) {
        Ok(form) => {
            let files =
                form.files.iter().map(|f| json!([f.name, f.filename, f.mime, unhex(&f.data)]));
            json!({"fields": form.fields, "files": files.collect::<Vec<_>>()})
        }
        Err(error) => json!({"status": error.status, "detail": error.message}),
    };
    let mut python = case["results"][0].clone();
    if python.get("raised").is_some() {
        report.count("uploads: python crashed, ours is a 400");
        python = json!({"status": 400, "detail": "Invalid multipart request"});
    }
    if ours.get("fields").is_some_and(|f| *f != json!([]))
        || ours.get("files").is_some_and(|f| *f != json!([]))
    {
        report.count("uploads with parts");
    }
    report.same("uploads", &ours, &python, &|| {
        let results = case["results"].to_string();
        format!(
            "{:?} {:?} {results:.600}",
            String::from_utf8_lossy(&header),
            &raw[..raw.len().min(900)]
        )
    });
}

fn view(messages: &[ViewMessage<'_>]) -> Value {
    messages.iter().map(|m| json!({"role": m.role, "content": m.content})).collect()
}

#[test]
fn agrees_with_python() {
    let path = cases();
    let mut report = Report::default();
    for line in BufReader::new(std::fs::File::open(&path).unwrap()).lines() {
        let line = line.unwrap();
        let json = serde_json::from_str(&line).unwrap();
        let case = Case { json, text: JsonText::provider(line.into()).unwrap() };
        let show = || case.json.to_string();
        let kind = case["kind"].as_str().unwrap();
        report.count(&format!("cases: {kind}"));
        if case.get("name").is_some_and(|n| n != "generated") {
            report.count("cases from the golden corpus");
        }
        match kind {
            "stream" => stream(&case, &mut report),
            "aws" => aws(&case, &mut report),
            "multipart" => upload(&case, &mut report),
            "views" => {
                let (messages, responses) = (tree(&case, "anthropic"), tree(&case, "responses"));
                for (ours, name) in [
                    (views::anthropic_view(&messages), "anthropic_view"),
                    (views::responses_view(&responses), "responses_view"),
                    (views::responses_slots(&responses, false), "slots"),
                    (views::responses_slots(&responses, true), "replay"),
                ] {
                    report.same("views", &view(&ours), &case[name], &show);
                }
            }
            "reply" => {
                let (op, body) = (op(&case["op"]), tree(&case, "body"));
                let seen = buffered(op, family(&case["family"]), &body);
                report.outcome(&seen, op, false, &case["outcome"], &show);
                if op == Operation::Chat {
                    report.same(
                        "buffered contracts",
                        &json!(completion_violates(false, &body)),
                        &case["violation"],
                        &show,
                    );
                    report.same(
                        "buffered contracts",
                        &json!(completion_violates(true, &body)),
                        &case["with_tools"],
                        &show,
                    );
                }
            }
            "gemini" => {
                let body = tree(&case, "body");
                let valid = body.get("usageMetadata").is_some_and(usage::valid_gemini_text_usage);
                if beyond_u64(&case.json.to_string()) {
                    // A counter above u64 is not one here.
                    report.count("usage with a counter above u64, skipped");
                    assert!(!valid || case["valid"] == true);
                    continue;
                }
                report.same(
                    "gemini usage",
                    &json!(usage::gemini_usage(&body).as_ref().map(plain)),
                    &case["usage"],
                    &show,
                );
                report.same("gemini validity", &json!(valid), &case["valid"], &show);
            }
            _ => {
                if beyond_u64(&case.json.to_string()) {
                    report.count("usage with a counter above u64, skipped");
                    continue;
                }
                let kind = case["event_type"].as_str().unwrap();
                let responses = usage::responses_usage(&tree(&case, "event"));
                let anthropic = usage::anthropic_usage(&tree(&case, "raw"));
                let to_json = |c: Option<Counts>, op| json!(c.map(|c| counts(&c, op)));
                report.same(
                    "normalised usage",
                    &to_json(responses, Operation::Responses),
                    &case["responses"],
                    &show,
                );
                report.same(
                    "normalised usage",
                    &to_json(anthropic, Operation::Messages),
                    &case["anthropic"],
                    &show,
                );
                let verified = usage::verified_response_usage(&tree(&case, "body"), kind);
                report.same("verified snapshots", &json!(verified), &case["verified"], &show);
            }
        }
    }
    if path.starts_with(std::env::temp_dir()) {
        std::fs::remove_file(path).unwrap();
    }
    for (what, n) in &report.seen {
        println!("{n:>9} {what}");
    }
    assert!(report.wrong.is_empty(), "{}", report.wrong.join("\n\n"));
}
