//! No byte of a blocked call reaches the client, however the stream is cut and whatever the
//! caller does after the refusal. This doesn't use Python: it looks for marked text.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use gw_prov_messages::{
    check_chat_stream, check_messages_stream, check_responses_reply, check_responses_stream,
    responses_request_tools,
};
use gw_types::{Family, GatewayError, JsonText, Outcome, Proof, State, StreamStage};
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

/// The names in Codex's namespaces, as a policy lists them.
fn listed() -> BTreeSet<String> {
    ["lookup", "functions", "exec", "wait"].map(str::to_owned).into()
}

const CODEX_TOOLS: &str = r#"{"type":"additional_tools","role":"developer","tools":[{"type":"namespace","name":"functions","description":"","tools":[{"type":"custom","name":"exec"},{"type":"function","name":"wait"}]}]}"#;

fn responses_tools(members: &str) -> Result<BTreeSet<String>, GatewayError> {
    let body = format!(r#"{{"model":"m","store":false,{members}}}"#);
    responses_request_tools(&JsonText::client(body.into()).unwrap(), &listed())
}

#[test]
fn a_responses_request_may_use_only_listed_tools() {
    let names = |members: &str| {
        let names = responses_tools(members).unwrap_or_else(|e| panic!("{members}: {e}"));
        names.into_iter().collect::<Vec<_>>().join(" ")
    };
    let codex = format!(r#""input":[{CODEX_TOOLS},{{"role":"user","content":"x"}}]"#);
    assert_eq!(names(&codex), "custom:functions.exec function:functions.wait");
    let tools = r#""tools":[{"type":"function","name":"lookup"},{"type":"custom","name":"exec"}]"#;
    let plain = format!(r#""input":"x",{tools}"#);
    assert_eq!(names(&plain), "custom:exec function:lookup");
    assert_eq!(names(r#""input":"x""#), "");
    for (choice, left) in [
        (r#""none""#, ""),
        (r#""auto""#, "custom:exec function:lookup"),
        (r#""required""#, "custom:exec function:lookup"),
        (r#"{"type":"function","name":"lookup"}"#, "function:lookup"),
        (
            r#"{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"lookup"}]}"#,
            "function:lookup",
        ),
    ] {
        assert_eq!(names(&format!(r#"{plain},"tool_choice":{choice}"#)), left);
    }
    let turn = r#"{"type":"custom_tool_call","call_id":"c","name":"exec","namespace":"functions","input":"x"},{"type":"custom_tool_call_output","call_id":"c","output":"y"}"#;
    let old = format!(r#""input":[{CODEX_TOOLS},{{"type":"reasoning"}},{turn}]"#);
    assert_eq!(names(&old), "custom:functions.exec function:functions.wait");

    let tool = |tool: &str| format!(r#""input":"x","tools":[{tool}]"#);
    let item = |item: &str| format!(r#""input":[{item}]"#);
    let space = |space: &str, name: &str| {
        format!(
            r#"{{"type":"namespace","name":"{space}","description":"","tools":[{{"type":"function","name":"{name}"}}]}}"#
        )
    };
    let added = |tool: &str| item(&format!(r#"{{"type":"additional_tools","tools":[{tool}]}}"#));
    let mut bad = Vec::new();
    for one in [
        r#"{"type":"function","name":"other"}"#,
        r#"{"type":"custom","name":"other"}"#,
        r#"{"type":"function","name":"Lookup"}"#,
        r#"{"type":"function"}"#,
        r#"{"name":"lookup"}"#,
        r#"{"type":"web_search"}"#,
        r#"{"type":"web_search","name":"lookup"}"#,
        r#"{"type":"mcp","name":"lookup"}"#,
        // One of the two names isn't listed.
        &space("others", "exec"),
        &space("functions", "other"),
        &format!(
            r#"{{"type":"namespace","name":"functions","tools":[{}]}}"#,
            space("functions", "exec")
        ),
    ] {
        bad.extend([tool(one), added(one)]);
    }
    for one in [
        r#"{"type":"function_call","call_id":"c","name":"other","arguments":""}"#,
        r#"{"type":"function_call","call_id":"c","name":"exec","namespace":"others","arguments":""}"#,
        r#"{"type":"function_call","call_id":" ","name":"exec","arguments":""}"#,
        r#"{"type":"function_call_output","call_id":"c","output":""}"#,
        r#"{"type":"function_call","call_id":"c","name":"exec","arguments":""},{"type":"custom_tool_call_output","call_id":"c","output":""}"#,
        r#"{"type":"web_search_call","id":"ws_1","status":"completed","action":{}}"#,
        r#"{"type":"compaction","encrypted_content":"x"}"#,
        r#"{"type":"item_reference","id":"msg_1"}"#,
    ] {
        bad.push(item(one));
    }
    for choice in [
        r#"{"type":"function","name":"exec"}"#,
        r#"{"type":"custom","name":"exec"}"#,
        r#"{"type":"web_search"}"#,
        r#"{"type":"allowed_tools","mode":"auto","tools":[{"type":"function","name":"wait"}]}"#,
        "null",
    ] {
        bad.push(format!(r#"{plain},"tool_choice":{choice}"#));
    }
    bad.push(r#""input":"x","tool_choice":"required""#.to_owned());
    bad.push(r#""input":"x","previous_response_id":"resp_1""#.to_owned());
    for members in bad {
        let error = responses_tools(&members).expect_err(&members);
        assert_eq!(error.status, Some(403), "{members}");
    }
    for store in ["", r#""store":true,"#, r#""store":null,"#] {
        let body = JsonText::client(format!(r#"{{{store}"input":"x"}}"#).into()).unwrap();
        assert!(responses_request_tools(&body, &listed()).is_err(), "{store}");
    }
}

#[test]
fn responses() {
    let offered = || -> BTreeSet<String> {
        ["function:lookup", "custom:functions.exec"].map(str::to_owned).into()
    };
    let whole = |kind: &str, output: &str| {
        event(kind, &format!(r#","response":{{"object":"response","output":[{output}]}}"#))
    };
    let start = whole("response.created", "");
    let added = |at: usize, item: &str| {
        event("response.output_item.added", &format!(r#","output_index":{at},"item":{item}"#))
    };
    let done = |at: usize, item: &str| {
        event("response.output_item.done", &format!(r#","output_index":{at},"item":{item}"#))
    };
    let args = |at: usize| {
        event(
            "response.function_call_arguments.delta",
            &format!(r#","output_index":{at},"item_id":"fc_1","delta":"{MARK}""#),
        )
    };
    let call = |name: &str, more: &str| {
        format!(
            r#"{{"type":"function_call","call_id":"{MARK}","name":"{name}","arguments":""{more}}}"#
        )
    };
    let text = r#"{"type":"message","role":"assistant","content":[]}"#;
    let good = r#"{"type":"custom_tool_call","call_id":"a","name":"exec","namespace":"functions","input":""}"#;
    let before = added(0, text) + &done(0, text) + &added(1, good) + &done(1, good);
    let blocked = "tool_response_blocked";
    let make = || check_responses_stream(Box::new(Plain), offered());
    for item in [
        call(MARK, ""),
        call("Lookup", ""),
        call("lookup", r#","namespace":"functions""#),
        // A name with a dot is not a namespace.
        call("functions.exec", "").replace("function_call", "custom_tool_call"),
        call("exec", r#","namespace":"functions""#),
        call("lookup", "").replace("function_call", "custom_tool_call"),
        call("lookup", r#","caller":{"type":"program","caller_id":"x"}"#),
        call(MARK, "").replace("function_call", "web_search_call"),
        call(MARK, "").replace("function_call", "mcp_call"),
        call(MARK, "").replace("function_call", "function\\u005fcall"),
    ] {
        let end = whole("response.completed", &item);
        let first = start.clone() + &added(0, &item) + &args(0) + &done(0, &item) + &end;
        let later = start.clone() + &before + &added(2, &item) + &args(2) + &end;
        // Only the last event has it.
        let last = start.clone() + &before + &end;
        for all in [first, later, last] {
            run(&make, &all, "response.completed", blocked);
            run(&make, &all.replace('\n', "\r\n"), "response.completed", blocked);
        }
        let whole = format!(r#"{{"object":"response","output":[{item}]}}"#);
        let error = check_responses_reply(whole.as_bytes(), &offered()).unwrap_err();
        assert_eq!((error.status, error.code.as_deref()), (Some(502), Some(blocked)));
    }
    let broken = "upstream_stream_failed";
    let twice =
        added(0, &format!(r#"{{"type":"message","type":"function_call","name":"{MARK}"}}"#));
    let half = added(0, &call(MARK, "")).trim_end().to_owned();
    // The finished item is another one than was announced.
    let other = added(0, text) + &done(0, &call("lookup", ""));
    let error = event("error", &format!(r#","message":"{MARK}""#));
    for bad in [args(0), added(0, text) + &args(0), twice, half, other, error] {
        run(&make, &(start.clone() + &bad), "response.completed", broken);
    }

    // What is fine arrives whole, without members that nobody knows.
    let name = r#","output_index":0,"arguments":"{}","name":"lookup""#;
    let fine = r#"{"type":"function_call","call_id":"b","name":"lookup","arguments":"{}"}"#;
    let odd = fine.replace(r#""name""#, r#""Name":"x","name""#);
    let all = start.clone()
        + &added(0, fine)
        + &event("response.function_call_arguments.done", name)
        + &done(0, fine)
        + &event("response.new_thing", r#","x":1"#)
        + &whole("response.completed", &odd);
    let seen = common::drive(make(), &[all.clone().into_bytes()], true).unwrap();
    let want =
        all.replace(r#""Name":"x","#, "").replace(&event("response.new_thing", r#","x":1"#), "");
    assert_eq!(String::from_utf8(seen.body).unwrap(), want);
    let whole = format!(r#"{{"object":"response","new":1,"output":[{odd}]}}"#);
    let got = check_responses_reply(whole.as_bytes(), &offered()).unwrap();
    assert_eq!(got, format!(r#"{{"object":"response","output":[{fine}]}}"#));
}
