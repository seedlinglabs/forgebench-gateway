//! Sequences recorded from Python by `tests/py/record.py`. This test needs no Python.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_store_sqlite::{ClientAccess, KeyRegistry, provision_budget_db};
use serde_json::{Value as Json, json};
use std::collections::HashMap;
use support::{Temp, call, open, sql};

fn strings(value: &Json) -> Vec<String> {
    value.as_array().into_iter().flatten().map(|v| v.as_str().unwrap().to_owned()).collect()
}

/// Put this run's handles and key IDs in place of the recorded names.
fn place(text: &str, handles: &[String], ids: &HashMap<String, String>) -> String {
    let mut text = text.to_owned();
    for (n, handle) in handles.iter().enumerate() {
        let (start, last) = handle.split_at(handle.len() - 1);
        let wrong = format!("{start}{}", if last == "0" { "1" } else { "0" });
        text = text.replace(&format!("@H{n}@"), handle).replace(&format!("@h{n}@"), &wrong);
    }
    for (bearer, id) in ids {
        text = text.replace(&format!("${{id:{bearer}}}"), id);
    }
    text
}

fn place_all(value: &Json, handles: &[String], ids: &HashMap<String, String>) -> Json {
    match value {
        Json::String(text) => place(text, handles, ids).into(),
        Json::Array(items) => items.iter().map(|v| place_all(v, handles, ids)).collect(),
        Json::Object(members) => {
            let member = |(k, v): (&String, &Json)| (k.clone(), place_all(v, handles, ids));
            Json::Object(members.iter().map(member).collect())
        }
        other => other.clone(),
    }
}

/// Intended difference: only the native gateway says why a budget has no room. Take the reason
/// away, after checking it, and Python's answer must be left.
fn told_why(answer: &mut Json) {
    let body: Json =
        serde_json::from_str(answer["body"].as_str().unwrap_or_default()).unwrap_or_default();
    let busy = match body["error"]["code"].as_str() {
        Some("budget_busy") => true,
        Some("insufficient_quota") => false,
        _ => return,
    };
    assert_eq!(answer["status"], 429);
    let headers = answer["headers"].as_array_mut().unwrap();
    let count = headers.len();
    headers.retain(|header| header[0] != "retry-after");
    assert_eq!(count - headers.len(), usize::from(busy));
    if busy {
        assert!(headers.iter().all(|header| header[0] != "x-should-retry"));
        headers.push(json!(["x-should-retry", "false"]));
    }
    let plain =
        r#"{"error":{"code":"rate_limit_exceeded","message":"Stored response unavailable."}}"#;
    answer["body"] = plain.into();
}

#[tokio::test(flavor = "multi_thread")]
async fn every_recorded_sequence_replays_equal() {
    let recorded = include_str!("golden/sequences.jsonl");
    let mut lines = recorded.lines().map(|line| serde_json::from_str::<Json>(line).unwrap());
    let head = lines.next().unwrap();
    let mut calls = 0;
    for case in lines {
        let name = &case["id"];
        let temp = Temp::new();
        let (ledger, keys) = (temp.path("spend.db"), temp.path("keys.db"));
        let ledger_id = provision_budget_db(&ledger).unwrap();
        let registry = KeyRegistry::open(&keys, true).unwrap();
        let mut ids = HashMap::new();
        for (bearer, grant) in head["keys"].as_object().unwrap() {
            let access = ClientAccess {
                client_id: grant[0].as_str().unwrap().into(),
                models: strings(&grant[1]).into_iter().collect(),
                operations: grant[2].as_array().map(|_| strings(&grant[2]).into_iter().collect()),
                expires_at: None,
            };
            ids.insert(bearer.clone(), registry.register(bearer, &access).unwrap());
        }
        let mut config = case["config"].clone();
        config["path"] = json!(ledger);
        config["keys_db"] = json!(keys);
        config["ledger_id"] = json!(ledger_id);
        let served = open(&config).unwrap();
        let mut handles: Vec<String> = Vec::new();
        for (at, step) in case["steps"].as_array().unwrap().iter().enumerate() {
            let step = place_all(step, &handles, &ids);
            if step["call"].is_null() {
                sql(&ledger, &strings(&step["ledger"]));
                sql(&keys, &strings(&step["keys"]));
                continue;
            }
            calls += 1;
            let mut answer = call(&served, &step["call"]).await;
            let created = step["call"]["method"] == "POST" && answer["status"] == 200;
            if created {
                let body: Json = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
                handles.push(body["id"].as_str().unwrap().to_owned());
            }
            let mut wanted = place_all(&step["answer"], &handles, &ids);
            told_why(&mut answer);
            for side in [&mut answer, &mut wanted] {
                // A 401 or a body that isn't JSON is answered before this crate.
                side.as_object_mut().unwrap().retain(|k, v| k != "body" || *v != "");
            }
            assert_eq!(answer, wanted, "{name} step {at}");
        }
        let db = rusqlite::Connection::open(&ledger).unwrap();
        let rows = |text: &str| -> Vec<Json> {
            let mut query = db.prepare(text).unwrap();
            let cell = |row: &rusqlite::Row<'_>, at| match row.get_ref(at).unwrap() {
                rusqlite::types::ValueRef::Null => Json::Null,
                rusqlite::types::ValueRef::Integer(n) => n.into(),
                value => value.as_str().unwrap().into(),
            };
            query
                .query_map([], |row| Ok(json!([cell(row, 0), cell(row, 1)])))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let charges = rows(
            "SELECT budget_attempts.estimate, actual FROM budget_attempts \
             JOIN budget_groups USING (attempt) ORDER BY budget_groups.rowid, scope",
        );
        assert_eq!(json!(charges), case["charges"], "{name}");
        let objects =
            rows("SELECT state, count(*) FROM response_objects GROUP BY state ORDER BY state");
        assert_eq!(json!(objects), case["objects"], "{name}");
    }
    assert!(calls > 500, "{calls}");
}
