//! What one client may take at once, what the operator is told, and which key is never a client's.
//! Real stores, a fake provider, no Python and no socket, so that plain `cargo test` runs it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

use bytes::Bytes;
use gw_batches::{
    Action, BatchStore, Batches, Endpoint, Http, Limits, Method, Rates, ReadBody, Reply, Request,
    RouteSettings, Settings, Stores,
};
use gw_store_sqlite::{
    ClientAccess, KeyRegistry, SqliteBudget, SqliteKeys, digest, provision_budget_db,
};
use gw_types::*;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};

const STORAGE_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const CHAT: &str = "/v1/chat/completions";
/// Long enough for whatever isn't blocked to go on.
const MOMENT: Duration = Duration::from_millis(400);
const LONG: Duration = Duration::from_secs(20);

/// What happens to the next `POST /v1/batches`.
#[derive(Clone, Copy, PartialEq)]
enum Submit {
    Fine,
    /// The job ran, but no answer came.
    Lost,
    /// It never left.
    Unsent,
    /// The job is over at once, and its result file can't be read.
    Unreadable,
}

struct Provider {
    files: Mutex<HashMap<String, (Bytes, &'static str)>>,
    jobs: Mutex<HashMap<String, Value>>,
    next: AtomicU64,
    /// Calls that arrived, and whether they get an answer now.
    calls: AtomicU64,
    open: watch::Sender<bool>,
    submit: Mutex<Submit>,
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

fn parse(text: String) -> Value {
    JsonText::client(text.into()).unwrap().value()
}

impl Provider {
    fn add(&self, data: Bytes, purpose: &'static str) -> String {
        let id = format!("file-R{}", self.next.fetch_add(1, SeqCst));
        self.files.lock().unwrap().insert(id.clone(), (data, purpose));
        id
    }

    fn metadata(&self, id: &str) -> Option<Bytes> {
        let files = self.files.lock().unwrap();
        let (data, purpose) = files.get(id)?;
        let size = data.len();
        Some(
            format!(
                r#"{{"id":"{id}","object":"file","purpose":"{purpose}","bytes":{size},"created_at":1700000000,"status":"processed"}}"#
            )
            .into(),
        )
    }

    /// The job is over and has one answered row.
    fn finish(&self, id: &str, output: &str) {
        let mut jobs = self.jobs.lock().unwrap();
        let job = jobs.get_mut(id).unwrap();
        job.set("status", "completed".into());
        job.set("completed_at", 1_700_000_100u64.into());
        job.set("output_file_id", output.into());
        job.set("request_counts", parse(r#"{"total":1,"completed":1,"failed":0}"#.to_owned()));
    }

    fn answer(&self, method: Method, path: &str, body: &Bytes) -> Option<Bytes> {
        if (method, path) == (Method::Post, "/v1/files") {
            let find = |text: &[u8], from: usize| {
                from + body[from..].windows(text.len()).position(|w| w == text).unwrap()
            };
            let start = find(b"application/jsonl\r\n\r\n", 0) + 21;
            let id = self.add(body.slice(start..find(b"\r\n--", start)), "batch");
            return self.metadata(&id);
        }
        if let Some(id) = path.strip_prefix("/v1/files/") {
            return match id.strip_suffix("/content") {
                Some(id) => self.files.lock().unwrap().get(id).map(|(data, _)| data.clone()),
                None => self.metadata(id),
            };
        }
        if (method, path) == (Method::Post, "/v1/batches") {
            let id = format!("batch_R{}", self.next.fetch_add(1, SeqCst));
            let mut job = JsonText::client(body.clone()).unwrap().value();
            job.set("id", id.as_str().into());
            job.set("object", "batch".into());
            job.set("status", "validating".into());
            job.set("created_at", 1_700_000_000u64.into());
            self.jobs.lock().unwrap().insert(id.clone(), job);
            if *self.submit.lock().unwrap() == Submit::Unreadable {
                self.finish(&id, "file-missing");
            }
            return self.job(&id);
        }
        self.job(path.strip_prefix("/v1/batches/")?)
    }

    fn job(&self, id: &str) -> Option<Bytes> {
        let jobs = self.jobs.lock().unwrap();
        Some(py_dumps(jobs.get(id)?, PyStyle::Compact).unwrap().into())
    }
}

impl Http for Provider {
    fn send<'a>(
        &'a self,
        method: Method,
        out: Outbound,
        _: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(async move {
            let path = out.url.strip_prefix("https://api.openai.com").unwrap().to_owned();
            let submits = (method, &*path) == (Method::Post, "/v1/batches");
            let submit = *self.submit.lock().unwrap();
            if submits && submit == Submit::Unsent {
                return Err(GatewayError::transport("refused"));
            }
            cx.mark_sent();
            self.calls.fetch_add(1, SeqCst);
            self.open.subscribe().wait_for(|open| *open).await.unwrap();
            let body = self.answer(method, &path, &out.body.to_bytes());
            let body = body.ok_or_else(|| GatewayError::provider(404, "missing"))?;
            if submits && submit == Submit::Lost {
                return Err(GatewayError::transport("cut"));
            }
            let headers = vec![("content-length".to_owned(), body.len().to_string())];
            let head = ReplyHead { status: 200, headers };
            Ok(ProviderReply { head, body: Box::new(Whole(Some(body))) })
        })
    }
}

/// A body that is there once `ready` says so.
struct Arrives(Bytes, watch::Receiver<bool>);
impl ReadBody for Arrives {
    fn read_body(&mut self, _: u64) -> BoxFuture<'_, Result<Bytes, u16>> {
        Box::pin(async {
            self.1.wait_for(|ready| *ready).await.unwrap();
            Ok(self.0.clone())
        })
    }
}

struct Lab {
    root: PathBuf,
    batches: Batches,
    provider: Arc<Provider>,
    log: Arc<Mutex<Vec<String>>>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn caller(client: &str, key: &str) -> Caller {
    Caller {
        client: Some(client.into()),
        team: None,
        models: Arc::new(["chat".to_owned()].into()),
        operations: None,
        expires_at: None,
        digest: digest(key),
    }
}

fn lab(name: &str) -> Lab {
    let root = std::env::temp_dir().join(format!("gw-service-{name}-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o700)).unwrap();
    let (keys, spend) = (root.join("keys.db"), root.join("spend.db"));
    let registry = KeyRegistry::open(&keys, true).unwrap();
    for (key, client) in [("key-a", "a"), ("key-b", "b"), (STORAGE_KEY, "a")] {
        let access = ClientAccess {
            client_id: client.into(),
            models: ["chat".to_owned()].into(),
            operations: None,
            expires_at: None,
        };
        registry.register(key, &access).unwrap();
    }
    let ledger = provision_budget_db(&spend).unwrap();
    let provider = Arc::new(Provider {
        files: Mutex::default(),
        jobs: Mutex::default(),
        next: AtomicU64::new(1),
        calls: AtomicU64::new(0),
        open: watch::channel(true).0,
        submit: Mutex::new(Submit::Fine),
    });
    let target = Target {
        family: Family("openai"),
        model: "gpt-4.1-mini".into(),
        key: Secret::new("sk-provider-key"),
        destination: Destination::Fixed,
        timeout: LONG,
        replicas: Vec::new(),
    };
    let caps = |client: &str| -> Arc<[Cap]> {
        let limit = Some(Units(1 << 60));
        Arc::new([Cap { scope: format!("client:{client}"), daily: limit, monthly: limit }])
    };
    let log = Arc::new(Mutex::new(Vec::new()));
    let lines = log.clone();
    let settings = Settings {
        routes: vec![RouteSettings {
            alias: "chat".into(),
            target,
            endpoint: Endpoint::Chat,
            rates: Rates::new(Units(2), Units(7)).unwrap(),
            strict: false,
        }],
        limits: Limits { max_file_bytes: 4 << 20, max_lines: 10 },
        poll_seconds: 0,
        caps: ["a", "b"].map(|client| (client.to_owned(), caps(client))).into(),
        teams: HashMap::new(),
        allowed: Arc::new(|_, _, _| true),
        storage_key: Secret::new(STORAGE_KEY),
        log: Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
    };
    let stores = Stores {
        store: Arc::new(BatchStore::open(&spend, &ledger, STORAGE_KEY).unwrap()),
        keys: Arc::new(SqliteKeys::open(&keys, false).unwrap()),
        budget: Arc::new(SqliteBudget::new(&spend, &ledger).unwrap()),
        minutes: None,
        http: provider.clone(),
    };
    Lab { root, batches: Batches::new(settings, stores).unwrap(), provider, log }
}

/// `lines` requests with `fill` bytes of text each.
fn rows(lines: usize, fill: usize) -> Bytes {
    let fill = "x".repeat(fill);
    let line = |n| {
        format!(
            r#"{{"custom_id":"row-{n}","method":"POST","url":"{CHAT}","body":{{"model":"chat","messages":[{{"role":"user","content":"{fill}"}}],"max_tokens":9}}}}"#
        ) + "\n"
    };
    (0..lines).map(line).collect::<String>().into()
}

fn form(data: &Bytes) -> Bytes {
    let head = b"--B\r\ncontent-disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--B\r\n\
        content-disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\n\r\n";
    [head, &data[..], b"\r\n--B--\r\n"].concat().into()
}

impl Lab {
    /// Start one request whose body comes with `ready`.
    fn start(
        &self,
        client: &str,
        action: Action,
        body: Bytes,
        ready: watch::Receiver<bool>,
    ) -> JoinHandle<Reply> {
        let (batches, caller) = (self.batches.clone(), caller(client, &format!("key-{client}")));
        let kind = match action {
            Action::Upload => "multipart/form-data; boundary=B",
            _ => "application/json",
        };
        let headers = vec![("content-type".to_owned(), Bytes::from(kind))];
        let request = Request { action, query: None, headers };
        tokio::spawn(
            async move { batches.serve(request, &caller, &mut Arrives(body, ready)).await },
        )
    }

    async fn ask(&self, client: &str, action: Action, body: Bytes) -> Reply {
        let ready = watch::channel(true);
        timeout(LONG, self.start(client, action, body, ready.1)).await.unwrap().unwrap()
    }

    async fn upload(&self, client: &str, data: Bytes) -> String {
        id(&self.ask(client, Action::Upload, form(&data)).await)
    }

    async fn submit(&self, file: &str) -> Reply {
        let body = format!(
            r#"{{"input_file_id":"{file}","endpoint":"{CHAT}","completion_window":"24h"}}"#
        );
        self.ask("a", Action::Create, body.into()).await
    }

    fn lines(&self) -> Vec<String> {
        std::mem::take(&mut self.log.lock().unwrap())
    }

    /// Holds that nobody has settled.
    fn pending(&self) -> u32 {
        let db = rusqlite::Connection::open(self.root.join("spend.db")).unwrap();
        let sql = "SELECT COUNT(DISTINCT attempt) FROM budget_attempts WHERE actual IS NULL";
        db.query_row(sql, [], |row| row.get(0)).unwrap()
    }
}

fn id(reply: &Reply) -> String {
    assert_eq!(reply.status, 200, "{:?}", reply.body);
    let value = JsonText::client(reply.body.clone()).unwrap().value();
    value.get("id").and_then(Value::as_str).unwrap().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn one_client_has_two_calls_at_the_provider() {
    let lab = lab("work");
    let (a, b) = (lab.upload("a", rows(1, 9)).await, lab.upload("b", rows(1, 9)).await);
    lab.provider.open.send_replace(false);
    lab.provider.calls.store(0, SeqCst);
    let ready = watch::channel(true).1;
    let ask = |client, file: &str| {
        lab.start(client, Action::File(file.to_owned()), Bytes::new(), ready.clone())
    };
    let mut all: Vec<_> = (0..4).map(|_| ask("a", &a)).collect();
    sleep(MOMENT).await;
    assert_eq!(lab.provider.calls.load(SeqCst), 2);
    all.push(ask("b", &b));
    sleep(MOMENT).await;
    assert_eq!(lab.provider.calls.load(SeqCst), 3);
    lab.provider.open.send_replace(true);
    for one in all {
        assert_eq!(timeout(LONG, one).await.unwrap().unwrap().status, 200);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn one_client_has_four_uploads_under_way() {
    let lab = lab("upload");
    let body = form(&rows(1, 9));
    let (send, slow) = watch::channel(false);
    let ready = watch::channel(true).1;
    let mut all: Vec<_> =
        (0..4).map(|_| lab.start("a", Action::Upload, body.clone(), slow.clone())).collect();
    sleep(MOMENT).await;
    let fifth = lab.start("a", Action::Upload, body.clone(), ready);
    assert_eq!(lab.ask("b", Action::Upload, body).await.status, 200);
    sleep(MOMENT).await;
    assert!(!fifth.is_finished(), "a fifth upload didn't wait");
    send.send_replace(true);
    all.push(fifth);
    for one in all {
        assert_eq!(timeout(LONG, one).await.unwrap().unwrap().status, 200);
    }
}

/// A reply counts until its reader has it, and a settlement waits for the same memory.
#[tokio::test(flavor = "multi_thread")]
async fn downloads_and_results_share_one_clients_memory() {
    let lab = lab("memory");
    let small = lab.upload("a", rows(1, 9)).await;
    let large = lab.upload("a", rows(4, 1_000_000)).await;
    let job = id(&lab.submit(&small).await);
    let content = || lab.ask("a", Action::Content(large.clone()), Bytes::new());
    let mut held = Vec::new();
    let refused = loop {
        let reply = content().await;
        if reply.status != 200 {
            break reply.status;
        }
        held.push(reply);
        assert!(held.len() < 30, "downloads are not counted");
    };
    // 26 times 3.8 MiB. The limit is 100 MiB.
    assert_eq!((refused, held.len()), (429, 26));
    // The result of a batch needs 0.95 MiB. That much isn't left.
    let row = {
        let jobs = lab.provider.jobs.lock().unwrap();
        let input = jobs.values().next().unwrap().get("input_file_id").unwrap().clone();
        let files = lab.provider.files.lock().unwrap();
        let line = JsonText::client(files[input.as_str().unwrap()].0.clone()).unwrap().value();
        line.get("custom_id").and_then(Value::as_str).unwrap().to_owned()
    };
    let text = "y".repeat(1_000_000);
    let line = format!(
        r#"{{"custom_id":"{row}","error":null,"response":{{"status_code":200,"body":{{"object":"chat.completion","model":"gpt-4.1-mini","usage":{{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}},"choices":[{{"index":0,"message":{{"role":"assistant","content":"{text}","refusal":null}},"logprobs":null,"finish_reason":"stop"}}]}}}}}}"#
    ) + "\n";
    let output = lab.provider.add(line.into(), "batch_output");
    let remote = lab.provider.jobs.lock().unwrap().keys().next().unwrap().clone();
    lab.provider.finish(&remote, &output);
    let ready = watch::channel(true).1;
    let mut settle = lab.start("a", Action::Batch(job), Bytes::new(), ready);
    assert!(
        timeout(MOMENT * 3, &mut settle).await.is_err(),
        "a result file didn't wait for memory"
    );
    held.pop();
    assert_eq!(timeout(LONG, settle).await.unwrap().unwrap().status, 200);
    assert_eq!(lab.pending(), 0);
    assert_eq!(content().await.status, 200);
}

/// Only a submission that may run without our knowledge is worth a line.
#[tokio::test(flavor = "multi_thread")]
async fn the_operator_hears_of_an_unconfirmed_submission() {
    let lab = lab("log");
    for (submit, status, told, pending) in [
        (Submit::Fine, 200, false, 1),
        (Submit::Unsent, 503, false, 1),
        (Submit::Unreadable, 404, false, 2),
        (Submit::Lost, 503, true, 3),
    ] {
        let file = lab.upload("a", rows(1, 9)).await;
        *lab.provider.submit.lock().unwrap() = submit;
        let reply = lab.submit(&file).await;
        let lines = lab.lines();
        assert_eq!((reply.status, lab.pending()), (status, pending), "{lines:?}");
        let found = lines.iter().any(|l| l.contains("was not confirmed (status 503)"));
        assert_eq!((found, lines.is_empty()), (told, !told), "{lines:?}");
    }
}

/// It opens every envelope in the database, so it must never open the routes.
#[tokio::test(flavor = "multi_thread")]
async fn the_storage_key_is_nobodys_client_key() {
    let lab = lab("storage");
    let list = || Request { action: Action::ListFiles, query: None, headers: Vec::new() };
    for (key, status) in [("key-a", 200), (STORAGE_KEY, 404)] {
        let mut body = Arrives(Bytes::new(), watch::channel(true).1);
        assert_eq!(lab.batches.serve(list(), &caller("a", key), &mut body).await.status, status);
    }
}
