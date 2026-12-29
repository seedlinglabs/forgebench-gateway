//! The adapter around a Chat translator, and the limits of a stream.

use bytes::Bytes;
use gw_bridges::{BridgedReader, Broken, Client, chat_to_message};
use gw_types::{
    BufferedReply, GatewayError, Outcome, Proof, ReplyHead, ReplyReader, State, StreamStage,
    TOOL_RESPONSE_BLOCKED, TokenUsage,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;

const OUTCOME: Outcome = Outcome {
    state: State::Complete,
    status: Some(200),
    proof: Proof::Final(TokenUsage {
        prompt: 1,
        completion: 1,
        cache_read: None,
        cache_write: None,
        cache_write_long: None,
        reasoning: None,
        searches: None,
    }),
};
const HEAD: ReplyHead = ReplyHead { status: 200, headers: Vec::new() };

/// A Chat translator for a provider that speaks Chat.
struct Plain;

impl ReplyReader for Plain {
    fn buffered(
        self: Box<Self>,
        _: &ReplyHead,
        body: Bytes,
    ) -> Result<BufferedReply, GatewayError> {
        Ok(BufferedReply { status: 200, mime: "application/json", body, outcome: OUTCOME })
    }
    fn stream(self: Box<Self>, _: &ReplyHead) -> Box<dyn StreamStage> {
        self
    }
}

impl StreamStage for Plain {
    fn feed(&mut self, chunk: &[u8], out: &mut Vec<u8>) -> Result<(), GatewayError> {
        out.extend_from_slice(chunk);
        Ok(())
    }
    fn finish(&mut self, _: &mut Vec<u8>) -> Result<Outcome, GatewayError> {
        Ok(OUTCOME)
    }
    fn failure(&mut self, _: &GatewayError, _: &mut Vec<u8>) {
        unreachable!("the bridge writes the failure");
    }
}

fn bridged(client: &Client) -> Box<BridgedReader> {
    Box::new(BridgedReader::new(Box::new(Plain), client, "alias"))
}

const TEXT: &str = concat!(
    r#"data: {"id":"1","choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":"stop"}]}"#,
    "\n\n",
    r#"data: {"choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
    "\n\n",
);

#[test]
fn a_stream_ends_well_only_after_the_provider_did() {
    for (client, end) in
        [(Client::Messages(None), "message_stop"), (Client::Google, "\"finishReason\": \"STOP\"")]
    {
        let mut stream = bridged(&client).stream(&HEAD);
        let mut out = Vec::new();
        stream.feed(TEXT.as_bytes(), &mut out).unwrap();
        stream.feed(b"data: [DONE]\n\n", &mut out).unwrap();
        let before = String::from_utf8(out.clone()).unwrap();
        assert!(before.contains("hi") && !before.contains(end), "{before}");
        assert_eq!(stream.finish(&mut out).unwrap(), OUTCOME);
        assert!(String::from_utf8(out).unwrap().contains(end));

        // Without [DONE] the reply is broken, but its verified usage is still known.
        let mut stream = bridged(&client).stream(&HEAD);
        let mut out = Vec::new();
        stream.feed(TEXT.as_bytes(), &mut out).unwrap();
        let error = stream.finish(&mut out).unwrap_err();
        assert_eq!(error.proof, OUTCOME.proof);
        stream.failure(&error, &mut out);
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains(end) && out.contains("Upstream stream failed"));
    }
}

#[test]
fn a_failed_conversion_keeps_the_proof() {
    for client in [Client::Messages(None), Client::Google] {
        let error = bridged(&client).buffered(&HEAD, "[]".into()).unwrap_err();
        assert_eq!((error.status, error.proof), (Some(502), OUTCOME.proof));
    }
}

fn call(index: usize, arguments: &str) -> String {
    let name = if index == 0 { "look" } else { "other" };
    let part = json!({"index": index, "id": format!("c{index}"), "type": "function",
        "function": {"name": name, "arguments": arguments}});
    event(&json!({"tool_calls": [part]}))
}

fn event(delta: &Value) -> String {
    let chunk = json!({"id": "1", "choices": [{"index": 0, "delta": delta}]});
    format!("data: {chunk}\n\n")
}

#[test]
fn a_call_outside_the_allowlist_never_reaches_the_client() {
    let names: BTreeSet<String> = ["look".to_owned()].into();
    let mut stream = Client::Messages(Some(Arc::new(names.clone()))).converter("alias");
    let mut out = String::new();
    stream.feed(call(0, "{}").as_bytes(), &mut out).unwrap();
    assert_eq!(stream.feed(call(1, "{}").as_bytes(), &mut out), Err(Broken::ReadTail));
    assert!(out.contains("look") && !out.contains("other"));

    let body = json!({"id": "1", "choices": [{"message": {"tool_calls": [
        {"id": "a", "type": "function", "function": {"name": "other", "arguments": "{}"}}]},
        "finish_reason": "tool_calls"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}});
    let body = body.to_string();
    assert!(chat_to_message(body.as_bytes(), "alias", None).is_ok());
    let error = chat_to_message(body.as_bytes(), "alias", Some(&names)).unwrap_err();
    assert_eq!(error.code.as_deref(), Some(TOOL_RESPONSE_BLOCKED));
}

#[test]
fn held_tool_calls_are_bounded() {
    let mut out = String::new();
    let mut stream = Client::Messages(None).converter("alias");
    for i in 0..128 {
        stream.feed(call(i, "{}").as_bytes(), &mut out).unwrap();
    }
    assert_eq!(stream.feed(call(128, "{}").as_bytes(), &mut out), Err(Broken::Now));

    let mut stream = Client::Messages(None).converter("alias");
    let more =
        |text: &str| event(&json!({"tool_calls": [{"index": 0, "function": {"arguments": text}}]}));
    // Characters count, not bytes.
    stream.feed(call(0, "").as_bytes(), &mut out).unwrap();
    stream.feed(more(&"é".repeat(4 << 20)).as_bytes(), &mut out).unwrap();
    assert_eq!(stream.feed(more("x").as_bytes(), &mut out), Err(Broken::Now));
}
