//! What an answer that isn't a verified success does to the ledger, through the real provider
//! client over TCP and into both durable stores.
//!
//! The other tests of this crate fake the client, and most of them let the guard in
//! `settled_outcome` repair a wrong proof. This table names one expected ledger row for every kind
//! of answer, so a rule that releases or charges too much fails here whichever layer it is in.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use bytes::Bytes;
use gw_attempts::*;
use gw_http_client::{Client, Options, Trust};
use gw_store_sqlite::{SqliteBudget, prepare_budget_db};
use gw_store_valkey_money as money;
use gw_types::*;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{Hooks, Writer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What has to be in the ledger.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Row {
    /// The hold stays whole.
    Pending,
    Charged(u128),
    /// Zero. Right only if no byte left the gateway, or the provider was too busy.
    Released,
}

/// What the provider does after it has read the request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    /// The reply is complete.
    Clean,
    /// The connection closes in the middle.
    Cut,
    /// Silence. The client leaves.
    Gone,
    /// Silence. The deadline passes.
    Late,
    /// Nobody listens.
    Refused,
}

struct Case {
    name: String,
    chat: bool,
    family: &'static str,
    stream: bool,
    status: u16,
    mime: &'static str,
    parts: Vec<String>,
    end: End,
    row: Row,
}

const JSON: &str = "application/json";
const SSE: &str = "text/event-stream";
const CHAT: [&str; 4] = [
    r#"{"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"role":"assistant","content":"Hi"}}]}"#,
    r#"{"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
    r#"{"id":"c","object":"chat.completion.chunk","model":"m","choices":[],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#,
    "[DONE]",
];
const MESSAGES: [&str; 6] = [
    r#"{"type":"message_start","message":{"id":"m","type":"message","role":"assistant","model":"m","content":[],"usage":{"input_tokens":9,"output_tokens":1}}}"#,
    r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
    r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hi"}}"#,
    r#"{"type":"content_block_stop","index":0}"#,
    r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}"#,
    r#"{"type":"message_stop"}"#,
];
const CHAT_REPLY: &str = r#"{"id":"c","object":"chat.completion","created":1,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
const MESSAGES_REPLY: &str = r#"{"id":"m","type":"message","role":"assistant","model":"m","content":[{"type":"text","text":"Hi"}],"stop_reason":"end_turn","usage":{"input_tokens":9,"output_tokens":4}}"#;
const TOOL: &str = r#"{"id":"c","object":"chat.completion.chunk","model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"x","type":"function","function":{"name":"f","arguments":"{}"}}]}}]}"#;
const FAILED: &str = r#"{"type":"error","error":{"type":"overloaded_error","message":"no"}}"#;

fn events(all: &[&str]) -> Vec<String> {
    let event = |data: &&str| {
        let value = serde_json::from_str::<serde_json::Value>(data).ok();
        match value.as_ref().and_then(|v| v["type"].as_str()) {
            Some(kind) => format!("event: {kind}\ndata: {data}\n\n"),
            None => format!("data: {data}\n\n"),
        }
    };
    all.iter().map(event).collect()
}

fn cases() -> Vec<Case> {
    let mut all = Vec::new();
    for chat in [true, false] {
        let route = if chat { "chat" } else { "messages" };
        let (reply, usage, paid) = if chat {
            (
                CHAT_REPLY,
                r#""usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}"#,
                138,
            )
        } else {
            (MESSAGES_REPLY, r#""usage":{"input_tokens":1,"output_tokens":1}"#, 87)
        };
        for stream in [false, true] {
            let how = if stream { "stream" } else { "buffered" };
            let mut add = |name: &str, status, mime, parts: Vec<String>, end, row| {
                let name = format!("{route}/{how}/{name}");
                let family = if chat { "openai" } else { "anthropic" };
                all.push(Case { name, chat, family, stream, status, mime, parts, end, row });
            };
            for status in [400, 401, 403, 404, 408, 409, 413, 422, 429, 500, 502, 503, 504, 529] {
                let plain = r#"{"type":"error","error":{"message":"no","type":"t"}}"#.to_owned();
                let used = format!("{},{usage}}}", &plain[..plain.len() - 1]);
                let bodies = [("", plain), ("+usage", used), ("+empty", String::new())];
                for (kind, body) in bodies {
                    let name = format!("{status}{kind}");
                    // Too busy, and said so to the end, in JSON and without any usage.
                    let busy = matches!(status, 429 | 529) && kind.is_empty();
                    let row = if busy { Row::Released } else { Row::Pending };
                    add(&name, status, JSON, vec![body], End::Clean, row);
                }
                // OpenAI's own word for it. From others, and with another status, it means nothing.
                let own =
                    r#"{"type":"error","error":{"message":"no","code":"server_is_overloaded"}}"#;
                let used = format!("{},{usage}}}", &own[..own.len() - 1]);
                let busy = matches!(status, 429 | 529) || status == 503 && chat;
                let row = if busy { Row::Released } else { Row::Pending };
                let name = format!("{status}+overloaded");
                add(&name, status, JSON, vec![own.to_owned()], End::Clean, row);
                add(&format!("{name}+usage"), status, JSON, vec![used], End::Clean, Row::Pending);
                add(
                    &format!("{status}+cut"),
                    status,
                    JSON,
                    vec!["{\"err".into()],
                    End::Cut,
                    Row::Pending,
                );
            }
            add("refused", 200, JSON, Vec::new(), End::Refused, Row::Released);
            let nothing = |status| (status, JSON, Vec::new());
            let (none, json, empty) = nothing(0);
            add("no-answer", none, json, empty, End::Cut, Row::Pending);
            add("late", 0, JSON, Vec::new(), End::Late, Row::Pending);
            if stream {
                let full = if chat { events(&CHAT) } else { events(&MESSAGES) };
                let usage_at = full.len() - 2;
                let good = |n: usize| full[..n].to_vec();
                let plus = |n: usize, extra: &str| [good(n), events(&[extra])].concat();
                add("fine", 200, SSE, full.clone(), End::Clean, Row::Charged(paid));
                add("silent", 200, SSE, Vec::new(), End::Cut, Row::Pending);
                add("empty", 200, SSE, Vec::new(), End::Clean, Row::Pending);
                add("cut-first", 200, SSE, good(1), End::Cut, Row::Pending);
                add("cut-middle", 200, SSE, good(usage_at), End::Cut, Row::Pending);
                add("early-end", 200, SSE, good(usage_at), End::Clean, Row::Pending);
                // The provider reported its usage and then lost the connection.
                // Python believes the final `message_delta`, but not a Chat stream without its end.
                let lost = if chat { Row::Pending } else { Row::Charged(paid) };
                add("cut-after-usage", 200, SSE, good(usage_at + 1), End::Cut, lost);
                add("error-first", 200, SSE, events(&[FAILED]), End::Clean, Row::Pending);
                add("error-middle", 200, SSE, plus(usage_at, FAILED), End::Clean, Row::Pending);
                add(
                    "error-after-usage",
                    200,
                    SSE,
                    plus(usage_at + 1, FAILED),
                    End::Clean,
                    Row::Pending,
                );
                let junk = |n: usize| {
                    [good(n), vec!["data: {\"a\n\n".into()], full[n..].to_vec()].concat()
                };
                // Passed on unread by both native formats, so the verified end still counts.
                add("junk-middle", 200, SSE, junk(1), End::Clean, Row::Charged(paid));
                add("junk-cut", 200, SSE, junk(1)[..2].to_vec(), End::Cut, Row::Pending);
                add(
                    "gone-middle",
                    200,
                    SSE,
                    good(usage_at),
                    End::Gone,
                    Row::Charged(if chat { 24 } else { 42 }),
                );
                add(
                    "gone-after-usage",
                    200,
                    SSE,
                    good(usage_at + 1),
                    End::Gone,
                    Row::Charged(paid),
                );
                let again = [
                    good(usage_at + 1),
                    vec![full[usage_at].replace(":7", ":6").replace(":18", ":17")],
                ]
                .concat();
                if chat {
                    add(
                        "usage-twice",
                        200,
                        SSE,
                        [again, events(&["[DONE]"])].concat(),
                        End::Clean,
                        Row::Pending,
                    );
                    // Once the client has text, a tool call is only bad news, and the end is verified.
                    for (name, at, row) in
                        [("contract", 0, Row::Pending), ("late-tool", 1, Row::Charged(paid))]
                    {
                        let mut broken = full.clone();
                        broken[at] = events(&[TOOL]).concat();
                        add(name, 200, SSE, broken.clone(), End::Clean, row);
                        add(
                            &format!("{name}-at-once"),
                            200,
                            SSE,
                            vec![broken.concat()],
                            End::Clean,
                            row,
                        );
                    }
                }
                let wrong: Vec<_> = full
                    .iter()
                    .map(|e| {
                        e.replace(":18}", ":19}")
                            .replace("\"output_tokens\":4", "\"output_tokens\":-4")
                    })
                    .collect();
                add("absurd-usage", 200, SSE, wrong, End::Clean, Row::Pending);
            } else {
                let body = |text: String| vec![text];
                add("fine", 200, JSON, body(reply.into()), End::Clean, Row::Charged(paid));
                add("cut", 200, JSON, body(reply[..60].into()), End::Cut, Row::Pending);
                add("cut-at-end", 200, JSON, body(reply.into()), End::Cut, Row::Pending);
                add("not-json", 200, JSON, body("<html>".into()), End::Clean, Row::Pending);
                add("half-json", 200, JSON, body(reply[..60].into()), End::Clean, Row::Pending);
                add(
                    "too-large",
                    200,
                    JSON,
                    body(format!("{reply}{}", " ".repeat(200_000))),
                    End::Clean,
                    Row::Pending,
                );
                let at = reply.find(",\"usage\"").unwrap();
                add(
                    "no-usage",
                    200,
                    JSON,
                    body(format!("{}}}", &reply[..at])),
                    End::Clean,
                    Row::Pending,
                );
                let odd = format!("{}}}", &reply[..at]).replace("Hi", "\\ud800");
                add("lone-surrogate-no-usage", 200, JSON, body(odd), End::Clean, Row::Pending);
                let wrong = reply
                    .replace(":18}", ":19}")
                    .replace("\"output_tokens\":4", "\"output_tokens\":-4");
                add("absurd-usage", 200, JSON, body(wrong), End::Clean, Row::Pending);
                // Complete and billed, but no JSON text can hold it.
                add(
                    "lone-surrogate",
                    200,
                    JSON,
                    body(reply.replace("Hi", "\\ud800")),
                    End::Clean,
                    Row::Charged(paid),
                );
                if chat {
                    let call = r#""content":null,"tool_calls":[{"id":"x","type":"function","function":{"name":"f","arguments":"{}"}}]"#;
                    let broken = reply.replace(r#""content":"Hi""#, call);
                    add(
                        "contract",
                        200,
                        JSON,
                        body(broken.clone()),
                        End::Clean,
                        Row::Charged(paid),
                    );
                    let at = broken.find(",\"usage\"").unwrap();
                    add(
                        "contract-no-usage",
                        200,
                        JSON,
                        body(format!("{}}}", &broken[..at])),
                        End::Clean,
                        Row::Pending,
                    );
                }
            }
        }
    }
    // Claude through the Chat format: a translator that reads every event and vouches for the end.
    let full = events(&MESSAGES);
    let mut add = |name: &str, parts: Vec<String>, end, row| {
        let name = format!("claude-chat/stream/{name}");
        all.push(Case {
            name,
            chat: true,
            family: "anthropic",
            stream: true,
            status: 200,
            mime: SSE,
            parts,
            end,
            row,
        });
    };
    let junk = |n: usize| {
        [full[..n].to_vec(), vec!["event: ping\ndata: {\"a\n\n".into()], full[n..].to_vec()]
            .concat()
    };
    add("fine", full.clone(), End::Clean, Row::Charged(87));
    add("junk-middle", junk(3), End::Clean, Row::Pending);
    add("junk-after-usage", junk(5), End::Clean, Row::Pending);
    add("cut-after-usage", full[..5].to_vec(), End::Cut, Row::Pending);
    add("no-end", full[..5].to_vec(), End::Clean, Row::Pending);
    add("gone-after-usage", full[..5].to_vec(), End::Gone, Row::Charged(87));
    add(
        "error-after-usage",
        [full[..5].to_vec(), events(&[FAILED])].concat(),
        End::Clean,
        Row::Pending,
    );
    all
}

/// The real client with every host replaced by one local address.
struct Local(Client, std::net::SocketAddr);
impl ProviderClient for Local {
    fn send<'a>(
        &'a self,
        mut out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let path = out.url.splitn(4, '/').nth(3).unwrap_or_default();
        out.url = format!("http://{}/{path}", self.1);
        self.0.send(out, target, cx)
    }
}

async fn serve_one(listener: TcpListener, case: &Case, hooks: Hooks) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut read = Vec::new();
    loop {
        let mut some = [0; 8192];
        let n = socket.read(&mut some).await.unwrap();
        assert!(n > 0, "the request broke off");
        read.extend_from_slice(&some[..n]);
        let Some(head) = read.windows(4).position(|w| w == b"\r\n\r\n") else { continue };
        let text = String::from_utf8_lossy(&read[..head]).to_lowercase();
        let length = text.split("content-length: ").nth(1).unwrap();
        let length: usize = length.lines().next().unwrap().parse().unwrap();
        if read.len() >= head + 4 + length {
            break;
        }
    }
    if case.status > 0 {
        let head = format!(
            "HTTP/1.1 {} X\r\ncontent-type: {}\r\ntransfer-encoding: chunked\r\n\r\n",
            case.status, case.mime
        );
        socket.write_all(head.as_bytes()).await.unwrap();
        for part in case.parts.iter().filter(|part| !part.is_empty()) {
            let chunk = format!("{:x}\r\n{part}\r\n", part.len());
            if socket.write_all(chunk.as_bytes()).await.is_err() {
                return; // Refused in the middle.
            }
            // Events arrive one by one.
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    }
    match case.end {
        End::Clean => {
            let _ = socket.write_all(b"0\r\n\r\n").await;
            let _ = socket.read(&mut [0; 1]).await;
        }
        End::Cut | End::Refused => {}
        End::Gone => {
            tokio::time::sleep(Duration::from_millis(30)).await;
            hooks.leave();
            let _ = socket.read(&mut [0; 1]).await;
        }
        End::Late => {
            let _ = socket.read(&mut [0; 1]).await;
        }
    }
}

struct Seen {
    rows: Vec<(u128, Option<u128>)>,
}

enum Books {
    Sqlite(PathBuf),
    Valkey(Arc<money::Client>, String),
}
impl Books {
    async fn read(&self) -> Seen {
        let rows = match self {
            Self::Sqlite(path) => {
                let db = rusqlite::Connection::open(path).unwrap();
                let mut query = db.prepare("SELECT max(estimate), max(actual) FROM budget_attempts GROUP BY attempt ORDER BY max(rowid)").unwrap();
                let rows = query
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)))
                    .unwrap();
                rows.map(|r| r.unwrap())
                    .map(|(held, actual)| {
                        (held.parse().unwrap(), actual.map(|a| a.parse().unwrap()))
                    })
                    .collect()
            }
            Self::Valkey(client, key) => {
                use money::{Reply, Transport};
                let command = format!("*2\r\n$7\r\nHGETALL\r\n${}\r\n{key}\r\n", key.len());
                let Reply::List(all) = client.send(command.as_bytes(), 1).await.unwrap() else {
                    panic!()
                };
                let text = |r: &Reply| match r {
                    Reply::Text(t) => String::from_utf8(t.clone()).unwrap(),
                    other => panic!("{other:?}"),
                };
                all.chunks(2)
                    .map(|p| (text(&p[0]), text(&p[1])))
                    .filter(|(name, _)| name.starts_with("a:"))
                    .map(|(_, value)| {
                        let mut parts = value.splitn(3, ':');
                        let actual = parts.next().unwrap().parse().ok();
                        (parts.next().unwrap().parse().unwrap(), actual)
                    })
                    .collect()
            }
        };
        Seen { rows }
    }
}

/// Run one case against a ledger that has only this case's caps in it, and return its row.
async fn run(case: &Case, store: Arc<dyn BudgetStore>, number: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let hooks = Hooks::default();
    let client = Client::new(Options::new(Trust::empty())).unwrap_or_else(|e| panic!("{}", e.0));
    let mut settings = support::settings();
    settings.max_reply = 100_000;
    let caps: Arc<[Cap]> = Arc::new([Cap {
        scope: format!("client:c{number}"),
        daily: Some(Units(1_000_000_000)),
        monthly: Some(Units(1_000_000_000)),
    }]);
    let parts = Parts {
        registry: support::registry(),
        client: Arc::new(Local(client, address)),
        minutes: None,
        budget: Some(Budget {
            store,
            buffered: None,
            caps: [("a".to_owned(), caps)].into(),
            price: support::prices(&[
                ("openai", "gpt-4o-mini"),
                ("anthropic", "claude-sonnet-4-5"),
            ]),
            unsettled: Unsettled::default(),
            early_notes: false,
        }),
        slots: None,
        replay: None,
    };
    let attempts = Attempts::new(settings, parts);
    let model = if case.family == "openai" { "gpt-4o-mini" } else { "claude-sonnet-4-5" };
    let mut target = support::target(case.family, model);
    target.timeout = Duration::from_millis(if case.end == End::Late { 150 } else { 5000 });
    let body = format!(
        r#"{{"model":"m","max_tokens":50,"stream":{},"messages":[{{"role":"user","content":"Say hello."}}]}}"#,
        case.stream
    );
    let job = Job {
        caller: support::caller("a"),
        request: ApiRequest {
            op: if case.chat { Operation::Chat } else { Operation::Messages },
            alias: "m".into(),
            stream: case.stream,
            text: JsonText::client(Bytes::from(body)).unwrap(),
            upload: None,
            headers: Vec::new(),
        },
        route: Route::Direct(Arc::new(target)),
        dialect: if case.chat { Dialect::OpenAi } else { Dialect::Anthropic },
        hints: ClientHints::default(),
        shape: Arc::new(Plain),
        idempotency: None,
        cache: None,
        full_input: None,
        headers: Vec::new(),
    };
    let mut writer = Writer::new(hooks.clone());
    if case.end == End::Refused {
        drop(listener);
        attempts.serve(job, &mut writer).await;
    } else {
        let provider = serve_one(listener, case, hooks);
        tokio::pin!(provider);
        let served = attempts.serve(job, &mut writer);
        tokio::pin!(served);
        tokio::select! {
            _ = &mut served => {}
            () = &mut provider => { served.await; }
        }
    }
    assert!(
        attempts.shutdown(Duration::from_secs(1), Duration::from_secs(5)).await,
        "{}",
        case.name
    );
}

async fn table(store: Arc<dyn BudgetStore>, books: Books) {
    let (mut before, mut wrong) = (0, Vec::new());
    let all = cases();
    for (number, case) in all.iter().enumerate() {
        run(case, store.clone(), number).await;
        let rows = books.read().await.rows;
        // Valkey keeps no order, so compare what this case added.
        let new = match &books {
            Books::Sqlite(_) => rows[before..].to_vec(),
            Books::Valkey(..) => {
                let count = |rows: &[(u128, Option<u128>)], what: Row| {
                    rows.iter().filter(|(_, a)| as_row(*a) == what).count()
                };
                let mut last = LAST.lock().unwrap();
                let one = rows
                    .iter()
                    .find(|(_, a)| count(&rows, as_row(*a)) > count(&last, as_row(*a)))
                    .copied();
                last.clone_from(&rows);
                one.into_iter().collect()
            }
        };
        assert_eq!(rows.len(), before + 1, "{}: one hold for one send", case.name);
        before = rows.len();
        let got = as_row(new[0].1);
        if got != case.row {
            wrong.push(format!("{}: {got:?}, not {:?}", case.name, case.row));
        }
    }
    assert!(wrong.is_empty(), "{} of {} wrong:\n{}", wrong.len(), all.len(), wrong.join("\n"));
}

static LAST: Mutex<Vec<(u128, Option<u128>)>> = Mutex::new(Vec::new());

fn as_row(actual: Option<u128>) -> Row {
    match actual {
        None => Row::Pending,
        Some(0) => Row::Released,
        Some(n) => Row::Charged(n),
    }
}

fn directory(name: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let path =
        std::env::temp_dir().join(format!("gw-attempts-unproven-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir(&path).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn valkey(root: &Path) -> (Server, String) {
    let socket = root.join("valkey.sock");
    let child = Command::new("valkey-server")
        .args(["--port", "0", "--save", "", "--appendonly", "no", "--unixsocket"])
        .arg(&socket)
        .current_dir(root)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    // The file is there a moment before the server listens.
    while std::os::unix::net::UnixStream::connect(&socket).is_err() {
        std::thread::sleep(Duration::from_millis(20));
    }
    (Server(child), format!("unix://{}", socket.display()))
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

#[test]
fn sqlite_keeps_what_is_not_proven() {
    let root = directory("sqlite");
    let path = root.join("spend.db");
    let id = prepare_budget_db(&path, None).unwrap();
    let store = Arc::new(SqliteBudget::new(&path, &id).unwrap());
    runtime().block_on(table(store, Books::Sqlite(path)));
}

#[test]
#[ignore = "needs valkey-server"]
fn valkey_keeps_what_is_not_proven() {
    let root = directory("valkey");
    let (_server, url) = valkey(&root);
    runtime().block_on(async {
        let client = Arc::new(money::Client::new(money::Endpoint::parse(&url).unwrap()).unwrap());
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        let month = support::ledger::date(now.as_secs() as i64)[..7].to_owned();
        let key = money::provision_month(&*client, "unproven", &month).await.unwrap();
        let store =
            money::ValkeyBudgets::new(client.clone(), "unproven", money::Options::default());
        table(Arc::new(store), Books::Valkey(client, key)).await;
    });
}
