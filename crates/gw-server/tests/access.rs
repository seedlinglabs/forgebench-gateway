//! Which key may do what, over real sockets: the storage key, a leased key, teams, and what a file for a batch may
//! name. And who keeps the batches if Python has to serve everything.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

use bytes::Bytes;
use gw_http_server::{Config as Http, Server, Stop};
use gw_server::{Extras, Providers, build};
use gw_store_sqlite::{ClientAccess, KeyRegistry, provision_budget_db};
use gw_types::*;
use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

const STORAGE_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const CHAT: &str = "/v1/chat/completions";
const EMBED: &str = "/v1/embeddings";
const REPLY: &str = r#"{"id":"c","object":"chat.completion","created":1,"model":"gpt-4.1-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;

/// Files, batches and chats, without a socket.
struct Provider {
    files: Mutex<HashMap<String, usize>>,
    calls: AtomicU64,
    open: watch::Sender<bool>,
}

struct Whole(Option<Bytes>);
impl ProviderBody for Whole {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, GatewayError>> {
        Box::pin(std::future::ready(Ok(self.0.take())))
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

impl Provider {
    async fn answer(&self, out: Outbound, cx: &AttemptCx) -> Result<ProviderReply, GatewayError> {
        cx.mark_sent();
        self.calls.fetch_add(1, SeqCst);
        self.open.subscribe().wait_for(|open| *open).await.unwrap();
        let path = out.url.split_once(".com").unwrap().1;
        let mut files = self.files.lock().unwrap();
        let id = match path.strip_prefix("/v1/files/") {
            Some(id) => id.to_owned(),
            None => format!("file-R{}", files.len()),
        };
        if path == "/v1/files" {
            let body = out.body.to_bytes();
            let find =
                |text: &[u8]| body.windows(text.len()).rposition(|part| part == text).unwrap();
            files.insert(id.clone(), find(b"\r\n--") - find(b"\r\n\r\n") - 4);
        }
        let body = if path.starts_with("/v1/files") {
            json!({"id": id, "object": "file", "purpose": "batch", "bytes": files[&id], "created_at": 1_700_000_000, "status": "processed"}).to_string()
        } else {
            REPLY.to_owned()
        };
        let headers = vec![
            ("content-type".to_owned(), "application/json".to_owned()),
            ("content-length".to_owned(), body.len().to_string()),
        ];
        let head = ReplyHead { status: 200, headers };
        Ok(ProviderReply { head, body: Box::new(Whole(Some(body.into()))) })
    }
}

impl ProviderClient for Provider {
    fn send<'a>(
        &'a self,
        out: Outbound,
        _: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(self.answer(out, cx))
    }
}
impl gw_batches::Http for Provider {
    fn send<'a>(
        &'a self,
        _: gw_batches::Method,
        out: Outbound,
        _: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(self.answer(out, cx))
    }
}
impl gw_stored_responses::StoredClient for Provider {
    fn send<'a>(
        &'a self,
        _: gw_stored_responses::Verb,
        out: Outbound,
        _: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(self.answer(out, cx))
    }
}

/// Answers each lookup with the next of its callers, as a leased grant that changes meanwhile.
struct Leased(Mutex<Vec<Option<Caller>>>);
impl KeyStore for Leased {
    fn lookup<'a>(&'a self, _: &'a [u8; 32]) -> BoxFuture<'a, Result<Option<Caller>, StoreError>> {
        let mut answers = self.0.lock().unwrap();
        assert!(!answers.is_empty(), "one lookup too many");
        Box::pin(std::future::ready(Ok(answers.remove(0))))
    }
    fn recheck_after_upload(&self) -> bool {
        true
    }
}

struct Lab {
    root: PathBuf,
    address: SocketAddr,
    provider: Arc<Provider>,
    stop: watch::Sender<Stop>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.stop.send(Stop::Now);
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// A gateway with the policy that `change` leaves, and the keys `(key, client, models)`.
fn lab(
    keys: &[(&str, &str, &[&str])],
    leased: Option<Leased>,
    python: bool,
    change: impl Fn(&mut Json),
) -> Lab {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!("gw-access-{}-{}", std::process::id(), NEXT.fetch_add(1, SeqCst));
    let root = std::env::temp_dir().join(name);
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o700)).unwrap();
    let registry = KeyRegistry::open(&root.join("keys.db"), true).unwrap();
    for (key, client, models) in keys {
        let access = ClientAccess {
            client_id: (*client).into(),
            models: models.iter().map(|model| (*model).to_owned()).collect(),
            operations: None,
            expires_at: None,
        };
        registry.register(key, &access).unwrap();
    }
    let spend = root.join("spend.db");
    let ledger = provision_budget_db(&spend).unwrap();
    let (cap, price) =
        (json!({"daily": 1_000_000}), json!({"input_per_token": 1, "output_per_token": 1}));
    let mut policy = json!({
        "version": 1, "key_db": root.join("keys.db"), "budget_db": spend, "budget_ledger_id": ledger,
        "client_budgets": {"a": cap, "b": cap, "c": cap},
        "managed_batches": {"chat": "chat", "tools": "chat", "vec": "embeddings"},
        "model_prices": {
            "openai": {"gpt-4.1-mini": {"text": price}, "gpt-4o": {"text": price}, "text-embedding-3-small": {"embeddings_input_per_token": 1}},
            "gemini": {"gemini-2.5-flash": {"text": price}},
        },
    });
    change(&mut policy);
    let file = root.join("policy.json");
    std::fs::write(&file, policy.to_string()).unwrap();
    std::fs::set_permissions(&file, PermissionsExt::from_mode(0o600)).unwrap();
    let mut models = json!({"chat": "openai/gpt-4.1-mini", "tools": "openai/gpt-4o", "vec": "openai/text-embedding-3-small"});
    if policy["model_prices"].get("gemini").is_some() {
        models["gem"] = "gemini/gemini-2.5-flash".into();
    }
    let env = HashMap::from([
        ("FORGEBENCH_GATEWAY_POLICY", file.to_string_lossy().into_owned()),
        ("FORGEBENCH_GATEWAY_MODELS", models.to_string()),
        ("FORGEBENCH_GATEWAY_MAX_ATTEMPTS", "1".to_owned()),
        ("FORGEBENCH_BATCH_STORAGE_KEY", STORAGE_KEY.to_owned()),
        ("FORGEBENCH_STORED_RESPONSES_KEY", STORAGE_KEY.replace('A', "B")),
        ("FORGEBENCH_BATCH_POLL_SECONDS", "0".to_owned()),
        ("OPENAI_API_KEY", "synthetic-openai-key".to_owned()),
        ("GEMINI_API_KEY", "synthetic-gemini-key".to_owned()),
    ]);
    let read = |name: &str| env.get(name).cloned();
    let config = gw_policy_config::load_with(&read, leased.is_some()).unwrap();
    let provider = Arc::new(Provider {
        files: Mutex::default(),
        calls: AtomicU64::new(0),
        open: watch::channel(true).0,
    });
    let extras = Extras {
        client: Some(provider.clone()),
        objects: Some(Providers { stored: provider.clone(), batches: provider.clone() }),
        keys: leased.map(|keys| Arc::new(keys) as Arc<dyn KeyStore>),
        python: python.then(|| root.join("python.sock")),
        ..Extras::default()
    };
    let app = build(config, extras).unwrap();
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), Http::default()).unwrap();
    let address = server.address();
    let (stop, stopped) = watch::channel(Stop::No);
    tokio::spawn(async move { server.serve(Arc::new(app), stopped).await });
    Lab { root, address, provider, stop }
}

impl Lab {
    async fn begin(&self, key: &str, line: &str, kind: &str, length: usize) -> TcpStream {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let head = format!(
            "{line} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {key}\r\nconnection: close\r\n\
             content-type: {kind}\r\ncontent-length: {length}\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream
    }

    async fn ask(&self, key: &str, line: &str, body: &str) -> (u16, String) {
        let mut stream = self.begin(key, line, "application/json", body.len()).await;
        stream.write_all(body.as_bytes()).await.unwrap();
        answer(&mut stream).await
    }

    async fn upload(&self, key: &str, alias: &str) -> (u16, String) {
        let row = match alias {
            "vec" => {
                json!({"custom_id": "1", "method": "POST", "url": EMBED, "body": {"model": alias, "input": "hi"}})
            }
            _ => {
                json!({"custom_id": "1", "method": "POST", "url": CHAT, "body": {"model": alias, "messages": [{"role": "user", "content": "hi"}], "max_tokens": 9}})
            }
        };
        let part = "--B\r\ncontent-disposition: form-data; name=";
        let body = format!(
            "{part}\"purpose\"\r\n\r\nbatch\r\n{part}\"file\"; filename=\"in.jsonl\"\r\n\r\n{row}\n\r\n--B--\r\n"
        );
        let kind = "multipart/form-data; boundary=B";
        let mut stream = self.begin(key, "POST /v1/files", kind, body.len()).await;
        stream.write_all(body.as_bytes()).await.unwrap();
        answer(&mut stream).await
    }

    fn calls(&self) -> u64 {
        self.provider.calls.load(SeqCst)
    }
}

async fn answer(stream: &mut TcpStream) -> (u16, String) {
    let mut out = String::new();
    timeout(Duration::from_secs(20), stream.read_to_string(&mut out)).await.unwrap().unwrap();
    let (head, body) = out.split_once("\r\n\r\n").unwrap();
    (head.get(9..12).unwrap().parse().unwrap(), body.to_owned())
}

fn chat(alias: &str) -> String {
    json!({"model": alias, "messages": [{"role": "user", "content": "hi"}], "max_tokens": 5})
        .to_string()
}

fn no_gemini(policy: &mut Json) {
    policy["model_prices"].as_object_mut().unwrap().remove("gemini");
}

const ALL: &[&str] = &["chat", "tools", "vec"];

/// A batch runs later and somewhere else, so all its grants are checked when its file arrives.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_names_only_what_its_key_may_use() {
    let keys: &[(&str, &str, &[&str])] =
        &[("key-a", "a", ALL), ("key-vec", "a", &["vec"]), ("key-b", "b", ALL)];
    let lab = lab(keys, None, false, |policy| {
        no_gemini(policy);
        policy["tool_allowlists"] = json!({"tools": ["lookup"]});
        policy["client_teams"] = json!({"a": "all", "b": "chats", "c": "chats"});
        policy["team_operations"] =
            json!({"all": [CHAT, EMBED, "/v1/files"], "chats": [CHAT, "/v1/files"]});
    });
    for (key, alias, status) in [
        ("key-a", "chat", 200),
        ("key-a", "vec", 200),
        ("key-b", "chat", 200),
        ("key-vec", "chat", 403), // the key lacks the model
        ("key-a", "tools", 403),  // a batch can't enforce the tool rule
        ("key-b", "vec", 403),    // the team lacks the route
    ] {
        let (before, answer) = (lab.calls(), lab.upload(key, alias).await);
        assert_eq!(answer.0, status, "{key} {alias} {}", answer.1);
        assert_eq!(lab.calls() - before, u64::from(status == 200), "{key} {alias}");
    }
}

/// `client_concurrency` counts files and chats together, and the place comes back.
#[tokio::test(flavor = "multi_thread")]
async fn files_and_chats_share_one_place() {
    let lab = lab(&[("key-a", "a", ALL), ("key-b", "b", ALL)], None, false, |policy| {
        no_gemini(policy);
        policy["client_concurrency"] = json!({"a": 1, "b": 1, "c": 1});
    });
    let (status, file) = lab.upload("key-a", "chat").await;
    assert_eq!(status, 200, "{file}");
    let file: Json = serde_json::from_str(&file).unwrap();
    let line = format!("GET /v1/files/{}", file["id"].as_str().unwrap());
    for _ in 0..2 {
        let before = lab.calls();
        lab.provider.open.send_replace(false);
        let mut first = lab.begin("key-a", &line, "application/json", 0).await;
        timeout(Duration::from_secs(20), async {
            while lab.calls() == before {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(lab.ask("key-a", "GET /v1/files", "").await.0, 429);
        assert_eq!(lab.ask("key-a", &format!("POST {CHAT}"), &chat("chat")).await.0, 429);
        assert_eq!(lab.ask("key-b", "GET /v1/files", "").await.0, 200);
        lab.provider.open.send_replace(true);
        assert_eq!(answer(&mut first).await.0, 200);
    }
    assert_eq!(lab.ask("key-a", &format!("POST {CHAT}"), &chat("chat")).await.0, 200);
}

/// Somebody registered the key that opens the stored files. It is still no client key.
#[tokio::test(flavor = "multi_thread")]
async fn the_storage_key_opens_nothing() {
    let lab = lab(&[(STORAGE_KEY, "a", ALL), ("key-a", "a", ALL)], None, false, no_gemini);
    for (key, status) in [("key-a", 200), (STORAGE_KEY, 401)] {
        assert_eq!(lab.ask(key, "GET /v1/files", "").await.0, status);
        assert_eq!(lab.ask(key, &format!("POST {CHAT}"), &chat("chat")).await.0, status);
    }
    assert_eq!(lab.calls(), 1);
}

/// Neither an expired key nor two credentials in one request.
#[tokio::test(flavor = "multi_thread")]
async fn only_one_live_key_opens_anything() {
    let lab = lab(&[("key-a", "a", ALL), ("key-old", "a", ALL)], None, false, no_gemini);
    let db = rusqlite::Connection::open(lab.root.join("keys.db")).unwrap();
    let digest: [u8; 32] = Sha256::digest("key-old").into();
    let sql = "UPDATE client_keys SET expires = 1700000000 WHERE digest = ?1";
    assert_eq!(db.execute(sql, [&digest[..]]).unwrap(), 1);
    for (key, status) in [("key-a", 200), ("key-old", 401), ("key-a\r\nx-api-key: key-a", 401)] {
        assert_eq!(lab.ask(key, "GET /v1/files", "").await.0, status, "{key}");
        assert_eq!(lab.ask(key, &format!("POST {CHAT}"), &chat("chat")).await.0, status, "{key}");
    }
    assert_eq!(lab.calls(), 1);
}

/// A lease was good when the headers came. By the end of the upload it may be gone or changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_leased_key_is_looked_up_again_after_the_upload() {
    let caller = |models: &[&str]| {
        Some(Caller {
            client: Some("a".into()),
            team: None,
            models: Arc::new(models.iter().map(|model| (*model).to_owned()).collect()),
            operations: None,
            expires_at: None,
            digest: Sha256::digest("key-a").into(),
        })
    };
    let good = || caller(ALL);
    let answers = vec![good(), good(), good(), None, good(), caller(&["chat"])];
    let lab = lab(&[], Some(Leased(Mutex::new(answers))), false, |policy| {
        no_gemini(policy);
        let fields = policy.as_object_mut().unwrap();
        fields.remove("key_db");
        fields.remove("managed_batches");
        fields.insert("key_source".into(), "external".into());
    });
    for status in [200, 401, 403] {
        let answer = lab.ask("key-a", &format!("POST {CHAT}"), &chat("chat")).await;
        assert_eq!(answer.0, status, "{}", answer.1);
    }
    assert_eq!(lab.calls(), 1);
}

fn leased(policy: &mut Json) {
    no_gemini(policy);
    let fields = policy.as_object_mut().unwrap();
    fields.remove("key_db");
    fields.remove("managed_batches");
    fields.insert("key_source".into(), "external".into());
}

fn holder() -> Option<Caller> {
    Some(Caller {
        client: Some("a".into()),
        team: None,
        models: Arc::new(ALL.iter().map(|model| (*model).to_owned()).collect()),
        operations: None,
        expires_at: None,
        digest: Sha256::digest("key-a").into(),
    })
}

/// Quotes and reports read a body too, and it can end after a revocation was confirmed.
#[tokio::test(flavor = "multi_thread")]
async fn local_answers_look_a_leased_key_up_again() {
    let answers = vec![holder(), holder(), holder(), None, holder(), holder(), holder(), None];
    let lab = lab(&[], Some(Leased(Mutex::new(answers))), false, |policy| {
        leased(policy);
        policy["cost_estimate_units_per_usd"] = 1_000_000.into();
        policy["self_key_info"] = true.into();
    });
    let quote = json!({"model": "chat", "input_tokens": 5, "output_tokens": 5}).to_string();
    for (line, body) in [("POST /v1/cost/estimate", &*quote), ("GET /v1/key/info", "")] {
        for status in [200, 401] {
            let answer = lab.ask("key-a", line, body).await;
            assert_eq!(answer.0, status, "{line} {}", answer.1);
        }
    }
}

/// Python doesn't hear of a revocation here. What only it serves needs a key of this process too.
#[tokio::test(flavor = "multi_thread")]
async fn python_gets_no_request_with_a_revoked_key() {
    // One for each list, and for a body one before it and one after.
    let answers = vec![None, holder(), holder(), holder(), holder(), None];
    let lab = lab(&[], Some(Leased(Mutex::new(answers))), true, leased);
    let python = tokio::net::UnixListener::bind(lab.root.join("python.sock")).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let calls = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = python.accept().await.unwrap();
            let mut text = vec![0; 9000];
            let mut length = stream.read(&mut text).await.unwrap();
            while text[..length].starts_with(b"POST") && !text[..length].ends_with(b"}") {
                length += stream.read(&mut text[length..]).await.unwrap();
            }
            calls.lock().unwrap().push(String::from_utf8_lossy(&text[..length]).into_owned());
            let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
            stream.write_all(reply).await.unwrap();
        }
    });
    let (list, create) = ("GET /v1/batches", "POST /v1beta/interactions");
    let body = json!({"model": "chat", "input": "hi"}).to_string();
    for (line, body, status) in
        [(list, "", 401), (list, "", 200), (create, &*body, 200), (create, &body, 401)]
    {
        let answer = lab.ask("key-a", line, body).await;
        assert_eq!(answer.0, status, "{line} {}", answer.1);
    }
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].ends_with(&body), "the whole body goes on: {}", seen[1]);
}

/// The policy has teams, and this client is in none.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_without_a_team_gets_nothing() {
    let lab = lab(&[("key-a", "a", ALL), ("key-b", "b", ALL)], None, false, |policy| {
        no_gemini(policy);
        policy["client_budgets"].as_object_mut().unwrap().remove("b");
        policy["client_teams"] = json!({"a": "t", "c": "t"});
        policy["team_concurrency"] = json!({"t": 8});
        policy["stored_responses"] = json!({"chat": {"cached_input_per_token": 1}});
    });
    let stored = format!("GET /v1/responses/resp_fb_{}", "0".repeat(64));
    let (chats, google) = (format!("POST {CHAT}"), "GET /v1beta/models".to_owned());
    let all = [
        (&stored, String::new(), "Gateway team membership unavailable", 404),
        // Before the body is even read.
        (&chats, "{".to_owned(), "Gateway concurrency limit unavailable", 400),
        (&google, String::new(), "Gateway concurrency limit unavailable", 200),
    ];
    for (line, body, text, member) in &all {
        let (status, answer) = lab.ask("key-b", line, body).await;
        assert!(status == 403 && answer.contains(text), "{line} {status} {answer}");
        assert_eq!(lab.ask("key-a", line, body).await.0, *member, "{line}");
    }
    assert_eq!(lab.ask("key-b", "GET /v1/files", "").await.0, 403);
    assert_eq!(lab.calls(), 0);
}

/// Two processes that both keep the batches would both poll, and settle, every job.
#[tokio::test(flavor = "multi_thread")]
async fn batches_stay_closed_if_python_serves_everything() {
    // Gemini has routes that only Python serves, so it must also keep the limits in memory.
    let limits = |policy: &mut Json| policy["client_limits"] = json!({"a": {"rpm": 9}});
    for (python, change, tables) in
        [(true, &limits as &dyn Fn(&mut Json), 0), (false, &limits, 1), (true, &|_| (), 1)]
    {
        let lab = lab(&[("key-a", "a", ALL)], None, python, |policy| {
            policy["client_budgets"] = json!({"a": {"daily": 1_000_000}});
            change(policy);
        });
        let db = rusqlite::Connection::open(lab.root.join("spend.db")).unwrap();
        let sql = "SELECT COUNT(*) FROM sqlite_master WHERE name = 'batch_jobs'";
        let found: i64 = db.query_row(sql, [], |row| row.get(0)).unwrap();
        assert_eq!(found, tables, "opening them creates their table");
    }
}
