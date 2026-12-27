//! Encrypted reasoning stays out of everything a failed call shows. Runs without Python.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use common::{End, run};
use gw_prov_responses::Responses;
use gw_types::{Destination, Family, JsonText, Operation, Proof, ReplyHead, Secret, Target};
use std::time::Duration;

const PAYLOAD: &str = "gAAAAABsealed-7Qm2vXc9Lp4Rt8Yw1Zk6Nb3Hd5Jf0Gs-Ua7Ei2Oo9Tq4Wr8";

fn target() -> Target {
    Target {
        family: Family("openai"),
        model: "gpt-5.4".into(),
        key: Secret::new("placeholder-key"),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(300),
        replicas: Vec::new(),
    }
}

fn request(item: &str, stream: bool) -> JsonText {
    let text = format!(
        r#"{{"model":"alias","store":false,"stream":{stream},"input":[{},{{"role":"user","content":"Hi"}}]}}"#,
        item.replace("PAYLOAD", PAYLOAD)
    );
    JsonText::client(text.into()).unwrap()
}

/// All of it, its start, its end, and both the way a provider shortens a quote.
fn quotes() -> Vec<String> {
    let (start, end) = (&PAYLOAD[..32], &PAYLOAD[PAYLOAD.len() - 32..]);
    vec![PAYLOAD.into(), start.into(), end.into(), format!("{start}...{end}")]
}

fn is_hidden(bytes: &[u8]) -> bool {
    let text = String::from_utf8_lossy(bytes);
    (0..PAYLOAD.len() - 31).all(|i| !text.contains(&PAYLOAD[i..i + 31]))
}

#[test]
fn failures_never_quote_encrypted_reasoning() {
    let items = [
        r#"{"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"PAYLOAD"}"#,
        r#"{"type":"compaction","id":"cmp_1","encrypted_content":"PAYLOAD"}"#,
    ];
    let translator = Responses::new(Family("openai"), Operation::Responses).unwrap();
    let json = [("content-type".to_owned(), "application/json".to_owned())];
    for item in items {
        for quote in quotes() {
            let error = format!(
                r#"{{"type":"bad","code":"x{quote}","message":"Can't decrypt {quote}","param":"{quote}"}}"#
            );
            // An HTTP error.
            let head = ReplyHead { status: 400, headers: json.to_vec() };
            let chunks = [format!(r#"{{"error":{error}}}"#).into_bytes()];
            let seen = run(
                translator,
                &target(),
                request(item, false),
                Some((&head, &chunks, End::Clean)),
            );
            let answer = seen.unwrap().answer.unwrap();
            assert_eq!(answer.status, 400);
            assert!(is_hidden(&answer.body) && is_hidden(format!("{:?}", answer.error).as_bytes()));

            // A failed reply that can still be charged.
            let failed = format!(
                r#"{{"object":"response","status":"failed","model":"gpt-5.4","error":{error},"metadata":{{"a":"{quote}"}},"output":[{{"type":"{quote}"}}],"usage":{{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}}"#
            );
            let head = ReplyHead { status: 200, headers: json.to_vec() };
            let chunks = [failed.clone().into_bytes()];
            let seen = run(
                translator,
                &target(),
                request(item, false),
                Some((&head, &chunks, End::Clean)),
            );
            let answer = seen.unwrap().answer.unwrap();
            assert!(is_hidden(&answer.body), "{}", String::from_utf8_lossy(&answer.body));
            assert!(matches!(answer.outcome.proof, Proof::Final(usage) if usage.prompt == 3));

            // The same as an event, with every other field quoting too.
            let event = format!(
                ": {quote}\nid: {quote}\nevent: response.failed\ndata: {{\"type\":\"response.failed\",\"note\":\"{quote}\",\"response\":{failed}}}\n\n"
            );
            let chunks = [event.into_bytes()];
            let seen =
                run(translator, &target(), request(item, true), Some((&head, &chunks, End::Clean)));
            let answer = seen.unwrap().answer.unwrap();
            assert!(
                answer.stream && is_hidden(&answer.body),
                "{}",
                String::from_utf8_lossy(&answer.body)
            );
            assert!(matches!(answer.outcome.proof, Proof::Final(_)));
        }
    }
}
