//! The adapters for stored responses and batches, with the real services, their real databases
//! and the real client. Only the provider is local: the client reaches `api.openai.com` through
//! a CONNECT proxy that ends the TLS itself and can cut the connection after any byte.
//!
//! After every cut the database must agree with what the provider can have seen: money and
//! claims return only if no byte of that request was accepted.

#[path = "../../gw-http-client/tests/common/mod.rs"]
mod common;
#[allow(dead_code)]
#[path = "../src/managed_http.rs"]
mod managed_http;

use bytes::Bytes;
use common::cut::{Cut, End, NEVER, no_resumption, relay, request_starts};
use common::{Ca, client_with, read_request};
use gw_batches::{
    Action, BatchStore, Batches, Endpoint, Http, Limits, Rates, ReadBody, Request, RouteSettings,
    Settings, Stores,
};
use gw_http_client::Proxies;
use gw_policy_config::{AccessPolicy, StoredConfig, StoredRoute};
use gw_store_sqlite::{
    ClientAccess, KeyRegistry, SqliteBudget, SqliteKeys, digest, provision_budget_db,
};
use gw_stored_responses::{Parts, StoredClient, StoredResponses, Verb, parse_body};
use gw_types::*;
use managed_http::ManagedHttp;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::ServerConfig;

const PROVIDER_KEY: &str = "provider-key-1234567890";
const FERNET: &str = "bGVkZ2VyLWtleS1mb3ItdGVzdHMtb25seS0wMTIzNDU=";
const ANSWER: &str = "The private answer.";

// --- the provider --------------------------------------------------------------------------------

#[derive(Default)]
struct Provider {
    /// `METHOD path` of every request that arrived whole.
    seen: Vec<String>,
    files: HashMap<String, Vec<u8>>,
    jobs: HashMap<String, Value>,
    count: usize,
}

fn json(text: &str) -> Value {
    JsonText::client(Bytes::copy_from_slice(text.as_bytes())).unwrap().value()
}
fn dump(value: &Value) -> Vec<u8> {
    py_dumps(value, PyStyle::Compact).unwrap().into_bytes()
}

impl Provider {
    fn answer(&mut self, head: &str, body: &[u8]) -> (u16, Vec<u8>) {
        assert!(head.contains(&format!("\r\nauthorization: Bearer {PROVIDER_KEY}\r\n")), "{head}");
        assert!(head.contains("\r\nhost: api.openai.com\r\n"), "{head}");
        let line = head.split(" HTTP/1.1").next().unwrap().to_owned();
        self.seen.push(line.clone());
        let (method, path) = line.split_once(' ').unwrap();
        let parts: Vec<&str> = path.strip_prefix("/v1/").unwrap().split('/').collect();
        self.count += 1;
        let file = |id: &str, size: usize| {
            format!(
                r#"{{"id":"{id}","object":"file","purpose":"batch","status":"processed","bytes":{size},"created_at":1700000001}}"#
            )
            .into_bytes()
        };
        match (method, &parts[..]) {
            ("POST", ["responses"]) => (200, response().into_bytes()),
            ("GET", ["responses", "resp_up"]) => (200, response().into_bytes()),
            ("DELETE", ["responses", "resp_up"]) => {
                (200, br#"{"id":"resp_up","object":"response.deleted","deleted":true}"#.to_vec())
            }
            ("POST", ["files"]) => {
                let boundary =
                    head.split("boundary=").nth(1).unwrap().split("\r\n").next().unwrap();
                let start = body.windows(4).rposition(|w| w == b"\r\n\r\n").unwrap() + 4;
                let end = body.len() - boundary.len() - 8;
                assert_eq!(&body[end..], format!("\r\n--{boundary}--\r\n").as_bytes());
                let id = format!("file-R{}", self.count);
                self.files.insert(id.clone(), body[start..end].to_vec());
                (200, file(&id, end - start))
            }
            ("GET", ["files", id]) => (200, file(id, self.files[*id].len())),
            ("GET", ["files", id, "content"]) => (200, self.files[*id].clone()),
            ("DELETE", ["files", id]) => {
                self.files.remove(*id);
                (200, format!(r#"{{"id":"{id}","object":"file","deleted":true}}"#).into_bytes())
            }
            ("POST", ["batches"]) => {
                let id = format!("batch_R{}", self.count);
                let mut job = json(std::str::from_utf8(body).unwrap());
                for (name, value) in [
                    ("id", Value::from(&*id)),
                    ("object", "batch".into()),
                    ("status", "validating".into()),
                    ("created_at", 1_700_000_002_u64.into()),
                    ("expires_at", 1_700_086_400_u64.into()),
                    ("request_counts", json(r#"{"total":0,"completed":0,"failed":0}"#)),
                ] {
                    job.set(name, value);
                }
                self.jobs.insert(id, job.clone());
                (200, dump(&job))
            }
            (_, ["batches", id, rest @ ..]) => {
                let job = self.jobs.get_mut(*id).unwrap();
                if rest == ["cancel"] {
                    job.set("status", "cancelling".into());
                    job.set("cancelling_at", 1_700_000_003_u64.into());
                }
                (200, dump(job))
            }
            _ => (404, br#"{"error":{"message":"none"}}"#.to_vec()),
        }
    }
}

fn response() -> String {
    format!(
        r#"{{"id":"resp_up","object":"response","created_at":1,"status":"completed","model":"gpt-4.1-mini","store":true,"output":[{{"type":"message","id":"msg_1","status":"completed","role":"assistant","content":[{{"type":"output_text","text":"{ANSWER}","annotations":[]}}]}}],"usage":{{"input_tokens":10,"input_tokens_details":{{"cached_tokens":4}},"output_tokens":5,"output_tokens_details":{{"reasoning_tokens":0}},"total_tokens":15}}}}"#
    )
}
/// 6 * 2 + 4 * 1 + 5 * 10
const CHARGE: &str = "66";

// --- the way to it -------------------------------------------------------------------------------

type Relayed = (Vec<u8>, usize);

/// For stored responses, and for batches.
type Pair = (Arc<ManagedHttp>, Arc<ManagedHttp>);

/// The proxy in front of the provider.
struct Front {
    ca: String,
    port: u16,
    provider: Arc<Mutex<Provider>>,
    /// For the next connection.
    cut: Arc<Mutex<Option<Cut>>>,
    ended: mpsc::UnboundedReceiver<Relayed>,
    opened: Arc<AtomicUsize>,
    closed: usize,
}

impl Front {
    async fn start() -> Self {
        let ca = Ca::new("managed");
        let tls = no_resumption(ca.server(&["api.openai.com"]));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (provider, cut) =
            (Arc::<Mutex<Provider>>::default(), Arc::<Mutex<Option<Cut>>>::default());
        let (tell, ended) = mpsc::unbounded_channel();
        let opened = Arc::new(AtomicUsize::new(0));
        let (all, next, count) = (provider.clone(), cut.clone(), opened.clone());
        tokio::spawn(async move {
            loop {
                let (mut tcp, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                tcp.set_nodelay(true).unwrap();
                let whole = Cut { up: NEVER, down: NEVER, end: End::Fin };
                let cut = next.lock().unwrap().take().unwrap_or(whole);
                let (tls, all, tell) = (tls.clone(), all.clone(), tell.clone());
                tokio::spawn(async move {
                    let (head, _) = read_request(&mut tcp).await.unwrap();
                    assert!(head.starts_with("CONNECT api.openai.com:443 HTTP/1.1\r\n"), "{head}");
                    assert!(!head.contains(PROVIDER_KEY));
                    tcp.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
                    let (near, far) = tokio::io::duplex(1 << 16);
                    let server = tokio::spawn(serve(far, tls, all));
                    let relayed = relay(tcp, near, cut).await;
                    server.abort();
                    let _ = tell.send(relayed);
                });
            }
        });
        Self { ca: ca.pem, port, provider, cut, ended, opened, closed: 0 }
    }

    /// A new client, so that it has no connection yet.
    fn http(&self) -> Pair {
        let vars = [("HTTPS_PROXY".to_owned(), format!("http://127.0.0.1:{}", self.port))];
        let client =
            client_with(&self.ca, |options| options.proxies = Proxies::from_env(vars).unwrap());
        let client = Arc::new(client);
        // The provider is behind a proxy here, so stored responses have to use it too.
        (Arc::new(ManagedHttp::batches(client.clone())), Arc::new(ManagedHttp::batches(client)))
    }

    fn seen(&self) -> Vec<String> {
        std::mem::take(&mut self.provider.lock().unwrap().seen)
    }
}

async fn serve(
    raw: tokio::io::DuplexStream,
    tls: Arc<ServerConfig>,
    provider: Arc<Mutex<Provider>>,
) {
    let Ok(mut stream) = TlsAcceptor::from(tls).accept(raw).await else { return };
    while let Some((head, body)) = read_request(&mut stream).await {
        let (status, body) = provider.lock().unwrap().answer(&head, &body);
        let head = format!("HTTP/1.1 {status} X\r\ncontent-length: {}\r\n\r\n", body.len());
        let reply = [head.as_bytes(), &body].concat();
        if stream.write_all(&reply).await.is_err() || stream.flush().await.is_err() {
            return;
        }
    }
}

/// The client of the moment behind both services.
struct Swap(Mutex<Pair>);
impl StoredClient for Swap {
    fn send<'a>(
        &'a self,
        verb: Verb,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let http = self.0.lock().unwrap().0.clone();
        Box::pin(async move { StoredClient::send(&*http, verb, out, target, cx).await })
    }
}
impl Http for Swap {
    fn send<'a>(
        &'a self,
        method: gw_batches::Method,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let http = self.0.lock().unwrap().1.clone();
        Box::pin(async move { Http::send(&*http, method, out, target, cx).await })
    }
}

// --- the services --------------------------------------------------------------------------------

struct Temp(PathBuf);
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Lab {
    temp: Temp,
    front: Front,
    swap: Arc<Swap>,
    caller: Caller,
    stored: StoredResponses,
    batches: Batches,
}

/// What a connection that was cut has shown.
struct Seen {
    /// Requests of which at least one byte was accepted.
    began: usize,
    /// Those that arrived whole.
    whole: Vec<String>,
    /// Where each request began, and how much went each way.
    starts: Vec<usize>,
    up: usize,
    down: usize,
}

impl Lab {
    async fn new(name: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        // In memory: thousands of cases, and what is tested isn't the disk.
        let root = PathBuf::from(if cfg!(target_os = "linux") { "/dev/shm" } else { "/tmp" });
        let temp = Temp(root.join(format!("p04-{name}-{}", std::process::id())));
        std::fs::DirBuilder::new().mode(0o700).create(&temp.0).unwrap();
        let (ledger, keys) = (temp.0.join("spend.db"), temp.0.join("keys.db"));
        let id = provision_budget_db(&ledger).unwrap();
        let access = ClientAccess {
            client_id: "client".into(),
            models: ["mini".to_owned()].into(),
            operations: None,
            expires_at: None,
        };
        KeyRegistry::open(&keys, true).unwrap().register("alice", &access).unwrap();
        let keys = Arc::new(SqliteKeys::open(&keys, false).unwrap());
        let caller = keys.lookup(&digest("alice")).await.unwrap().unwrap();
        let budget = Arc::new(SqliteBudget::new(&ledger, &id).unwrap());
        let plenty = Some(Units(1 << 50));
        let cap = Cap { scope: "client:client".into(), daily: plenty, monthly: plenty };
        let caps: HashMap<String, Arc<[Cap]>> = [("client".to_owned(), vec![cap].into())].into();
        let target = Target {
            family: Family("openai"),
            model: "gpt-4.1-mini".into(),
            key: Secret::new(PROVIDER_KEY),
            destination: Destination::Fixed,
            timeout: Duration::from_secs(20),
            replicas: vec![],
        };
        let front = Front::start().await;
        let swap = Arc::new(Swap(Mutex::new(front.http())));
        let route = StoredRoute {
            model: target.model.clone(),
            input: Units(2),
            cached_input: Units(1),
            output: Units(10),
            snapshots: vec![],
            retain_text: true,
        };
        let parts = Parts {
            config: StoredConfig {
                key: Secret::new(FERNET),
                routes: [("mini".to_owned(), route)].into(),
            },
            targets: [("mini".to_owned(), target.clone())].into(),
            budget: budget.clone(),
            caps: caps.clone(),
            membership: BTreeMap::new(),
            keys: keys.clone(),
            access: Arc::new(AccessPolicy::default()),
            tool_aliases: Default::default(),
            minutes: None,
            slots: None,
            client: swap.clone(),
            log: Arc::new(|_| ()),
        };
        let stored = StoredResponses::open(&ledger, &id, parts).unwrap();
        let settings = Settings {
            routes: vec![RouteSettings {
                alias: "mini".into(),
                target,
                endpoint: Endpoint::Chat,
                rates: Rates::new(Units(2), Units(7)).unwrap(),
                strict: false,
            }],
            limits: Limits { max_file_bytes: 20_000, max_lines: 6 },
            poll_seconds: 0,
            caps,
            teams: HashMap::new(),
            allowed: Arc::new(|_, _, _| true),
            storage_key: Secret::new(FERNET),
            log: Arc::new(|_| ()),
        };
        let stores = Stores {
            store: Arc::new(BatchStore::open(&ledger, &id, FERNET).unwrap()),
            keys,
            budget,
            minutes: None,
            http: swap.clone(),
        };
        let batches = Batches::new(settings, stores).unwrap();
        Self { temp, front, swap, caller, stored, batches }
    }

    /// Do `work` on a new connection that ends as `cut` says.
    async fn during<T>(&mut self, cut: Cut, work: impl AsyncFnOnce(&Self) -> T) -> (T, Seen) {
        self.reset().await;
        self.front.seen();
        *self.front.cut.lock().unwrap() = Some(cut);
        let result = work(self).await;
        // A kept connection that was cut between two requests is replaced for the second.
        let all = self.reset().await;
        let starts: Vec<usize> = all.iter().flat_map(|(bytes, _)| request_starts(bytes)).collect();
        let (up, down) = (all[0].0.len(), all[0].1);
        let whole = self.front.seen();
        assert!(whole.len() <= starts.len(), "{whole:?} {starts:?}");
        (result, Seen { began: starts.len(), whole, starts, up, down })
    }

    /// Close every connection and wait until the relay has seen it. Returns what each carried.
    async fn reset(&mut self) -> Vec<Relayed> {
        let used = std::mem::replace(&mut *self.swap.0.lock().unwrap(), self.front.http());
        drop(used);
        let mut all = vec![];
        while self.front.closed < self.front.opened.load(Ordering::SeqCst) {
            all.extend(self.front.ended.recv().await);
            self.front.closed += 1;
        }
        all
    }

    async fn stored(&self, method: &str, handle: &str) -> (u16, Bytes) {
        const BODY: &str =
            r#"{"model":"mini","input":"A question?","store":true,"max_output_tokens":50}"#;
        let body = Bytes::from_static(if method == "POST" { BODY.as_bytes() } else { b"" });
        let request = HttpRequest {
            method: method.into(),
            path: String::new(),
            query: None,
            headers: vec![("authorization".into(), "Bearer alice".into())],
            body: body.clone(),
            peer: ([127, 0, 0, 1], 1).into(),
        };
        let caller = self.caller.clone();
        let reply = if method == "POST" {
            self.stored.create(request, caller, parse_body(&body).unwrap()).await
        } else {
            self.stored.resource(request, caller, handle.into()).await
        };
        (reply.status, reply.body)
    }

    async fn batch(&self, action: Action, mime: &str, body: String) -> (u16, Bytes) {
        struct Whole(Bytes);
        impl ReadBody for Whole {
            fn read_body(&mut self, _: u64) -> BoxFuture<'_, Result<Bytes, u16>> {
                Box::pin(std::future::ready(Ok(self.0.clone())))
            }
        }
        let headers = vec![("content-type".into(), Bytes::copy_from_slice(mime.as_bytes()))];
        let request = Request { action, query: None, headers };
        let reply = self.batches.serve(request, &self.caller, &mut Whole(body.into())).await;
        (reply.status, reply.body)
    }

    async fn upload(&self) -> (u16, Bytes) {
        let body = format!(
            "--b\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nbatch\r\n--b\r\n\
             Content-Disposition: form-data; name=\"file\"; filename=\"x\"\r\n\r\n{LINE}\r\n--b--\r\n"
        );
        self.batch(Action::Upload, "multipart/form-data; boundary=b", body).await
    }

    async fn submit(&self, file: &str) -> (u16, Bytes) {
        let body = format!(
            r#"{{"input_file_id":"{file}","endpoint":"/v1/chat/completions","completion_window":"24h"}}"#
        );
        self.batch(Action::Create, "application/json", body).await
    }

    /// The first column of the newest row, as text.
    fn newest(&self, what: &str, table: &str, key: &str) -> Option<String> {
        let db = rusqlite::Connection::open(self.temp.0.join("spend.db")).unwrap();
        let sql = format!("SELECT {what} FROM {table} ORDER BY {key} DESC LIMIT 1");
        db.query_row(&sql, [], |row| row.get(0)).unwrap_or(None)
    }

    fn count(&self, table: &str) -> usize {
        let db = rusqlite::Connection::open(self.temp.0.join("spend.db")).unwrap();
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0)).unwrap()
    }
}

const LINE: &str = r#"{"custom_id":"a","method":"POST","url":"/v1/chat/completions","body":{"model":"mini","messages":[{"role":"user","content":"hi"}],"max_tokens":5}}"#;

fn id(answer: &(u16, Bytes)) -> String {
    assert_eq!(answer.0, 200, "{answer:?}");
    let text = std::str::from_utf8(&answer.1).unwrap();
    json(text).get("id").and_then(Value::as_str).unwrap().to_owned()
}

/// Every byte from just before the first request, in both directions and with both ends, and
/// some of the handshake, which `faults.rs` covers.
fn cuts(whole: &Seen, handshake: usize) -> Vec<Cut> {
    let mut all = vec![];
    for (from, to, up) in [(whole.starts[0], whole.up, true), (handshake, whole.down, false)] {
        let from = from.saturating_sub(8);
        for at in (0..from).step_by(211).chain(from..to + 8) {
            for end in [End::Fin, End::Rst] {
                let (up, down) = if up { (at, NEVER) } else { (NEVER, at) };
                all.push(Cut { up, down, end });
            }
        }
    }
    all
}

const WHOLE: Cut = Cut { up: NEVER, down: NEVER, end: End::Fin };

/// How the cases of one test ended.
#[derive(Default, Debug)]
struct Tally {
    complete: usize,
    returned: usize,
    uncertain: usize,
}

#[tokio::test(flavor = "multi_thread")]
async fn stored_responses() {
    let mut lab = Lab::new("stored").await;
    // Twice, because the first handshake is longer.
    let mut handle = String::new();
    let mut whole = None;
    for _ in 0..2 {
        let (answer, seen) = lab.during(WHOLE, async |l| l.stored("POST", "").await).await;
        handle = id(&answer);
        whole = Some(seen);
    }
    let whole = whole.unwrap();
    assert_eq!(whole.whole, ["POST /v1/responses"]);
    let before = Cut { up: whole.starts[0], ..WHOLE };
    let (_, seen) = lab.during(before, async |l| l.stored("POST", "").await).await;
    let handshake = seen.down;

    let mut tally = Tally::default();
    for cut in cuts(&whole, handshake) {
        let (answer, seen) = lab.during(cut, async |l| l.stored("POST", "").await).await;
        let what = format!("{cut:?} {answer:?} {:?}", seen.whole);
        let charged = lab.newest("actual", "budget_attempts", "rowid");
        let state = lab.newest(
            "(SELECT state FROM response_objects o WHERE o.attempt = a.attempt)",
            "budget_attempts a",
            "a.rowid",
        );
        match (answer.0, charged.as_deref(), state.as_deref()) {
            (200, Some(CHARGE), Some("active")) => {
                assert_eq!(seen.whole.len(), 1, "{what}");
                tally.complete += 1;
            }
            (500.., Some("0"), None) => {
                assert_eq!(seen.began, 0, "MONEY RETURNED: {what}");
                tally.returned += 1;
            }
            (500.., None, Some("dispatched")) => tally.uncertain += 1,
            other => panic!("{other:?}: {what}"),
        }
    }
    println!("create: {tally:?}");
    assert!(tally.complete > 0 && tally.returned > 20 && tally.uncertain > 1000);

    // A read shows the whole answer or none, and never costs anything.
    let rows = lab.count("budget_attempts");
    for method in ["GET", "DELETE"] {
        let ((answer, whole), mut tally) = {
            let name = handle.clone();
            (lab.during(WHOLE, async |l| l.stored(method, &name).await).await, Tally::default())
        };
        assert_eq!(answer.0, 200, "{method}: {answer:?}");
        assert_eq!(whole.whole, [format!("{method} /v1/responses/resp_up")]);
        for cut in cuts(&whole, handshake) {
            if method == "DELETE" {
                handle = id(&lab.stored("POST", "").await);
            }
            let name = handle.clone();
            let (answer, seen) = lab.during(cut, async |l| l.stored(method, &name).await).await;
            let what = format!("{method} {cut:?} {answer:?} {:?}", seen.whole);
            if answer.0 == 200 {
                assert_eq!(seen.whole.len(), 1, "{what}");
                let expected = if method == "GET" { ANSWER } else { "\"deleted\":true" };
                let text = String::from_utf8_lossy(&answer.1).replace("\": ", "\":");
                assert!(text.contains(expected), "{what}");
                tally.complete += 1;
            } else {
                assert!(answer.0 >= 500, "{what}");
                tally.uncertain += 1;
            }
            if method == "DELETE" {
                // The record went first, and no second request can name the response again.
                assert_eq!(lab.stored("GET", &handle).await.0, 404, "{what}");
            }
        }
        println!("{method}: {tally:?}");
        assert!(tally.complete > 0 && tally.uncertain > 100);
        if method == "GET" {
            assert_eq!(lab.count("budget_attempts"), rows);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn batches() {
    let mut lab = Lab::new("batches").await;
    for _ in 0..2 {
        lab.during(WHOLE, async |l| l.upload().await).await;
    }
    let (answer, whole) = lab.during(WHOLE, async |l| l.upload().await).await;
    let file = id(&answer);
    assert_eq!(whole.whole, ["POST /v1/files"]);
    let before = Cut { up: whole.starts[0], ..WHOLE };
    let handshake = lab.during(before, async |l| l.upload().await).await.1.down;

    // Uploads: a file is listed only if its confirmation arrived.
    let mut tally = Tally::default();
    for cut in cuts(&whole, handshake) {
        let files = lab.count("batch_files");
        let (answer, seen) = lab.during(cut, async |l| l.upload().await).await;
        let made = lab.count("batch_files") - files;
        assert_eq!((answer.0 == 200, made), (made == 1, made), "{cut:?} {answer:?}");
        if made == 1 {
            assert_eq!(seen.whole.len(), 1, "{cut:?}");
            tally.complete += 1;
        } else {
            assert!(answer.0 >= 500, "{cut:?} {answer:?}");
            tally.uncertain += 1;
        }
    }
    println!("upload: {tally:?}");
    assert!(tally.complete > 0 && tally.uncertain > 100);

    // Downloads: every byte or an error.
    let name = file.clone();
    let get = async |l: &Lab| l.batch(Action::Content(name.clone()), "", String::new()).await;
    let (content, whole) = lab.during(WHOLE, &get).await;
    assert!(content.0 == 200 && content.1.starts_with(b"{\"custom_id\""), "{content:?}");
    let mut tally = Tally::default();
    for cut in cuts(&whole, handshake) {
        let (answer, _) = lab.during(cut, &get).await;
        if answer.0 == 200 {
            assert_eq!(answer.1, content.1);
            tally.complete += 1;
        } else {
            assert!(answer.0 >= 500, "{cut:?} {answer:?}");
            tally.uncertain += 1;
        }
    }
    println!("content: {tally:?}");
    assert!(tally.complete > 0 && tally.uncertain > 100);

    // Submissions: one connection carries the read of the input and then the one POST.
    let (answer, whole) = lab.during(WHOLE, async |l| l.submit(&file).await).await;
    let mut job = id(&answer);
    assert_eq!((whole.whole.len(), &*whole.whole[1]), (2, "POST /v1/batches"));
    let mut tally = Tally::default();
    for cut in cuts(&whole, handshake) {
        let file = id(&lab.upload().await);
        let jobs = lab.count("batch_jobs");
        let holds = lab.count("budget_attempts WHERE actual IS NULL");
        let (answer, seen) = lab.during(cut, async |l| l.submit(&file).await).await;
        let what = format!("{cut:?} {answer:?} {:?}", seen.whole);
        let held = lab.count("budget_attempts WHERE actual IS NULL") - holds;
        if lab.count("batch_jobs") == jobs {
            // Never dispatched, or taken back.
            assert!(seen.began < 2 && held == 0, "MONEY RETURNED: {what}");
            assert!(answer.0 >= 500, "{what}");
            tally.returned += 1;
            continue;
        }
        assert_eq!(held, 2, "for the day and the month: {what}");
        match lab.newest("phase", "batch_jobs", "ordinal").as_deref() {
            Some("live") => {
                job = id(&answer);
                tally.complete += 1;
            }
            Some("dispatched") => {
                assert!(answer.0 >= 500, "{what}");
                tally.uncertain += 1;
            }
            other => panic!("{other:?} {what}"),
        }
    }
    println!("submit: {tally:?}");
    assert!(tally.complete > 0 && tally.returned > 500 && tally.uncertain > 1000);

    // Cancels and deletions: a claim comes back only if nothing was sent, so the provider never
    // gets a second request.
    for delete in [false, true] {
        let action = |id: String| if delete { Action::Delete(id) } else { Action::Cancel(id) };
        let mut tally = Tally::default();
        let mut whole = None;
        let mut cases = vec![WHOLE];
        while let Some(cut) = cases.pop() {
            let name = if delete {
                id(&lab.upload().await)
            } else if whole.is_none() {
                std::mem::take(&mut job)
            } else {
                let file = id(&lab.upload().await);
                id(&lab.submit(&file).await)
            };
            let once = async |l: &Lab| l.batch(action(name.clone()), "", String::new()).await;
            let (answer, seen) = lab.during(cut, &once).await;
            let what = format!("delete {delete} {cut:?} {answer:?} {:?}", seen.whole);
            if whole.is_none() {
                assert_eq!((answer.0, seen.whole.len()), (200, 1), "{what}");
                cases = cuts(&seen, handshake);
                whole = Some(seen);
                continue;
            }
            if answer.0 == 200 {
                tally.complete += 1;
                continue;
            }
            assert!(answer.0 >= 500, "{what}");
            // Ask again, and see what reaches the provider now.
            let again = once(&lab).await;
            let writes = lab.front.seen().iter().filter(|line| !line.starts_with("GET")).count();
            if seen.began > 0 {
                assert_eq!(writes, 0, "SENT TWICE: {what} then {again:?}");
                tally.uncertain += 1;
            } else {
                // The cut can hide that the client had begun to write. Then the claim stays.
                assert_eq!(writes, usize::from(again.0 == 200), "{what} then {again:?}");
                tally.returned += writes;
            }
        }
        println!("delete {delete}: {tally:?}");
        assert!(tally.complete > 0 && tally.returned > 5 && tally.uncertain > 100);
    }
}
