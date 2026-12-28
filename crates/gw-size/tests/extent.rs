//! Compares [`gw_size::measure`] with the Python gateway on random requests. EXTENT_CASES and
//! EXTENT_SEED change the sample.
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

use gw_types::{Call, Family, JsonText, Operation, PromptBound, Surcharge, Value};
use std::collections::BTreeMap;
use std::process::Command;

fn call(op: Operation, family: &'static str, model: &str, requested: Option<u64>) -> Call {
    Call {
        op,
        alias: "alias".into(),
        family: Family(family),
        upstream_model: model.into(),
        stream: false,
        prompt_tokens: 0,
        completion_tokens: 0,
        bound: PromptBound::default(),
        requested_output: requested,
        full_input: None,
        units: None,
    }
}

/// Where this gateway refuses more than Python does, on purpose.
fn stricter(body: &str, why: Surcharge) -> Option<&'static str> {
    match why {
        // Python counts a sound that an earlier reply made as text.
        Surcharge::Content if body.contains("audio_1") => Some("earlier sound"),
        _ => None,
    }
}

#[test]
fn python_agrees() {
    let found = Command::new("python3")
        .args(["-c", "import forgebench_gateway.gateway_core.strict_holds"])
        .status();
    if !found.is_ok_and(|status| status.success()) {
        println!("no Python gateway with strict holds on PYTHONPATH: nothing compared");
        return;
    }
    let env = |name: &str, default: &str| std::env::var(name).unwrap_or(default.into());
    let out = Command::new("python3")
        .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/extent.py"))
        .args([env("EXTENT_SEED", "1"), env("EXTENT_CASES", "20000")])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let (mut cases, mut wrong) = (0, 0);
    let mut kinds = BTreeMap::<String, usize>::new();
    for line in String::from_utf8(out.stdout).unwrap().lines() {
        let case = JsonText::client(line.to_owned().into()).unwrap().value();
        let text = |name: &str| case.get(name).and_then(Value::as_str).unwrap();
        let number = |name: &str| case.get(name).and_then(Value::as_u64);
        let op = match text("path") {
            "/v1/chat/completions" => Operation::Chat,
            "/v1/messages" => Operation::Messages,
            _ => Operation::Responses,
        };
        let family = text("family").to_owned().leak();
        let body = JsonText::client(text("body").to_owned().into()).unwrap();
        let seen =
            gw_size::measure(&body, &call(op, family, text("model"), number("requested"))).unwrap();
        cases += 1;
        let refused = case.get("refused") == Some(&Value::Bool(true));
        let mut fail = |what: String| {
            wrong += 1;
            if wrong < 6 {
                println!("{what}\n  {}", &text("body")[..text("body").len().min(900)]);
            }
        };
        match seen.surcharge {
            None if refused => fail("let through what Python refuses".into()),
            Some(why) if !refused => match stricter(text("body"), why) {
                Some(name) => *kinds.entry(name.into()).or_default() += 1,
                None => fail(format!("{why:?}, but Python lets it through")),
            },
            Some(why) => *kinds.entry(format!("{why:?}")).or_default() += 1,
            None => {
                *kinds.entry("measured".into()).or_default() += 1;
                let most = case.get("most").and_then(Value::as_array).unwrap();
                let theirs = (
                    number("input"),
                    number("images"),
                    number("choices"),
                    most[0].as_u64(),
                    most[1].as_u64(),
                );
                let ours = (
                    Some(seen.input),
                    seen.images,
                    seen.choices,
                    Some(seen.most_input),
                    Some(seen.most_output),
                );
                if ours != theirs {
                    fail(format!("{ours:?} instead of {theirs:?}"));
                }
            }
        }
    }
    println!("{cases} cases, {wrong} wrong, {kinds:?}");
    assert!(cases > 100 && wrong == 0);
}
