//! No byte of a blocked call reaches the client, however the stream is cut and whatever the
//! caller does after the refusal. This doesn't use Python: it looks for marked text.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use gw_prov_messages::{check_chat_stream, check_messages_stream};
use gw_types::{Family, GatewayError, Outcome, Proof, State, StreamStage};
use std::collections::BTreeSet;

struct Plain;
impl StreamStage for Plain {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        out.extend_from_slice(chunk);
        Ok(())
    }
    fn finish(&mut self, _: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        Ok(Outcome { state: State::Complete, status: Some(200), proof: Proof::Unknown })
    }
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
}

/// Text that only a blocked call holds.
const MARK: &str = "SECRETCALL";

fn offered() -> BTreeSet<String> {
    ["lookup".to_owned()].into()
}

fn holds(out: &[u8], what: &str) -> bool {
    memchr::memmem::find(out, what.as_bytes()).is_some()
}

/// Run every cut in two and byte by byte, with a careful and a careless caller.
fn run(make: &dyn Fn() -> Box<dyn StreamStage>, text: &str, end: &str, code: &str) {
    let whole = text.as_bytes();
    let mut cuts: Vec<Vec<Vec<u8>>> =
        (0..=whole.len()).map(|i| vec![whole[..i].to_vec(), whole[i..].to_vec()]).collect();
    cuts.push(whole.iter().map(|b| vec![*b]).collect());
    for chunks in cuts {
        let seen = common::drive(make(), &chunks, true).unwrap();
        // Any four letters of the mark would be a leak.
        assert!(
            !MARK
                .as_bytes()
                .windows(4)
                .any(|part| holds(&seen.body, std::str::from_utf8(part).unwrap()))
        );
        assert!(holds(&seen.body, code) && !holds(&seen.body, end), "{text}");
        assert!(seen.clean);

        // This caller ignores every error and ends the stream as if all were well.
        let (mut stage, mut out) = (make(), Vec::new());
        for chunk in &chunks {
            let _ = stage.feed(chunk, &mut out);
        }
        let _ = stage.finish(&mut out);
        let _ = stage.feed(whole, &mut out);
        let _ = stage.finish(&mut out);
        assert!(!holds(&out, "SECR") && !holds(&out, end), "{text}");
    }
}

fn event(kind: &str, rest: &str) -> String {
    format!("event: {kind}\ndata: {{\"type\":\"{kind}\"{rest}}}\n\n")
}

#[test]
fn messages() {
    let start = event("message_start", r#","message":{"role":"assistant","content":[]}"#);
    let open = |index: usize, block: &str| {
        event("content_block_start", &format!(r#","index":{index},"content_block":{block}"#))
    };
    let args = |index: usize| {
        event(
            "content_block_delta",
            &format!(
                r#","index":{index},"delta":{{"type":"input_json_delta","partial_json":"{MARK}"}}"#
            ),
        )
    };
    let stop = |index: usize| event("content_block_stop", &format!(r#","index":{index}"#));
    let close = event("message_delta", r#","delta":{"stop_reason":"tool_use"},"usage":{}"#)
        + &event("message_stop", "");
    let call = |name: &str, more: &str| {
        format!(r#"{{"type":"tool_use","id":"{MARK}","name":"{name}","input":{{}}{more}}}"#)
    };
    let text = open(0, r#"{"type":"text","text":"fine"}"#) + &stop(0);
    let good = open(1, r#"{"type":"tool_use","id":"a","name":"lookup","input":{}}"#) + &stop(1);

    let blocked = "tool_response_blocked";
    for block in [
        call(MARK, ""),
        call("lookup2", ""),
        call("Lookup", ""),
        call("lookup", r#","caller":{"type":"code_execution"}"#),
        call("lookup", r#","toolset_name":"x""#),
        call(MARK, "").replace("tool_use", "server_tool_use"),
        call(MARK, "").replace("tool_use", "tool\\u005fuse"),
        call(MARK, "").replace("tool_use", "mcp_tool_use"),
    ] {
        let first = start.clone() + &open(0, &block) + &args(0) + &stop(0) + &close;
        let later = start.clone() + &text + &good + &open(2, &block) + &args(2) + &stop(2) + &close;
        for all in [first, later] {
            let make = || check_messages_stream(Box::new(Plain), offered());
            run(&make, &all, "message_stop", blocked);
            run(&make, &all.replace('\n', "\r\n"), "message_stop", blocked);
        }
    }
    // Arguments without an open call, a repeated name, and a call that never ends its event.
    let broken = "upstream_stream_failed";
    let twice = open(0, &format!(r#"{{"type":"text","type":"tool_use","name":"{MARK}"}}"#));
    let half = open(0, &call(MARK, "")).trim_end().to_owned();
    for bad in [args(0), open(0, r#"{"type":"text","text":""}"#) + &args(0), twice, half] {
        let make = || check_messages_stream(Box::new(Plain), offered());
        run(&make, &(start.clone() + &bad), "message_stop", broken);
    }
}

#[test]
fn chat() {
    let chunk = |delta: &str, finish: &str| {
        format!(
            "data: {{\"id\":\"x\",\"choices\":[{{\"index\":0,\"delta\":{{{delta}}},\"finish_reason\":{finish}}}]}}\n\n"
        )
    };
    let part = |index: usize, id: &str, name: &str, args: &str| {
        let function =
            format!(r#""type":"function","function":{{"name":"{name}","arguments":"{args}"}}"#);
        chunk(&format!(r#""tool_calls":[{{"index":{index},"id":"{id}",{function}}}]"#), "null")
    };
    let text = chunk(r#""role":"assistant","content":"fine""#, "null");
    let close = chunk("", r#""tool_calls""#) + "data: [DONE]\n\n";
    let good = part(0, "a", "lookup", "{}");
    let (blocked, broken) = ("tool_response_blocked", "upstream_stream_failed");
    let old = format!(r#""function_call":{{"name":"{MARK}","arguments":""}}"#);
    let renamed = format!(r#""tool_calls":[{{"index":0,"function":{{"name":"{MARK}"}}}}]"#);
    let filter = format!(r#""tool_calls":[],"custom_calls":["{MARK}"]"#);
    for (bad, code) in [
        (part(0, "b", MARK, ""), blocked),
        (good.clone() + &part(1, MARK, "lookup2", MARK), blocked),
        (good.clone() + &part(1, "a", "lookup", MARK), blocked),
        (good.clone() + &chunk(&renamed, "null"), broken),
        (part(1, MARK, "lookup", MARK), broken),
        (chunk(&old, "null"), broken),
        (chunk(&filter, "null"), broken),
    ] {
        for family in ["openai", "azure", "openai_compatible"] {
            let make = || check_chat_stream(Box::new(Plain), offered(), Family(family), false);
            run(&make, &[&*text, &*bad, &*close].concat(), "[DONE]", code);
        }
    }
    // Without the end of the stream, a permitted call isn't released either.
    let make = || check_chat_stream(Box::new(Plain), offered(), Family("openai"), false);
    run(&make, &(text + &part(0, MARK, "lookup", MARK)), "[DONE]", broken);
}
