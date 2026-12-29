//! Hostile input: bounded work, no panic and no secret in an error.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{make, translator};
use gw_types::{ApiRequest, GatewayError, JsonText, Operation, Prepared, ReplyHead};
use std::time::{Duration, Instant};

fn prepare(body: String) -> Result<Prepared, GatewayError> {
    let target = make("gemini", "gemini-2.5-flash", "test-key", ("", ""));
    let request = ApiRequest {
        op: Operation::Chat,
        alias: "public-alias".into(),
        stream: false,
        text: JsonText::client(body.into()).unwrap(),
        upload: None,
        headers: vec![],
    };
    translator("gemini", false).prepare(&request, &target)
}

fn with_schema(schema: &str) -> String {
    format!(
        r#"{{"model":"public-alias","messages":[{{"role":"user","content":"Hi"}}],"tools":[{{"type":"function","function":{{"name":"f","parameters":{schema}}}}}]}}"#
    )
}

fn quick<T>(work: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let result = work();
    assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
    result
}

#[test]
fn references_that_multiply_are_refused() {
    // Ten references to a definition with ten references, eight levels deep.
    let mut defs = String::from(r#""d0":{"type":"string"}"#);
    for level in 1..9 {
        let part = format!(r##"{{"$ref":"#/$defs/d{}"}}"##, level - 1);
        defs.push_str(&format!(r#","d{level}":{{"anyOf":[{}]}}"#, vec![part; 10].join(",")));
    }
    let schema = format!(r##"{{"$ref":"#/$defs/d8","$defs":{{{defs}}}}}"##);
    assert!(quick(|| prepare(with_schema(&schema))).is_err());
}

#[test]
fn type_lists_that_double_are_refused() {
    let mut schema = String::from(r#"{"type":"string"}"#);
    for _ in 0..60 {
        schema = format!(r#"{{"type":["object","array"],"properties":{{"a":{schema}}}}}"#);
    }
    assert!(quick(|| prepare(with_schema(&schema))).is_err());
}

#[test]
fn long_chains_and_circles_end() {
    let chain: Vec<_> = (0..5000)
        .map(|i| format!(r##""d{i}":{{"items":{{"$ref":"#/$defs/d{}"}}}}"##, i + 1))
        .collect();
    let schema = format!(r##"{{"$ref":"#/$defs/d0","$defs":{{{}}}}}"##, chain.join(","));
    assert!(quick(|| prepare(with_schema(&schema))).is_err());
    let circle = r##"{"$ref":"#/$defs/a","$defs":{"a":{"type":"object","properties":{"b":{"$ref":"#/$defs/a"}}}}}"##;
    assert!(quick(|| prepare(with_schema(circle))).is_ok());
}

#[test]
fn many_parts_stay_linear() {
    let nulls = vec![r#"{"type":"null"}"#; 20_000].join(",");
    assert!(quick(|| prepare(with_schema(&format!(r#"{{"anyOf":[{nulls}]}}"#)))).is_ok());

    let calls: Vec<_> = (0..20_000)
        .map(|i| {
            format!(r#"{{"id":"c{i}","type":"function","function":{{"name":"f","arguments":"{{\"n\":{i}}}"}}}}"#)
        })
        .collect();
    let body = format!(
        r#"{{"model":"public-alias","messages":[{{"role":"assistant","content":null,"tool_calls":[{}]}}]}}"#,
        calls.join(",")
    );
    assert!(quick(|| prepare(body)).is_ok());
}

#[test]
fn errors_hold_no_prompt_and_no_key() {
    let body = r#"{"model":"public-alias","messages":[{"role":"user","content":"PRIVATE","x":"PRIVATE"}]}"#;
    let error = prepare(body.to_owned()).unwrap_err();
    assert!(!format!("{error:?}").contains("PRIVATE"));

    let head = ReplyHead { status: 200, headers: vec![] };
    let echo = br#"{"error":{"code":400,"message":"key test-key or sk-abcdefgh1234 failed"}}"#;
    let good = r#"{"model":"public-alias","messages":[{"role":"user","content":"Hi"}]}"#;
    let reply = || prepare(good.to_owned()).unwrap().reply;
    let error = reply().buffered(&head, echo.to_vec().into()).unwrap_err();
    assert_eq!(error.message, "key *** or *** failed");
    let mut stage = reply().stream(&head);
    let event = [b"data: ".as_slice(), echo, b"\n\n"].concat();
    let error = stage.feed(&event, &mut Vec::new()).unwrap_err();
    assert_eq!((error.http_status(), &*error.message), (400, "key *** or *** failed"));
}
