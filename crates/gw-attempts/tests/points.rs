//! Every failure point, buffered and streaming, through both languages and both durable stores.
//! The ledger row, the request ID beside it and the client's fate have to be the same.
//!
//! The fourteen points, in the order a request passes them, and how the scenarios hit them:
//! 1 claim, 2 slot, 3 minute hold, 4 budget reservation, 5 minute commit: the store refuses, is
//! away, or loses its reply. 6 connect, 7 write, 8 head: the client fails, or the provider
//! answers with an error. 9 first chunk, 10 middle, 11 end of the body: cut, silent, broken,
//! and the client gone, before and after the usage report. 12 settlement: away, or its reply
//! lost. 13 answer: the client is gone. 14 release: covered by every one, since each scenario
//! has to give back its slot and claim.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use bytes::Bytes;
use gw_attempts::*;
use gw_store_local::{MinuteLimits as Windows, ReplayCapacity, SqliteMinutes, SqliteReplay};
use gw_store_sqlite::{SqliteBudget, prepare_budget_db};
use gw_store_valkey_money as money;
use gw_types::*;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{Act, Counted, Hooks, Last, Provider, Writer};

#[derive(Clone, Debug, Serialize)]
struct Scenario {
    name: String,
    /// `chat` at OpenAI or `messages` at Anthropic.
    route: &'static str,
    stream: bool,
    body: String,
    status: u16,
    headers: Vec<(String, String)>,
    chunks: Vec<String>,
    /// `clean`, `cut`, or `hang`: silence, and the client leaves.
    last: &'static str,
    fail: Option<&'static str>,
    trouble: Option<&'static str>,
    gone_first: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
struct Result_ {
    /// The same rows when the client had its answer, before the store recovered.
    before: Vec<(u64, Option<u64>, Option<String>)>,
    /// Held, charged, request ID.
    rows: Vec<(u64, Option<u64>, Option<String>)>,
    status: Option<u16>,
    whole: bool,
    sends: usize,
}

const CHAT: [&str; 5] = [
    r#"{"id":"c","object":"chat.completion.chunk","model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
    r#"{"id":"c","object":"chat.completion.chunk","model":"gpt-4o-mini","choices":[{"index":0,"delta":{"content":"Hi"}}]}"#,
    r#"{"id":"c","object":"chat.completion.chunk","model":"gpt-4o-mini","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
    r#"{"id":"c","object":"chat.completion.chunk","model":"gpt-4o-mini","choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#,
    "[DONE]",
];
const MESSAGES: [&str; 6] = [
    r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[],"usage":{"input_tokens":9,"output_tokens":1}}}"#,
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
    r#"{"type":"content_block_stop","index":0}"#,
    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
    r#"{"type":"message_stop"}"#,
];
const CHAT_REPLY: &str = r#"{"id":"c","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
const MESSAGES_REPLY: &str = r#"{"id":"m","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"Hi"}],"stop_reason":"end_turn","usage":{"input_tokens":9,"output_tokens":4}}"#;
/// A tool call although the request declared no tools.
const TOOL: &str = r#"{"id":"c","object":"chat.completion.chunk","model":"gpt-4o-mini","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"x","type":"function","function":{"name":"f","arguments":"{}"}}]}}]}"#;

fn event(data: &str) -> String {
    let kind = serde_json::from_str::<serde_json::Value>(data).ok();
    match kind.as_ref().and_then(|v| v["type"].as_str()) {
        Some(kind) => format!("event: {kind}\ndata: {data}\n\n"),
        None => format!("data: {data}\n\n"),
    }
}

fn scenarios() -> Vec<Scenario> {
    let mut all = Vec::new();
    for route in ["chat", "messages"] {
        for stream in [false, true] {
            let reply = if route == "chat" { CHAT_REPLY } else { MESSAGES_REPLY };
            let (id, value) = match route {
                "chat" => ("x-request-id", format!("req_{}", "0123456789abcdef".repeat(2))),
                _ => ("request-id", format!("req_01{}", "2".repeat(22))),
            };
            let mime = if stream { "text/event-stream" } else { "application/json" };
            let chunks: Vec<String> = match (stream, route) {
                (false, _) => {
                    let (a, b) = reply.split_at(40);
                    let (b, c) = b.split_at(b.len() - 30);
                    [a, b, c].map(str::to_owned).into()
                }
                (true, "chat") => CHAT.map(event).into(),
                (true, _) => MESSAGES.map(event).into(),
            };
            let base = Scenario {
                name: format!("{route}/{}", if stream { "stream" } else { "buffered" }),
                route,
                stream,
                body: format!(
                    r#"{{"model":"{route}","max_tokens":50,"stream":{stream},"messages":[{{"role":"user","content":"Say hello."}}]}}"#
                ),
                status: 200,
                headers: vec![("content-type".into(), mime.into()), (id.into(), value)],
                chunks,
                last: "clean",
                fail: None,
                trouble: None,
                gone_first: false,
            };
            let mut add = |name: String, change: &dyn Fn(&mut Scenario)| {
                let mut one = base.clone();
                one.name = format!("{}/{name}", one.name);
                change(&mut one);
                all.push(one);
            };
            add("fine".into(), &|_| {});
            for trouble in [
                "claim",
                "slot-full",
                "slot-down",
                "minute-hold",
                "reserve-down",
                "reserve-lost",
                "minute-commit",
                "minute-settle",
                "settle-down",
                "settle-lost",
                "settle-refused",
            ] {
                add(trouble.into(), &|s| s.trouble = Some(trouble));
                // The same trouble when the provider's answer leaves the usage unknown.
                add(format!("{trouble}+cut"), &|s| {
                    (s.trouble, s.last) = (Some(trouble), "cut");
                    s.chunks.truncate(2);
                });
            }
            add("settle-slow".into(), &|s| s.trouble = Some("settle-slow"));
            add("settle-slow+400".into(), &|s| {
                (s.trouble, s.status) = (Some("settle-slow"), 400);
                s.headers[0].1 = "application/json".into();
                s.chunks = vec![r#"{"error":{"message":"no"}}"#.into()];
            });
            add("settle-down+connect".into(), &|s| {
                (s.trouble, s.fail) = (Some("settle-down"), Some("connect"));
            });
            if stream {
                add("settle-down+gone".into(), &|s| {
                    (s.trouble, s.last) = (Some("settle-down"), "hang");
                    let last = s.chunks.len() - 1;
                    s.chunks.truncate(last);
                });
            }
            for fail in ["connect", "write", "read"] {
                add(fail.into(), &|s| s.fail = Some(fail));
            }
            for status in [400, 401, 429, 500, 529] {
                let error = r#"{"error":{"message":"no","type":"t"}}"#;
                let used = r#"{"error":{"message":"no","type":"t"},"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
                for (kind, body) in [("", error), ("+usage", used)] {
                    add(format!("{status}{kind}"), &|s| {
                        s.status = status;
                        s.headers[0].1 = "application/json".into();
                        s.chunks = vec![body.into()];
                    });
                }
            }
            for i in 0..=base.chunks.len() {
                for last in ["cut", "hang"] {
                    add(format!("{last}@{i}"), &|s| {
                        s.last = last;
                        s.chunks.truncate(i);
                    });
                }
                add(format!("early-end@{i}"), &|s| s.chunks.truncate(i));
                add(format!("no-id-cut@{i}"), &|s| {
                    s.last = "cut";
                    s.headers.truncate(1);
                    s.chunks.truncate(i);
                });
                if stream {
                    let broken = [
                        ("not-json", "data: {\"a\n\n"),
                        ("error", "data: {\"type\":\"error\",\"error\":{\"message\":\"no\"}}\n\n"),
                        ("bad-choices", "data: {\"choices\":7}\n\n"),
                        ("half", "data: {\"choi"),
                        ("again", &base.chunks[base.chunks.len() - 2]),
                    ];
                    for (kind, text) in broken {
                        add(format!("{kind}@{i}"), &|s| s.chunks.insert(i, text.into()));
                    }
                }
            }
            add("gone-first".into(), &|s| {
                s.gone_first = true;
                if stream {
                    s.chunks.truncate(2);
                    s.last = "hang";
                }
            });
            if route == "chat" && stream {
                // Rejected by the reply contract, although the provider reports final usage.
                add("contract".into(), &|s| s.chunks[1] = event(TOOL));
                add("contract-first".into(), &|s| s.chunks[0] = event(TOOL));
                add("contract-one-chunk".into(), &|s| {
                    s.chunks[1] = event(TOOL);
                    s.chunks = vec![s.chunks.concat()];
                });
                add("late-tool".into(), &|s| s.chunks[2] = event(TOOL));
            }
            if route == "chat" && !stream {
                add("contract".into(), &|s| {
                    let call = r#""content":null,"tool_calls":[{"id":"x","type":"function","function":{"name":"f","arguments":"{}"}}]"#;
                    s.chunks = vec![CHAT_REPLY.replace(r#""content":"Hi""#, call)];
                });
            }
            let usage: [(&str, &str, &str); 4] = [
                ("wrong-total", r#""total_tokens":18"#, r#""total_tokens":19"#),
                ("text-count", r#""completion_tokens":7"#, r#""completion_tokens":"7""#),
                ("huge", r#""output_tokens":4"#, r#""output_tokens":400000"#),
                ("negative", r#""output_tokens":4"#, r#""output_tokens":-4"#),
            ];
            for (kind, from, to) in usage {
                add(kind.into(), &|s| {
                    s.chunks = s
                        .chunks
                        .concat()
                        .split_inclusive("\n\n")
                        .map(|c| c.replace(from, to))
                        .collect();
                });
            }
        }
    }
    all
}

struct Troubled<T: ?Sized> {
    now: Arc<Mutex<Option<&'static str>>>,
    inner: Arc<T>,
}
impl<T: ?Sized> Troubled<T> {
    fn is(&self, name: &str) -> bool {
        *self.now.lock().unwrap() == Some(name)
    }
}
impl BudgetStore for Troubled<dyn BudgetStore> {
    fn new_attempt(&self) -> AttemptId {
        self.inner.new_attempt()
    }
    fn reserve<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
        Box::pin(async move {
            if self.is("reserve-down") {
                return Err(StoreError::Unavailable);
            }
            let fresh = self.inner.reserve(hold).await;
            if self.is("reserve-lost") { Err(StoreError::Unavailable) } else { fresh }
        })
    }
    fn settle<'a>(
        &'a self,
        hold: &'a Hold,
        actual: Units,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(async move {
            if self.is("settle-down") {
                return Err(StoreError::Unavailable);
            }
            if self.is("settle-refused") {
                return Err(StoreError::Conflict);
            }
            if self.is("settle-slow") {
                // Slower than any patience, however slow the machine is: it goes on after the
                // first look at the ledger.
                while self.is("settle-slow") {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
            let done = self.inner.settle(hold, actual).await;
            if self.is("settle-lost") { Err(StoreError::Unavailable) } else { done }
        })
    }
    fn note_request<'a>(
        &'a self,
        hold: &'a Hold,
        provider: &'a str,
        id: &'a str,
    ) -> BoxFuture<'a, ()> {
        self.inner.note_request(hold, provider, id)
    }
    fn balances<'a>(
        &'a self,
        caps: &'a [Cap],
    ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>> {
        self.inner.balances(caps)
    }
    fn close(&self, limit: Duration) -> BoxFuture<'_, ()> {
        self.inner.close(limit)
    }
    fn leave_pending<'a>(&'a self, hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        self.inner.leave_pending(hold)
    }
}
impl MinuteStore for Troubled<SqliteMinutes> {
    fn hold<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        if self.is("minute-hold") {
            return Box::pin(async { Err(StoreError::Unavailable) });
        }
        self.inner.hold(client, alias, tokens)
    }
    fn commit<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        if self.is("minute-commit") {
            return Box::pin(async { Err(StoreError::Unavailable) });
        }
        self.inner.commit(receipt)
    }
    fn release<'a>(&'a self, receipt: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.inner.release(receipt)
    }
    fn settle<'a>(
        &'a self,
        receipt: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        if self.is("minute-settle") {
            return Box::pin(async { Err(StoreError::Unavailable) });
        }
        self.inner.settle(receipt, actual)
    }
    fn charge<'a>(
        &'a self,
        client: &'a str,
        alias: &'a str,
        tokens: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        MinuteStore::charge(&*self.inner, client, alias, tokens)
    }
}
impl ReplayStore for Troubled<SqliteReplay> {
    fn claim<'a>(
        &'a self,
        scope: &'a str,
        key: &'a str,
        fingerprint: &'a str,
    ) -> BoxFuture<'a, Result<ClaimAnswer, StoreError>> {
        if self.is("claim") {
            return Box::pin(async { Err(StoreError::Unavailable) });
        }
        self.inner.claim(scope, key, fingerprint)
    }
    fn end(&self, claim: Claim, end: ClaimEnd) -> BoxFuture<'_, Result<(), StoreError>> {
        self.inner.end(claim, end)
    }
}
impl SlotStore for Troubled<Counted> {
    fn acquire<'a>(
        &'a self,
        client: &'a str,
    ) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>> {
        if self.is("slot-full") {
            return Box::pin(async { Ok(None) });
        }
        if self.is("slot-down") {
            return Box::pin(async { Err(StoreError::Unavailable) });
        }
        self.inner.acquire(client)
    }
    fn release(&self, ticket: SlotTicket) -> BoxFuture<'_, ()> {
        self.inner.release(ticket)
    }
}

/// Reads the durable rows behind the store's back.
enum Rows {
    Sqlite(PathBuf),
    Valkey(Arc<money::Client>, String),
}
type Row = (String, u64, Option<u64>, Option<String>);
impl Rows {
    async fn read(&self) -> Vec<Row> {
        match self {
            Self::Sqlite(path) => {
                let db = rusqlite::Connection::open(path).unwrap();
                let mut query = db
                    .prepare("SELECT attempt, max(estimate), max(actual) FROM budget_attempts GROUP BY attempt ORDER BY max(rowid)")
                    .unwrap();
                let text = |s: Option<String>| s.map(|s| s.parse().unwrap());
                let rows = query
                    .query_map([], |r| Ok((r.get(0)?, r.get::<_, String>(1)?, r.get(2)?)))
                    .unwrap();
                rows.map(|r| {
                    let (attempt, held, actual): (String, _, _) = r.unwrap();
                    let note = db
                        .query_row(
                            "SELECT provider || ':' || request_id FROM budget_requests WHERE attempt = ?",
                            [&attempt],
                            |r| r.get(0),
                        )
                        .ok();
                    (attempt, held.parse().unwrap(), text(actual), note)
                })
                .collect()
            }
            Self::Valkey(client, key) => {
                use money::{Reply, Transport};
                let command = format!("*2\r\n$7\r\nHGETALL\r\n${}\r\n{key}\r\n", key.len());
                let Reply::List(all) = client.send(command.as_bytes(), 1).await.unwrap() else {
                    panic!("no table");
                };
                let text = |r: &Reply| match r {
                    Reply::Text(t) => String::from_utf8(t.clone()).unwrap(),
                    other => panic!("{other:?}"),
                };
                let all: Vec<_> = all.chunks(2).map(|p| (text(&p[0]), text(&p[1]))).collect();
                let note = |id: &str| {
                    let name = format!("r:{id}");
                    all.iter().find(|(n, _)| *n == name).map(|(_, v)| v.clone())
                };
                let rows = all.iter().filter_map(|(name, value)| {
                    let attempt = name.strip_prefix("a:")?;
                    let mut parts = value.splitn(3, ':');
                    let actual = parts.next()?.parse().ok();
                    let held = parts.next()?.parse().ok()?;
                    Some((attempt.to_owned(), held, actual, note(name).or_else(|| note(attempt))))
                });
                rows.collect()
            }
        }
    }
}

struct Server(Child, String);
impl Server {
    fn start(directory: &Path) -> Self {
        let socket = directory.join("valkey.sock");
        let child = Command::new("valkey-server")
            .args(["--port", "0", "--save", "", "--appendonly", "no", "--unixsocket"])
            .arg(&socket)
            .current_dir(directory)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        // The file is there a moment before the server listens.
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            std::thread::sleep(Duration::from_millis(20));
        }
        Self(child, format!("unix://{}", socket.display()))
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn directory(name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path = std::env::temp_dir().join(format!("gw-attempts-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

fn python(store: &str, url: Option<&str>, all: &[Scenario]) -> Vec<Result_> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/points.py");
    let mut child = Command::new("python3")
        .arg(script)
        .arg(store)
        .args(url)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&serde_json::to_vec(all).unwrap()).unwrap();
    let done = child.wait_with_output().unwrap();
    assert!(done.status.success(), "the Python side failed");
    serde_json::from_slice(&done.stdout).unwrap()
}

async fn native(
    all: &[Scenario],
    store: Arc<dyn BudgetStore>,
    rows: Rows,
    root: &Path,
) -> Vec<Result_> {
    let now = Arc::new(Mutex::new(None));
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    let bounds = Bounds { rpm: Some(1_000_000), tpm: Some(1_000_000_000_000) };
    let windows =
        Windows { clients: Some([("a".to_owned(), bounds)].into()), ..Windows::default() };
    let report = Arc::new(|_: &str| {});
    let minutes =
        SqliteMinutes::open(&root.join("minutes.db"), &windows, clock.clone(), report.clone())
            .unwrap();
    let replay =
        SqliteReplay::new(&root.join("replay.db"), ReplayCapacity::default(), clock, report)
            .unwrap();
    let minutes = Arc::new(Troubled { now: now.clone(), inner: Arc::new(minutes) });
    let replay = Arc::new(Troubled { now: now.clone(), inner: Arc::new(replay) });
    let store: Arc<dyn BudgetStore> = Arc::new(Troubled { now: now.clone(), inner: store });
    let caps: Arc<[Cap]> = Arc::new([Cap {
        scope: "client:a".into(),
        daily: Some(Units(1_000_000_000_000)),
        monthly: Some(Units(10_000_000_000_000)),
    }]);
    let (mut known, mut results) = (HashSet::new(), Vec::new());
    for (number, scenario) in all.iter().enumerate() {
        let hooks = Hooks::default();
        let act = match scenario.fail {
            Some(fail) => Act::Fail(fail.into()),
            None => Act::Answer {
                status: scenario.status,
                headers: scenario.headers.clone(),
                chunks: scenario.chunks.iter().map(|c| Bytes::from(c.clone())).collect(),
                last: match scenario.last {
                    "clean" => Last::Clean,
                    "cut" => Last::Cut,
                    _ => Last::Hang,
                },
            },
        };
        let provider = Provider::new(vec![act], hooks.clone());
        let slots = Counted::new(hooks.clone());
        let mut parts = support::parts(&provider);
        parts.minutes = Some(minutes.clone());
        parts.replay = Some(replay.clone());
        parts.slots = Some(Arc::new(Troubled { now: now.clone(), inner: Arc::new(slots.clone()) }));
        parts.budget = Some(Budget {
            store: store.clone(),
            buffered: None,
            caps: [("a".to_owned(), caps.clone())].into(),
            price: support::prices(&[
                ("openai", "gpt-4o-mini"),
                ("anthropic", "claude-sonnet-4-5"),
            ]),
            unsettled: Unsettled::default(),
            early_notes: false,
        });
        let attempts = Attempts::new(support::settings(), parts);
        *now.lock().unwrap() = scenario.trouble;
        if scenario.gone_first {
            hooks.leave();
        }
        let chat = scenario.route == "chat";
        let mut target = if chat {
            support::target("openai", "gpt-4o-mini")
        } else {
            support::target("anthropic", "claude-sonnet-4-5")
        };
        // Only a buffered reply that never ends waits for this. Long enough for a slow machine.
        target.timeout = Duration::from_secs(2);
        let job = Job {
            caller: support::caller("a"),
            request: ApiRequest {
                op: if chat { Operation::Chat } else { Operation::Messages },
                alias: scenario.route.into(),
                stream: scenario.stream,
                text: JsonText::client(scenario.body.clone().into()).unwrap(),
                upload: None,
                headers: Vec::new(),
            },
            route: Route::Direct(Arc::new(target)),
            dialect: if chat { Dialect::OpenAi } else { Dialect::Anthropic },
            hints: ClientHints::default(),
            shape: Arc::new(Plain),
            idempotency: Some(Idempotency {
                key: format!("key-{number}"),
                fingerprint: "[]".into(),
                recheck: None,
            }),
            cache: None,
            full_input: None,
            headers: Vec::new(),
        };
        let mut writer = Writer::new(hooks);
        let got = writer.got.clone();
        attempts.serve(job, &mut writer).await;
        // What the ledger holds while the client already has its answer.
        let row = |(_, held, actual, note)| (held, actual, note);
        let fresh = |known: &HashSet<String>, all: Vec<Row>| {
            all.into_iter().filter(|row| !known.contains(&row.0)).collect::<Vec<_>>()
        };
        // A release goes on for as long as the store is away, and so does a settlement. Whatever
        // else still runs is only slow, and the ledger is read after it.
        let down = scenario.trouble == Some("reserve-down");
        let waits = matches!(scenario.trouble, Some("settle-down" | "settle-slow" | "settle-lost"));
        let most = || if waits { attempts.counts().late as usize } else { usize::from(down) };
        while attempts.running() > most() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let before = fresh(&known, rows.read().await).into_iter().map(row).collect();
        *now.lock().unwrap() = None;
        assert!(attempts.shutdown(Duration::ZERO, Attempts::DRAIN).await, "{}", scenario.name);
        support::settled(&attempts, &provider, Some(&slots)).await;
        let new: Vec<_> =
            rows.read().await.into_iter().filter(|row| known.insert(row.0.clone())).collect();
        let got = got.lock().unwrap();
        results.push(Result_ {
            before,
            rows: new.into_iter().map(|(_, held, actual, note)| (held, actual, note)).collect(),
            status: got.status,
            whole: got.whole,
            sends: provider.seen().len(),
        });
    }
    results
}

fn compare(all: &[Scenario], python: &[Result_], native: &[Result_]) {
    assert_eq!((all.len(), all.len()), (python.len(), native.len()));
    let (mut wrong, mut ruled) = (0, 0);
    for ((scenario, python), native) in all.iter().zip(python).zip(native) {
        let mut expected = python.clone();
        // On purpose: a connection that never opened costs nothing.
        // And so does an answer that the provider is too busy, without usage.
        let busy = matches!(scenario.status, 429 | 529)
            && scenario.fail.is_none()
            && !scenario.name.ends_with("+usage");
        if scenario.fail == Some("connect") || busy {
            assert_eq!((expected.rows.len(), expected.rows[0].1), (1, None), "{}", scenario.name);
            (expected.rows[0].1, expected.rows[0].2) = (Some(0), None);
            // The release itself waits if the store is away.
            let waits = scenario.trouble.is_some();
            expected.before = vec![(249, (!waits).then_some(0), None)];
            expected.before[0].0 = expected.rows[0].0;
            ruled += 1;
        }
        // A client that is gone before the send. Python sends all the same.
        if scenario.stream && scenario.gone_first {
            assert_eq!((native.sends, native.rows.len()), (0, 1), "{}", scenario.name);
            assert_eq!((expected.rows.len(), expected.rows[0].1), (1, None), "{}", scenario.name);
            expected.rows = vec![(expected.rows[0].0, Some(0), None)];
            (expected.before, expected.sends) = (expected.rows.clone(), 0);
            ruled += 1;
        }
        // A client that leaves a stream pays for what arrived. Python doesn't have this rule. The amounts are in `interrupted.rs`.
        if scenario.stream
            && scenario.last == "hang"
            && native.sends > 0
            && let ([python], [native]) = (&mut expected.rows[..], &native.rows[..])
            && python.1.is_none()
        {
            let broken = scenario.chunks.concat().contains("error");
            assert!(broken || native.1 > Some(0), "{}", scenario.name);
            assert!(native.1 < Some(138), "{}: {native:?}", scenario.name);
            if native.1.is_some() {
                (python.1, python.2) = (native.1, None);
                expected.before = vec![(native.0, native.1, None)];
                ruled += 1;
            }
        }
        // On purpose too: nothing was sent, so a reservation whose reply was lost holds nothing in
        // the end. Python leaves it. One that never arrived is made and ended by the release.
        if let Some(trouble @ ("reserve-down" | "reserve-lost")) = scenario.trouble {
            assert_eq!((native.sends, native.rows.len(), native.rows[0].1), (0, 1, Some(0)));
            assert!(expected.rows.iter().all(|row| row.1.is_none() && row.0 == native.rows[0].0));
            assert_eq!(expected.rows.len(), usize::from(trouble == "reserve-lost"));
            (expected.rows, expected.before) = (native.rows.clone(), native.before.clone());
            let ended = trouble == "reserve-lost";
            assert_eq!(native.before, if ended { native.rows.clone() } else { Vec::new() });
            ruled += 1;
        }
        let fine = |r: &Result_| r.whole && r.status == Some(200);
        let same = expected.rows == native.rows
            && expected.before == native.before
            && expected.sends == native.sends
            && fine(&expected) == fine(native);
        if !same {
            wrong += 1;
            println!("{}\n  python {expected:?}\n  native {native:?}", scenario.name);
        }
    }
    let pending = native.iter().flat_map(|r| &r.rows).filter(|r| r.1.is_none()).count();
    let charged = native.iter().flat_map(|r| &r.rows).filter(|r| r.1 > Some(0)).count();
    let zero = native.iter().flat_map(|r| &r.rows).filter(|r| r.1 == Some(0)).count();
    println!(
        "{} scenarios: {charged} charged, {zero} released, {pending} pending, {} without a hold, {ruled} by our own rules",
        all.len(),
        native.iter().filter(|r| r.rows.is_empty()).count()
    );
    assert_eq!(wrong, 0, "{wrong} differ");

    // A paid reply arrives although its settlement waits, and then settles.
    for name in ["settle-down", "settle-slow", "settle-lost"] {
        for route in ["chat/buffered", "chat/stream", "messages/buffered", "messages/stream"] {
            let at = all.iter().position(|s| s.name == format!("{route}/{name}")).unwrap();
            let lost = name == "settle-lost";
            assert!(native[at].whole && native[at].status == Some(200), "{route}/{name}");
            assert_eq!(native[at].before[0].1.is_some(), lost, "{route}/{name}");
            assert!(native[at].rows[0].1 > Some(0), "{route}/{name}");
        }
    }

    // Three rules, by name. `python` was compared above, so both agree.
    let charged = |name: &str| {
        let at = all.iter().position(|s| s.name == name).unwrap_or_else(|| panic!("{name}"));
        assert_eq!(python[at].rows, native[at].rows);
        native[at].rows[0].1
    };
    // 1. After the reply contract rejects a stream, usage that it reported is discarded.
    assert_eq!(charged("chat/stream/contract"), None);
    assert_eq!(charged("chat/stream/contract-one-chunk"), None);
    // Python does charge a rejected buffered reply.
    assert_eq!(charged("chat/buffered/contract"), Some(138));
    // 2. After the usage report, a lost connection and a refused stream settle differently.
    assert_eq!(charged("chat/stream/cut@4"), None);
    assert_eq!(charged("chat/stream/bad-choices@4"), Some(138));
    // 3. A client that leaves after verified usage is charged for it.
    assert_eq!(charged("chat/stream/hang@4"), Some(138));
    assert_eq!(charged("messages/stream/hang@5"), Some(87));
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

#[test]
#[ignore = "needs the Python gateway"]
fn sqlite() {
    let (all, root) = (scenarios(), directory("sqlite"));
    let expected = python("sqlite", None, &all);
    let path = root.join("spend.db");
    let id = prepare_budget_db(&path, None).unwrap();
    let store = Arc::new(SqliteBudget::new(&path, &id).unwrap());
    let got = runtime().block_on(native(&all, store, Rows::Sqlite(path), &root));
    compare(&all, &expected, &got);
}

#[test]
#[ignore = "needs the Python gateway and valkey-server"]
fn valkey() {
    let (all, root) = (scenarios(), directory("valkey"));
    let server = Server::start(&root);
    let expected = python("valkey", Some(&server.1), &all);
    let got = runtime().block_on(async {
        let client =
            Arc::new(money::Client::new(money::Endpoint::parse(&server.1).unwrap()).unwrap());
        let month = support::ledger::date(
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
                as i64,
        )[..7]
            .to_owned();
        let key = money::provision_month(&*client, "gw-attempts-native", &month).await.unwrap();
        let store = money::ValkeyBudgets::new(
            client.clone(),
            "gw-attempts-native",
            money::Options::default(),
        );
        native(&all, Arc::new(store), Rows::Valkey(client, key), &root).await
    });
    compare(&all, &expected, &got);
}
