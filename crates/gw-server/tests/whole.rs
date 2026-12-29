//! If Python has to serve every request, this process answers none itself and counts none.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

use gw_http_server::{Config as Http, Server, Stop};
use gw_server::{Extras, build};
use gw_store_sqlite::{ClientAccess, KeyRegistry, provision_budget_db};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixListener};

const KEY: &str = "synthetic-client-key";

fn private() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = format!("gw-whole-{}-{}", std::process::id(), NEXT.fetch_add(1, SeqCst));
    let path = std::env::temp_dir().join(name);
    std::fs::create_dir(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

/// Stands in for Python, and notes the first line of each request.
fn python(socket: &Path) -> Arc<Mutex<Vec<String>>> {
    let (seen, listener) = (Arc::new(Mutex::new(Vec::new())), UnixListener::bind(socket).unwrap());
    let lines = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = Vec::new();
            while !raw.windows(4).any(|w| w == b"\r\n\r\n") {
                assert_ne!(stream.read_buf(&mut raw).await.unwrap(), 0);
            }
            let text = String::from_utf8_lossy(&raw);
            lines.lock().unwrap().push(text.split(" HTTP").next().unwrap().to_owned());
            let answer = b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 6\r\n\r\npython";
            stream.write_all(answer).await.unwrap();
        }
    });
    seen
}

async fn ask(at: std::net::SocketAddr, line: &str, body: &str) -> String {
    let mut stream = TcpStream::connect(at).await.unwrap();
    let head = format!(
        "{line} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {KEY}\r\nconnection: close\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    let mut out = String::new();
    stream.read_to_string(&mut out).await.unwrap();
    out
}

async fn every_request_goes_to_python(python_only: bool) {
    let root = private();
    let keys = root.join("keys.db");
    let access = ClientAccess {
        client_id: "a".into(),
        models: ["chat".to_owned()].into(),
        operations: None,
        expires_at: None,
    };
    KeyRegistry::open(&keys, true).unwrap().register(KEY, &access).unwrap();
    let spend = root.join("spend.db");
    let ledger = provision_budget_db(&spend).unwrap();
    // Gemini has routes that only Python serves, so it must keep the limits in memory.
    let price = serde_json::json!({"input_per_token": 1, "output_per_token": 1});
    let policy = serde_json::json!({
        "version": 1, "key_db": keys, "client_limits": {"a": {"rpm": 1}},
        "budget_db": spend, "budget_ledger_id": ledger, "client_budgets": {"a": {"daily": 1000}},
        "cost_estimate_units_per_usd": 1000,
        "model_prices": {
            "openai": {"gpt-4o-mini": {"text": price}},
            "gemini": {"gemini-2.5-flash": {"text": price}},
        },
    });
    let file = root.join("policy.json");
    std::fs::write(&file, policy.to_string()).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let env: HashMap<&str, String> = [
        ("FORGEBENCH_GATEWAY_POLICY", file.to_string_lossy().into_owned()),
        (
            "FORGEBENCH_GATEWAY_MODELS",
            r#"{"chat":"openai/gpt-4o-mini","gem":"gemini/gemini-2.5-flash"}"#.into(),
        ),
        ("OPENAI_API_KEY", "synthetic-openai-key".into()),
        ("GEMINI_API_KEY", "synthetic-gemini-key".into()),
    ]
    .into();
    let config = gw_policy_config::load(&|name| env.get(name).cloned()).unwrap();
    let socket = root.join("python.sock");
    let seen = python(&socket);
    let extras = Extras { python: Some(socket), python_only, ..Extras::default() };
    let app = build(config, extras).unwrap();
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), Http::default()).unwrap();
    let at = server.address();
    let (stop, stopped) = tokio::sync::watch::channel(Stop::No);
    let running = tokio::spawn(server.serve(Arc::new(app.clone()), stopped));

    let quote = r#"{"model":"chat","input_tokens":5,"output_tokens":5}"#;
    let chat = r#"{"model":"chat","messages":[{"role":"user","content":"hi"}],"max_tokens":5}"#;
    let all = [
        ("POST /v1/cost/estimate", quote),
        ("POST /v1/chat/completions", chat),
        ("GET /v1/models", ""),
        ("GET /v1/model/info", ""),
    ];
    for (line, body) in all {
        let answer = ask(at, line, body).await;
        assert!(answer.ends_with("python"), "{line} was answered here: {answer}");
    }
    let wanted: Vec<_> = all.iter().map(|(line, _)| (*line).to_owned()).collect();
    assert_eq!(*seen.lock().unwrap(), wanted);
    stop.send_replace(Stop::Now);
    running.await.unwrap();
    app.shutdown(Duration::ZERO, Duration::from_secs(5)).await;
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn limits_in_memory_have_one_owner() {
    every_request_goes_to_python(false).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn python_only_leaves_nothing_here() {
    every_request_goes_to_python(true).await;
}
