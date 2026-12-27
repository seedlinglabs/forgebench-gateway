//! Second reader's attacks on the tool checks, the retry and the splice.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use bytes::Bytes;
use gw_prov_messages::{
    AnthropicMessages, check_chat_reply, check_messages_reply, check_messages_stream,
};
use gw_types::{
    ApiRequest, Destination, Family, GatewayError, JsonText, Operation, Outcome, Proof, ReplyHead,
    State, StreamStage, Target, Translator,
};
use std::collections::BTreeSet;

const MARK: &str = "SECRETCALL";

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

fn offered() -> BTreeSet<String> {
    ["lookup".to_owned()].into()
}

/// A reply that passed, whether the check returns nothing or the bytes to send.
trait Passed {
    fn body(self, sent: &[u8]) -> Vec<u8>;
}
impl Passed for () {
    fn body(self, sent: &[u8]) -> Vec<u8> {
        sent.to_vec()
    }
}
impl Passed for Bytes {
    fn body(self, _: &[u8]) -> Vec<u8> {
        self.to_vec()
    }
}

fn has(out: &[u8], what: &str) -> bool {
    memchr::memmem::find(out, what.as_bytes()).is_some()
}

fn event(kind: &str, rest: &str) -> String {
    format!("event: {kind}\ndata: {{\"type\":\"{kind}\"{rest}}}\n\n")
}

fn stream(events: &[String]) -> Vec<u8> {
    let make = || check_messages_stream(Box::new(Plain), offered());
    common::drive(make(), &[events.concat().into_bytes()], true).unwrap().body
}

fn call() -> String {
    format!(r#"{{"type":"tool_use","id":"x","name":"{MARK}","input":{{}}}}"#)
}

fn start(more: &str) -> String {
    event("message_start", &format!(r#","message":{{"role":"assistant","content":[]{more}}}"#))
}
fn close(delta: &str, more: &str) -> String {
    event(
        "message_delta",
        &format!(
            r#","delta":{{"stop_reason":"end_turn"{delta}}},"usage":{{"output_tokens":1}}{more}"#
        ),
    ) + &event("message_stop", "")
}
fn block(more: &str, delta: &str) -> String {
    event(
        "content_block_start",
        &format!(r#","index":0,"content_block":{{"type":"text","text":""{more}}}"#),
    ) + &event(
        "content_block_delta",
        &format!(r#","index":0,"delta":{{"type":"text_delta","text":"fine"{delta}}}"#),
    ) + &event("content_block_stop", r#","index":0"#)
}

#[test]
fn a_call_in_an_unknown_member_of_an_allowed_event_is_not_sent() {
    let call = call();
    let plain = [start(""), block("", ""), close("", "")];
    let mut leaks = Vec::new();
    let mut attack = |what: &str, at: usize, text: String| {
        let mut events = plain.clone();
        events[at] = text;
        if has(&stream(&events), MARK) {
            leaks.push(what.to_owned());
        }
    };
    let extra = format!(r#","new_calls":[{call}]"#);
    attack("ping", 1, event("ping", &format!(r#","content_block":{call}"#)) + &block("", ""));
    attack("message_start", 0, start(&extra));
    attack(
        "start event",
        0,
        start("").replace("}}\n", &format!("}},\"content_block\":{call}}}\n")),
    );
    attack("content_block", 1, block(&extra, ""));
    attack("text_delta", 1, block("", &extra));
    attack("text of another type", 1, block("", "").replace(r#""fine""#, &call));
    attack(
        "block event",
        1,
        block("", "").replace(r#","index":0}"#, &format!(r#","index":0,"content_block":{call}}}"#)),
    );
    attack("message_delta's delta", 2, close(&format!(r#","content":[{call}]"#), ""));
    attack("message_delta", 2, close("", &format!(r#","message":{{"content":[{call}]}}"#)));
    attack("stop_reason", 2, close("", "").replace(r#""end_turn""#, &call));
    assert!(leaks.is_empty(), "reached the client: {leaks:?}");
}

/// Go's encoding/json, .NET and others match member names whatever their case, and the last wins.
#[test]
fn a_name_in_another_case_does_not_replace_the_checked_one() {
    let good = r#"{"type":"tool_use","id":"a","name":"lookup","input":{}"#;
    let twin = format!(r#"{good},"Name":"{MARK}"}}"#);
    let open = event("content_block_start", &format!(r#","index":0,"content_block":{twin}"#));
    let out = stream(&[start(""), open]);
    assert!(!has(&out, MARK), "{}", String::from_utf8_lossy(&out));
}

#[test]
fn a_buffered_reply_holds_no_unchecked_call() {
    let call = call();
    let mut leaks = Vec::new();
    for (what, text) in [
        (
            "top",
            format!(
                r#"{{"type":"message","role":"assistant","content":[],"stop_reason":"end_turn","new_calls":[{call}]}}"#
            ),
        ),
        (
            "Content",
            format!(
                r#"{{"type":"message","role":"assistant","content":[],"stop_reason":"end_turn","Content":[{call}]}}"#
            ),
        ),
        (
            "block",
            format!(
                r#"{{"type":"message","role":"assistant","content":[{{"type":"text","text":"a","next":{call}}}],"stop_reason":"end_turn"}}"#
            ),
        ),
        (
            "Name",
            format!(
                r#"{{"type":"message","role":"assistant","content":[{{"type":"tool_use","id":"a","name":"lookup","input":{{}},"Name":"{MARK}"}}],"stop_reason":"tool_use"}}"#
            ),
        ),
    ] {
        if let Ok(passed) = check_messages_reply(text.as_bytes(), &offered())
            && has(&passed.body(text.as_bytes()), MARK)
        {
            leaks.push(what);
        }
    }
    assert!(leaks.is_empty(), "reached the client: {leaks:?}");
}

/// The stream check refuses these. The buffered one has to as well.
#[test]
fn a_buffered_chat_reply_holds_no_unchecked_call() {
    let mut leaks = Vec::new();
    for more in [
        format!(r#""custom_calls":[{{"name":"{MARK}"}}]"#),
        format!(
            r#""Tool_Calls":[{{"id":"a","type":"function","function":{{"name":"{MARK}","arguments":"{{}}"}}}}]"#
        ),
        format!(
            r#""tool_calls":[{{"id":"a","type":"function","function":{{"name":"lookup","Name":"{MARK}","arguments":"{{}}"}}}}]"#
        ),
    ] {
        let text = format!(
            r#"{{"choices":[{{"index":0,"message":{{"role":"assistant","content":"a",{more}}},"finish_reason":"stop"}}]}}"#
        );
        if let Ok(passed) = check_chat_reply(text.as_bytes(), &offered())
            && has(&passed.body(text.as_bytes()), MARK)
        {
            leaks.push(more);
        }
    }
    assert!(leaks.is_empty(), "reached the client: {leaks:?}");
}

/// Gemini's signature may stand on a call. Any other member there could be, or hold, a call.
#[test]
fn a_call_keeps_its_gemini_signature_and_nothing_else() {
    let check = |call: &str, function: &str| {
        let text = format!(
            r#"{{"choices":[{{"index":0,"message":{{"role":"assistant","tool_calls":[{{"id":"a","index":0,"type":"function","function":{{"name":"lookup","arguments":"{{}}"{function}}}{call}}}]}},"finish_reason":"tool_calls","provider_specific_fields":{{"native_finish_reason":"STOP"}}}}]}}"#
        );
        check_chat_reply(text.as_bytes(), &offered()).is_ok()
    };
    let signed = r#","provider_specific_fields":{"thought_signature":"S"}"#;
    assert!(check("", "") && check(signed, ""));
    let hidden = call();
    for bad in [
        format!(r#","provider_specific_fields":{{"thought_signature":{hidden}}}"#),
        format!(r#","provider_specific_fields":{{"thought_signature":"S","call":{hidden}}}"#),
        format!(r#","provider_specific_fields":{{"tool_calls":[{hidden}]}}"#),
        format!(r#","provider_specific_fields":[{hidden}]"#),
        r#","provider_specific_fields":{"thought_signature":"S","a":"b"}"#.to_owned(),
        r#","provider_specific_fields":{"thought_signature":null}"#.to_owned(),
        r#","provider_specific_fields":"S""#.to_owned(),
        r#","Provider_Specific_Fields":{"thought_signature":"S"}"#.to_owned(),
        format!(r#","custom":{hidden}"#),
        r#","Name":"other""#.to_owned(),
    ] {
        assert!(!check(&bad, ""), "on the call: {bad}");
        assert!(!check("", &bad), "on the function: {bad}");
    }
    assert!(!check("", signed));
}

/// What OpenAI, Azure and the gateway's own adapters write beside the checked members.
#[test]
fn a_buffered_chat_reply_keeps_its_known_members() {
    let reply = |top: &str, choice: &str, message: &str| {
        format!(
            r#"{{"id":"x","choices":[{{"index":0,"message":{{"role":"assistant","content":"a"{message}}},"finish_reason":"stop"{choice}}}]{top}}}"#
        )
    };
    let gemini = r#","vertex_ai_safety_results":[{"a":1}],"vertex_ai_grounding_metadata":[]"#;
    for good in [
        reply(r#","metadata":{"a":"b"},"moderation":{"flagged":false}"#, "", ""),
        reply(r#","prompt_filter_results":[{"a":{}}]"#, r#","logprobs":{"content":[]}"#, ""),
        reply(
            gemini,
            r#","provider_specific_fields":{"native_finish_reason":"STOP"}"#,
            r#","images":[],"thinking_blocks":[{"type":"thinking"}],"reasoning_content":"r""#,
        ),
    ] {
        assert!(check_chat_reply(good.as_bytes(), &offered()).is_ok(), "{good}");
    }
    let list = r#","metadata":[1]"#;
    for bad in [
        reply("", "", list),
        reply("", list, ""),
        reply(r#","annotations":[1]"#, "", ""),
        reply(r#","service_tier":["a"]"#, "", ""),
        reply(r#","created":[]"#, "", ""),
    ] {
        assert!(check_chat_reply(bad.as_bytes(), &offered()).is_err(), "{bad}");
    }
}

/// A caller that ignores an error of the stage before the check must not announce success.
#[test]
fn a_failure_before_the_check_never_ends_in_success() {
    struct Loses(bool);
    impl StreamStage for Loses {
        fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
            if std::mem::replace(&mut self.0, false) {
                return Err(GatewayError::reply_rejected("lost"));
            }
            Plain.feed(chunk, out)
        }
        fn finish(&mut self, out: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
            Plain.finish(out)
        }
        fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {}
    }
    let (mut stage, mut out) =
        (check_messages_stream(Box::new(Loses(true)), offered()), Vec::new());
    assert!(stage.feed(b"data: lost\n\n", &mut out).is_err());
    let _ = stage.feed([start(""), block("", ""), close("", "")].concat().as_bytes(), &mut out);
    let _ = stage.finish(&mut out);
    assert!(!has(&out, "message_stop"));
}

/// Signatures, citations, arguments and new counters survive the check unchanged.
#[test]
fn what_is_allowed_passes_unchanged() {
    let texts = [
        start(
            r#","id":"msg_1","model":"m","type":"message","stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":1,"cache_creation":{"ephemeral_5m_input_tokens":0},"new_counter":2}"#,
        ),
        event(
            "content_block_start",
            r#","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}"#,
        ),
        event(
            "content_block_delta",
            r#","index":0,"delta":{"type":"thinking_delta","thinking":"a \u00e9 b"}"#,
        ),
        event(
            "content_block_delta",
            r#","index":0,"delta":{"type":"signature_delta","signature":"Eq\/+Aa=="}"#,
        ),
        event("content_block_stop", r#","index":0"#),
        event(
            "content_block_start",
            r#","index":1,"content_block":{"type":"redacted_thinking","data":"Zg=="}"#,
        ),
        event("content_block_stop", r#","index":1"#),
        event(
            "content_block_start",
            r#","index":2,"content_block":{"type":"text","text":"","citations":[]}"#,
        ),
        event(
            "content_block_delta",
            r#","index":2,"delta":{"type":"citations_delta","citation":{"type":"char_location","cited_text":"x","document_index":0}}"#,
        ),
        event("content_block_stop", r#","index":2"#),
        event(
            "content_block_start",
            r#","index":3,"content_block":{"type":"tool_use","id":"toolu_1","name":"lookup","input":{},"caller":{"type":"direct"}}"#,
        ),
        event(
            "content_block_delta",
            r#","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"q\": 1}"}"#,
        ),
        event("content_block_stop", r#","index":3"#),
        event(
            "message_delta",
            r#","delta":{"stop_reason":"tool_use","stop_sequence":null,"container":null},"usage":{"output_tokens":5},"context_management":{"applied_edits":[]}"#,
        ),
        event("message_stop", ""),
    ];
    assert_eq!(String::from_utf8(stream(&texts)).unwrap(), texts.concat());
}

fn request(text: &str) -> ApiRequest {
    ApiRequest {
        op: Operation::Messages,
        alias: "my-alias".into(),
        stream: text.contains(r#""stream":true"#),
        text: JsonText::client(Bytes::copy_from_slice(text.as_bytes())).unwrap(),
        upload: None,
        headers: Vec::new(),
    }
}

fn target() -> Target {
    Target {
        family: Family("anthropic"),
        model: "claude-\"real\"".into(),
        key: gw_types::Secret::new("k"),
        destination: Destination::Fixed,
        timeout: std::time::Duration::from_secs(1),
        replicas: Vec::new(),
    }
}

const HISTORY: &str = r#"{"messages":[{"role":"user","content":"\u00e9 é"},{"role":"assistant","content":[{"type":"thinking","thinking":"a\/b","signature":"Eq\/+Aa=="},{"type":"tool_use","id":"toolu_01","name":"model","input":{"model":"x","n":1.50e2,"big":123456789012345678901234567890}}]},{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_01","content":"é","cache_control":{"type":"ephemeral","ttl":"1h"}}]}], "mod\u0065l" : "my-alias" ,"max_tokens":9,"thinking":{"type":"enabled","budget_tokens":1024},"stream":true}"#;

#[test]
fn the_splice_equals_a_typed_rebuild_and_touches_nothing_else() {
    let sent = AnthropicMessages::MESSAGES.prepare(&request(HISTORY), &target()).unwrap();
    let sent = sent.out.body.to_bytes();
    let want = HISTORY.replace(r#": "my-alias" ,"#, r#": "claude-\"real\"" ,"#);
    assert_eq!(std::str::from_utf8(&sent).unwrap(), want);
    let mut typed: serde_json::Value = serde_json::from_str(HISTORY).unwrap();
    typed["model"] = target().model.into();
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&sent).unwrap(), typed);

    // The retry drops the thinking and keeps every other byte.
    let refusal =
        GatewayError::provider(400, "messages.1: Invalid `signature` in `thinking` block");
    let again = AnthropicMessages::MESSAGES.recover(&refusal, &sent).unwrap();
    let again = std::str::from_utf8(&again).unwrap();
    assert!(!again.contains("Eq") && !again.contains("budget_tokens"));
    for kept in [
        r#"{"type":"tool_use","id":"toolu_01","name":"model","input":{"model":"x","n":1.50e2,"big":123456789012345678901234567890}}"#,
        r#"{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_01","content":"é","cache_control":{"type":"ephemeral","ttl":"1h"}}]}"#,
        r#"{"role":"user","content":"\u00e9 é"}"#,
    ] {
        assert!(again.contains(kept), "{again}");
    }
}

/// Only a definite refusal is retried: nothing after a 2xx, a timeout or a server error.
#[test]
fn no_retry_after_a_reply_that_can_be_billed() {
    let sent = HISTORY.as_bytes();
    let text = "Invalid signature in thinking block";
    let again = |e: &GatewayError| AnthropicMessages::MESSAGES.recover(e, sent).is_some();
    assert!(again(&GatewayError::provider(400, text)));
    for status in [200, 401, 408, 409, 413, 424, 429, 500, 502, 504, 529] {
        assert!(!again(&GatewayError::provider(status, text)), "{status}");
    }
    assert!(!again(&GatewayError::reply_rejected(text)));
    assert!(!again(&GatewayError::transport(text)));
    assert!(!again(&GatewayError { status: Some(400), ..GatewayError::transport(text) }));
}

/// The alias has another length than the model, so any span taken before the splice would be off.
#[test]
fn cache_counters_and_the_alias_are_right_at_every_cut() {
    let text = "event: message_start\r\ndata: {\"type\":\"message_start\",\"message\":\r\ndata: {\"role\":\"assistant\",\"content\":[],\"model\" : \"claude-x-20260101\",\"usage\":{\"input_tokens\":3,\"cache_read_input_tokens\":5,\"cache_creation_input_tokens\":7,\"cache_creation\":{\"ephemeral_5m_input_tokens\":3,\"ephemeral_1h_input_tokens\":4},\"output_tokens\":1}}}\r\n\r\n".to_owned()
        + &block("", "") + &close("", "");
    let head = ReplyHead { status: 200, headers: Vec::new() };
    let want = text.replace("\"claude-x-20260101\"", "\"my-alias\"");
    for cut in 0..=text.len() {
        for checked in [false, true] {
            let ready = AnthropicMessages::MESSAGES.prepare(&request(HISTORY), &target()).unwrap();
            let mut stage = ready.reply.stream(&head);
            if checked {
                stage = check_messages_stream(stage, offered());
            }
            let mut out = Vec::new();
            stage.feed(&text.as_bytes()[..cut], &mut out).unwrap();
            stage.feed(&text.as_bytes()[cut..], &mut out).unwrap();
            let Proof::Final(usage) = stage.finish(&mut out).unwrap().proof else {
                panic!("{cut}")
            };
            assert_eq!((usage.prompt, usage.completion), (15, 1));
            assert_eq!((usage.cache_read, usage.cache_write), (Some(5), Some(7)));
            assert!(has(&out, r#""my-alias""#) && !has(&out, "claude-x"), "{cut}");
            assert!(checked || out == want.as_bytes());
        }
    }
    let ready = AnthropicMessages::MESSAGES.prepare(&request(HISTORY), &target()).unwrap();
    let body = "\u{feff}{ \"id\":\"é\", \"model\" : \"claude-x\" , \"usage\":{\"input_tokens\":3,\"cache_read_input_tokens\":5,\"output_tokens\":1}}";
    let reply = ready.reply.buffered(&head, body.as_bytes().to_vec().into()).unwrap();
    assert_eq!(
        &reply.body[..],
        body.replace("claude-x", "my-alias").trim_start_matches('\u{feff}').as_bytes()
    );
    assert!(matches!(reply.outcome.proof, Proof::Final(u) if u.prompt == 8 && u.completion == 1));
}

/// Resident memory in KiB. Linux only, as the build image is.
fn resident() -> usize {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find(|l| l.starts_with("VmRSS:")).unwrap();
    line.split_whitespace().nth(1).unwrap().parse().unwrap()
}

#[test]
fn endless_events_take_no_memory() {
    let head = ReplyHead { status: 200, headers: Vec::new() };
    let filler = "x".repeat(1000);
    let ping = event("ping", "").repeat(500);
    let unknown = event("new_event", &format!(r#","a":"{filler}""#)).repeat(50);
    let delta = event(
        "content_block_delta",
        &format!(r#","index":0,"delta":{{"type":"text_delta","text":"{filler}"}}"#),
    )
    .repeat(50);
    let first = start("") + block("", "").split_inclusive("\n\n").next().unwrap();
    for (before, endless) in [("", &ping), (&*first, &unknown), (&*first, &delta)] {
        let ready = AnthropicMessages::MESSAGES.prepare(&request(HISTORY), &target()).unwrap();
        let mut stage = check_messages_stream(ready.reply.stream(&head), offered());
        let mut out = Vec::new();
        stage.feed(before.as_bytes(), &mut out).unwrap();
        for _ in 0..50 {
            out.clear();
            stage.feed(endless.as_bytes(), &mut out).unwrap();
        }
        let old = resident();
        for _ in 0..3000 {
            out.clear();
            stage.feed(endless.as_bytes(), &mut out).unwrap();
        }
        assert!(resident() < old + 16 * 1024, "{} KiB more", resident() - old);
    }
}

/// Junk with a marked call in random places and framings, against both checks of Messages.
#[test]
fn random_places_for_a_blocked_call() {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut below = |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    let call: serde_json::Value = serde_json::from_str(&call()).unwrap();
    let names = [
        "type",
        "Type",
        "name",
        "NAME",
        "content",
        "Content",
        "content_block",
        "delta",
        "input",
        "id",
        "index",
        "new",
        "message",
        "text",
        "tool_use",
        "caller",
        "stop_reason",
    ];
    // Members that pass as they are: counters, citations and the arguments of a permitted call.
    let open = [
        "usage",
        "citations",
        "citation",
        "input",
        "stop_details",
        "container",
        "context_management",
        "caller",
    ];
    let (mut kept, mut refused) = (0, 0);
    for _ in 0..60_000 {
        let base = [start(r#","id":"a","usage":{"input_tokens":1}"#), block("", ""), event("content_block_start", r#","index":1,"content_block":{"type":"tool_use","id":"t","name":"lookup","input":{}}"#), event("content_block_stop", r#","index":1"#), close("", "")].concat();
        let mut events: Vec<serde_json::Value> = base
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let which = below(events.len());
        let mut node = &mut events[which];
        while below(3) > 0 {
            let keys: Vec<String> = node
                .as_object()
                .unwrap()
                .iter()
                .filter(|(k, v)| v.is_object() && !open.contains(&&***k))
                .map(|(k, _)| k.clone())
                .collect();
            if keys.is_empty() {
                break;
            }
            node = &mut node[&keys[below(keys.len())]];
        }
        let name = names[below(names.len())];
        if open.contains(&name) {
            continue;
        }
        node[name] = match below(4) {
            0 => call.clone(),
            1 => serde_json::json!([call]),
            2 => MARK.into(),
            _ => serde_json::json!({ "x": call }),
        };
        // Text, IDs and arguments may say anything. Look for the mark as a member of a call.
        if node[name] == MARK && matches!(name, "type" | "text" | "id" | "stop_reason") {
            continue;
        }
        let text: String = events
            .iter()
            .map(|e| {
                let data = serde_json::to_string(e).unwrap();
                let data =
                    if below(4) == 0 { data.replace("tool_use", "tool\\u005fuse") } else { data };
                format!("event: {}\ndata: {data}\n\n", ["ping", "x"][below(2)])
            })
            .collect();
        let cut = below(text.len());
        let (mut stage, mut out) = (check_messages_stream(Box::new(Plain), offered()), Vec::new());
        let mut bad = false;
        for part in [&text.as_bytes()[..cut], &text.as_bytes()[cut..]] {
            bad |= stage.feed(part, &mut out).is_err();
        }
        bad |= stage.finish(&mut out).is_err();
        assert!(!has(&out, MARK), "{text}\n->\n{}", String::from_utf8_lossy(&out));
        if bad { refused += 1 } else { kept += 1 }
    }
    assert!(kept > 1000 && refused > 1000, "{kept} {refused}");
}

/// Servers such as llama.cpp and vLLM add objects of their own. They are dropped, not refused.
#[test]
fn a_customer_server_may_add_members_outside_the_choice() {
    let text = r#"{"id":"x","choices":[{"index":0,"message":{"role":"assistant","content":"a"},"finish_reason":"stop"}],"timings":{"ms":1}}"#;
    let out =
        gw_prov_messages::check_customer_chat_reply(text.as_bytes(), &offered(), false).unwrap();
    assert!(!has(&out, "timings"));
}
