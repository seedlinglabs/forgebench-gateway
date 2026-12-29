//! A submission that the provider turns away because it is too busy: the money and the minute's
//! tokens go back, the operator gets a line, and the file can be submitted again.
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
use std::sync::{Arc, Mutex};
use std::time::Duration;

const STORAGE_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const CHAT: &str = "/v1/chat/completions";

/// Keeps one input file. `answer` says what a submission gets: success, or this status and
/// whether the provider client calls it a refusal of a busy provider.
struct Provider {
    file: Mutex<Bytes>,
    answer: Mutex<Option<(u16, bool)>>,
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
    fn reply(&self, method: Method, path: &str, body: &Bytes) -> Bytes {
        let find = |text: &[u8], from: usize| {
            from + body[from..].windows(text.len()).position(|w| w == text).unwrap()
        };
        if (method, path) == (Method::Post, "/v1/files") {
            let start = find(b"application/jsonl\r\n\r\n", 0) + 21;
            *self.file.lock().unwrap() = body.slice(start..find(b"\r\n--", start));
        }
        let file = self.file.lock().unwrap().clone();
        match path {
            "/v1/files/file-R1/content" => file,
            "/v1/batches" => {
                let mut job = JsonText::client(body.clone()).unwrap().value();
                for (name, value) in [("id", "batch_R1"), ("object", "batch"), ("status", "validating")] {
                    job.set(name, value.into());
                }
                job.set("created_at", 1_700_000_000u64.into());
                py_dumps(&job, PyStyle::Compact).unwrap().into()
            }
            _ => format!(
                r#"{{"id":"file-R1","object":"file","purpose":"batch","bytes":{},"created_at":1700000000,"status":"processed"}}"#,
                file.len()
            )
            .into(),
        }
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
        let path = out.url.strip_prefix("https://api.openai.com").unwrap();
        cx.mark_sent();
        let refusal = *self.answer.lock().unwrap();
        let reply = if let Some((status, busy)) = refusal.filter(|_| path == "/v1/batches") {
            cx.note_reply(&[("x-request-id".into(), "req-9".into())], []);
            if busy {
                cx.mark_busy();
            }
            Err(GatewayError::provider(status, "no"))
        } else {
            let body = self.reply(method, path, &out.body.to_bytes());
            let headers = vec![("content-length".to_owned(), body.len().to_string())];
            let head = ReplyHead { status: 200, headers };
            Ok(ProviderReply { head, body: Box::new(Whole(Some(body))) })
        };
        Box::pin(std::future::ready(reply))
    }
}

/// Writes down what happens to a minute.
#[derive(Default)]
struct Minutes(Mutex<Vec<String>>);
impl Minutes {
    fn note(&self, step: String) -> BoxFuture<'_, Result<(), StoreError>> {
        self.0.lock().unwrap().push(step);
        Box::pin(std::future::ready(Ok(())))
    }
}
impl MinuteStore for Minutes {
    fn hold<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        // Uploads count as requests without tokens, and aren't of interest here.
        let receipt = Some(MinuteReceipt(if tokens > 0 { "job" } else { "other" }.into()));
        Box::pin(std::future::ready(Ok(MinuteAnswer::Held { receipt, windows: Vec::new() })))
    }
    fn commit<'a>(&'a self, m: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.note(format!("commit {}", m.0))
    }
    fn release<'a>(&'a self, m: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.note(format!("release {}", m.0))
    }
    fn settle<'a>(
        &'a self,
        m: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        self.note(format!("settle {} {actual}", m.0))
    }
}

struct Whole_(Bytes);
impl ReadBody for Whole_ {
    fn read_body(&mut self, _: u64) -> BoxFuture<'_, Result<Bytes, u16>> {
        Box::pin(std::future::ready(Ok(self.0.clone())))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_provider_costs_nothing_and_leaves_a_line() {
    let root = std::env::temp_dir().join(format!("gw-batch-busy-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, PermissionsExt::from_mode(0o700)).unwrap();
    let (keys, spend) = (root.join("keys.db"), root.join("spend.db"));
    let access = ClientAccess {
        client_id: "a".into(),
        models: ["chat".to_owned()].into(),
        operations: None,
        expires_at: None,
    };
    KeyRegistry::open(&keys, true).unwrap().register("key-a", &access).unwrap();
    let ledger = provision_budget_db(&spend).unwrap();
    let provider = Arc::new(Provider { file: Mutex::default(), answer: Mutex::default() });
    let (minutes, log) = (Arc::new(Minutes::default()), Arc::new(Mutex::new(Vec::new())));
    let limit = Some(Units(1 << 60));
    let caps: Arc<[Cap]> =
        Arc::new([Cap { scope: "client:a".into(), daily: limit, monthly: limit }]);
    let lines = log.clone();
    let settings = Settings {
        routes: vec![RouteSettings {
            alias: "chat".into(),
            target: Target {
                family: Family("openai"),
                model: "gpt-4.1-mini".into(),
                key: Secret::new("sk-provider-key"),
                destination: Destination::Fixed,
                timeout: Duration::from_secs(20),
                replicas: Vec::new(),
            },
            endpoint: Endpoint::Chat,
            rates: Rates::new(Units(2), Units(7)).unwrap(),
            strict: false,
        }],
        limits: Limits { max_file_bytes: 1 << 20, max_lines: 10 },
        poll_seconds: 0,
        caps: [("a".to_owned(), caps)].into(),
        teams: HashMap::new(),
        allowed: Arc::new(|_, _, _| true),
        storage_key: Secret::new(STORAGE_KEY),
        log: Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
    };
    let stores = Stores {
        store: Arc::new(BatchStore::open(&spend, &ledger, STORAGE_KEY).unwrap()),
        keys: Arc::new(SqliteKeys::open(&keys, false).unwrap()),
        budget: Arc::new(SqliteBudget::new(&spend, &ledger).unwrap()),
        minutes: Some(minutes.clone()),
        http: provider.clone(),
    };
    let batches = Batches::new(settings, stores).unwrap();
    let ask = async |action, kind: &'static str, body: String| -> Reply {
        let caller = Caller {
            client: Some("a".into()),
            team: None,
            models: Arc::new(["chat".to_owned()].into()),
            operations: None,
            expires_at: None,
            digest: digest("key-a"),
        };
        let headers = vec![("content-type".to_owned(), Bytes::from(kind))];
        let request = Request { action, query: None, headers };
        batches.serve(request, &caller, &mut Whole_(body.into())).await
    };
    let row = format!(
        r#"{{"custom_id":"1","method":"POST","url":"{CHAT}","body":{{"model":"chat","messages":[{{"role":"user","content":"x"}}],"max_tokens":9}}}}"#
    );
    let form = format!(
        "--B\r\ncontent-disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--B\r\ncontent-disposition: form-data; name=\"file\"; filename=\"in.jsonl\"\r\n\r\n{row}\n\r\n--B--\r\n"
    );
    let file = ask(Action::Upload, "multipart/form-data; boundary=B", form).await;
    assert_eq!(file.status, 200, "{:?}", file.body);
    let file = JsonText::client(file.body.clone()).unwrap().value();
    let file = file.get("id").and_then(Value::as_str).unwrap();
    let submission =
        format!(r#"{{"input_file_id":"{file}","endpoint":"{CHAT}","completion_window":"24h"}}"#);
    let pending = || -> u32 {
        let db = rusqlite::Connection::open(&spend).unwrap();
        let sql = "SELECT COUNT(DISTINCT attempt) FROM budget_attempts WHERE actual IS NULL";
        db.query_row(sql, [], |row| row.get(0)).unwrap()
    };

    minutes.0.lock().unwrap().clear();
    *provider.answer.lock().unwrap() = Some((429, true));
    assert_eq!(ask(Action::Create, "application/json", submission.clone()).await.status, 502);
    let told = std::mem::take(&mut *log.lock().unwrap());
    assert_eq!((pending(), told.len()), (0, 1), "{told:?}");
    assert!(told[0].contains("too busy. Status 429, its request req-9"), "{told:?}");
    let steps = std::mem::take(&mut *minutes.0.lock().unwrap());
    let job: Vec<_> = steps.iter().filter(|step| step.contains("job")).collect();
    assert_eq!(job, ["commit job", "settle job 0"]);

    // The same file again. Any other refusal keeps the money.
    *provider.answer.lock().unwrap() = Some((500, false));
    assert_ne!(ask(Action::Create, "application/json", submission.clone()).await.status, 200);
    assert_eq!(pending(), 1);
    let steps = std::mem::take(&mut *minutes.0.lock().unwrap());
    assert!(!steps.iter().any(|step| step.starts_with("settle job")), "{steps:?}");
    drop(batches);
    let _ = std::fs::remove_dir_all(&root);
}
