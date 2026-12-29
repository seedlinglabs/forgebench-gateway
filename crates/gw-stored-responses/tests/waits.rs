//! Large requests and a busy ledger hold nobody else up.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod support;

use gw_store_sqlite::{ClientAccess, KeyRegistry, provision_budget_db};
use serde_json::{Value as Json, json};
use std::fmt::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};
use support::{Served, Temp, call, open_with};

fn lab() -> (Temp, Served) {
    let temp = Temp::new();
    let (ledger, keys) = (temp.path("spend.db"), temp.path("keys.db"));
    let ledger_id = provision_budget_db(&ledger).unwrap();
    let registry = KeyRegistry::open(&keys, true).unwrap();
    let access = ClientAccess {
        client_id: "client-a".into(),
        models: ["mini".to_owned()].into(),
        operations: None,
        expires_at: None,
    };
    registry.register("alice", &access).unwrap();
    let config = json!({
        "path": ledger, "keys_db": keys, "ledger_id": ledger_id,
        "key": "bGVkZ2VyLWtleS1mb3ItdGVzdHMtb25seS0wMTIzNDU=",
        "routes": {"mini": {"model": "gpt-4.1-mini", "key": "provider-key-1234567890", "input": 2,
            "cached": 1, "output": 10, "snapshots": [], "retain": true}},
        "clients": {"client-a": {"daily": 1_000_000_000_000u64}},
        "teams": {}, "membership": {}, "team_models": null, "team_operations": null,
        "tool_aliases": [], "limits": null,
    });
    let served = open_with(&config, |_| (), Arc::new(|_| ())).unwrap();
    (temp, served)
}

fn answer() -> Json {
    json!({"id": "resp_up", "object": "response", "created_at": 1, "status": "completed",
        "model": "gpt-4.1-mini", "store": true,
        "output": [{"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": "Yes.", "annotations": []}]}],
        "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 4},
            "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 15}})
}
fn create(body: String) -> Json {
    json!({"method": "POST", "body": body, "headers": [], "query": null, "bearer": "alice",
        "reply": {"status": 200, "headers": [], "body": answer().to_string()}})
}

/// The body limit is 64 MiB. The check runs on a runtime thread, before any limit counts it.
#[tokio::test(flavor = "multi_thread")]
async fn a_wide_function_schema_does_not_occupy_a_thread() {
    let (_temp, served) = lab();
    let mut took = Vec::new();
    for count in [10_000, 40_000] {
        let (mut properties, mut required) = (String::new(), String::new());
        for n in 0..count {
            let comma = if n == 0 { "" } else { "," };
            write!(properties, r#"{comma}"p{n}":{{"type":"string"}}"#).unwrap();
            write!(required, r#"{comma}"p{n}""#).unwrap();
        }
        // The last tool has no name, so the request is refused and nothing is sent.
        let body = format!(
            r#"{{"model":"mini","input":"hi","store":true,"max_output_tokens":50,"tools":[{{"type":"function","name":"f","strict":true,"parameters":{{"type":"object","additionalProperties":false,"properties":{{{properties}}},"required":[{required}]}}}},{{"type":"function"}}]}}"#
        );
        let size = body.len();
        let start = Instant::now();
        assert_eq!(call(&served, &create(body)).await["status"], 400);
        took.push(start.elapsed());
        eprintln!("{count} properties, {size} bytes: {:?}", start.elapsed());
    }
    assert!(took[1] < took[0] * 8 + Duration::from_millis(200), "grows with the square: {took:?}");
}

/// Python waits 5 seconds for the ledger, and so does every other native writer.
#[tokio::test(flavor = "multi_thread")]
async fn a_ledger_that_is_busy_for_three_seconds_refuses_nobody() {
    let (temp, served) = lab();
    let made = call(
        &served,
        &create(
            json!({"model": "mini", "input": "hi", "store": true, "max_output_tokens": 50})
                .to_string(),
        ),
    )
    .await;
    let body: Json = serde_json::from_str(made["body"].as_str().unwrap()).unwrap();
    let path = temp.path("spend.db");
    let (ready, wait) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let db = rusqlite::Connection::open(path).unwrap();
        db.execute_batch("BEGIN IMMEDIATE").unwrap();
        ready.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(3));
    });
    wait.recv().unwrap();
    let gone = json!({"id": "resp_up", "object": "response.deleted", "deleted": true});
    let reply = call(
        &served,
        &json!({"method": "DELETE", "body": "", "headers": [], "query": null, "bearer": "alice",
            "handle": body["id"], "reply": {"status": 200, "headers": [], "body": gone.to_string()}}),
    )
    .await;
    holder.join().unwrap();
    assert_eq!(reply["status"], 200, "{reply}");
}
