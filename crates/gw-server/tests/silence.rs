//! The path to the provider dies while a stream waits for its first byte. The client gets an
//! error, and the money stays held, because the provider may bill the call.
#![allow(clippy::unwrap_used, clippy::panic, missing_docs)]

use gw_http_client::{Client, Options, Trust};
use gw_http_server::{Config as Http, Server, Stop};
use gw_server::{Extras, Reroute, build};
use gw_store_sqlite::{ClientAccess, KeyRegistry, provision_budget_db};
use serde_json::json;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
#[ignore = "needs root and iptables"]
async fn the_money_stays_held_when_the_path_dies() {
    let root = std::env::temp_dir().join(format!("gw-silence-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o700)).unwrap();
    let access = ClientAccess {
        client_id: "a".into(),
        models: ["chat".to_owned(), "claude".to_owned()].into(),
        operations: None,
        expires_at: None,
    };
    KeyRegistry::open(&root.join("keys.db"), true).unwrap().register("sk-a", &access).unwrap();
    let spend = root.join("spend.db");
    let ledger = provision_budget_db(&spend).unwrap();
    let price = json!({"text": {"input_per_token": 1, "output_per_token": 1}});
    let policy = json!({
        "version": 1, "key_db": root.join("keys.db"), "budget_db": spend, "budget_ledger_id": ledger,
        "client_budgets": {"a": {"daily": 1_000_000}},
        "model_prices": {"openai": {"gpt-4.1-mini": price}, "anthropic": {"claude-sonnet-4-5": price}},
    });
    let file = root.join("policy.json");
    std::fs::write(&file, policy.to_string()).unwrap();
    std::fs::set_permissions(&file, PermissionsExt::from_mode(0o600)).unwrap();
    let models = json!({"chat": "openai/gpt-4.1-mini", "claude": "anthropic/claude-sonnet-4-5"});
    let env = HashMap::from([
        ("FORGEBENCH_GATEWAY_POLICY", file.to_string_lossy().into_owned()),
        ("FORGEBENCH_GATEWAY_MODELS", models.to_string()),
        ("OPENAI_API_KEY", "synthetic-openai-key".to_owned()),
        ("ANTHROPIC_API_KEY", "synthetic-anthropic-key".to_owned()),
    ]);

    // It takes every request and never answers, and nothing of it arrives any more.
    let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = provider.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut open = Vec::new();
        loop {
            let (mut tcp, peer) = provider.accept().await.unwrap();
            let mut some = [0; 4096];
            assert!(tcp.read(&mut some).await.unwrap() > 0);
            open.push(tcp);
            let (from, to) = (port.to_string(), peer.port().to_string());
            let rule = ["-I", "INPUT", "-p", "tcp", "--sport", &from, "--dport", &to, "-j", "DROP"];
            assert!(Command::new("iptables").args(rule).status().unwrap().success());
        }
    });
    let client = Arc::new(Client::new(Options::new(Trust::empty())).unwrap());
    let extras = Extras {
        client: Some(Arc::new(Reroute::new(client, &format!("http://127.0.0.1:{port}")))),
        ..Extras::default()
    };
    let config = gw_policy_config::load(&|name| env.get(name).cloned()).unwrap();
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), Http::default()).unwrap();
    let address = server.address();
    let (_stop, stopped) = tokio::sync::watch::channel(Stop::No);
    tokio::spawn(server.serve(Arc::new(build(config, extras).unwrap()), stopped));

    let ask = |path: &'static str, model: &'static str| async move {
        let body = json!({"model": model, "stream": true, "max_tokens": 50, "messages": [{"role": "user", "content": "Hi"}]}).to_string();
        let head = format!(
            "POST {path} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer sk-a\r\nanthropic-version: 2023-06-01\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n",
            body.len()
        );
        let mut stream = TcpStream::connect(address).await.unwrap();
        let began = Instant::now();
        stream.write_all(format!("{head}{body}").as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!((40..60).contains(&began.elapsed().as_secs()), "{:?}", began.elapsed());
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        let body = answer.split_once("\r\n\r\n").unwrap().1;
        serde_json::from_str::<serde_json::Value>(body).unwrap()
    };
    let (chat, messages) =
        tokio::join!(ask("/v1/chat/completions", "chat"), ask("/v1/messages", "claude"));
    for body in [chat, messages] {
        assert_eq!(body["error"]["message"], "ReadError: timed out", "{body}");
    }

    tokio::time::sleep(Duration::from_secs(1)).await;
    let db = rusqlite::Connection::open(&spend).unwrap();
    let count = "SELECT count(DISTINCT attempt), count(actual) FROM budget_attempts";
    let held: (i64, i64) = db.query_row(count, [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
    assert_eq!(held, (2, 0), "both holds are pending");
    std::fs::remove_dir_all(&root).unwrap();
}
