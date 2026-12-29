//! Requests while the ledger's clock is in another UTC day than the gateway's: midnight passed on
//! the way, or one of the two clocks is off. With a real valkey-server whose clock the test sets.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_store_sqlite::{SqliteBudget, prepare_budget_db};
use gw_store_valkey_money as money;
use gw_types::*;
use money::Transport;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use support::{Act, Hooks, Last, Provider, Writer};

const JAN_30: i64 = 1_801_267_200; // 2027-01-30 00:00 UTC
const DAY: i64 = 86_400;
const MINUTES: i64 = 60;
/// What one request holds and what it costs.
const HELD: u64 = 249;
const COST: u64 = 138;
const ROOM: u64 = 1_000_000_000;
const REPLY: &str = r#"{"id":"c","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
const CHUNKS: [&str; 3] = [
    "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hi\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o-mini\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
    "data: [DONE]\n\n",
];

fn real() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs().try_into().unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

/// A clock for other processes, and its reading here.
struct Wall {
    file: PathBuf,
    offset: AtomicI64,
}
impl Wall {
    fn new(folder: &Path, name: &str, now: i64) -> Arc<Self> {
        let wall = Self { file: folder.join(name), offset: AtomicI64::new(0) };
        wall.set(now);
        Arc::new(wall)
    }
    fn set(&self, now: i64) {
        let offset = now - real();
        let next = self.file.with_extension("new");
        std::fs::write(&next, offset.to_string()).unwrap();
        std::fs::rename(next, &self.file).unwrap(); // In one step, because it is read all the time.
        self.offset.store(offset, SeqCst);
    }
    fn now(&self) -> f64 {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        now + self.offset.load(SeqCst) as f64
    }
    fn wear(&self, command: &mut Command) {
        let library = self.file.with_file_name("clock.so");
        if !library.exists() {
            let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../gw-store-valkey-money/tests/clock.c");
            let mut gcc = Command::new("gcc");
            gcc.args(["-shared", "-fPIC", "-O2", "-o"]).arg(&library).arg(source);
            assert!(gcc.status().unwrap().success());
        }
        command.env("LD_PRELOAD", library).env("CLOCK_OFFSET_FILE", &self.file);
    }
}

struct Folder(PathBuf);
impl Folder {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("midnight-{}-{}", std::process::id(), NEXT.fetch_add(1, SeqCst));
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// One valkey-server with a clock of its own.
struct Ledger {
    child: Mutex<Child>,
    wall: Arc<Wall>,
    url: String,
    folder: Folder,
}
type Table = BTreeMap<String, String>;
impl Ledger {
    /// It is noon on 30 January, and these months are ready.
    async fn start(months: &[&str]) -> Self {
        let folder = Folder::new();
        let wall = Wall::new(&folder.0, "ledger", JAN_30 + DAY / 2);
        let socket = folder.0.join("s");
        let mut server = Command::new("valkey-server");
        server.args(["--port", "0", "--save", "", "--appendonly", "no", "--unixsocket"]);
        server.arg(&socket).current_dir(&folder.0).stdout(Stdio::null());
        wall.wear(&mut server);
        let child = Mutex::new(server.spawn().unwrap());
        // The file is there a moment before the server listens.
        while std::os::unix::net::UnixStream::connect(&socket).is_err() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let ledger = Self { child, wall, url: format!("unix://{}", socket.display()), folder };
        for month in months {
            money::provision_month(&ledger.client(), "g", month).await.unwrap();
        }
        ledger
    }
    fn client(&self) -> money::Client {
        money::Client::new(money::Endpoint::parse(&self.url).unwrap()).unwrap()
    }
    fn stop(&self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
    }
    async fn table(&self, month: &str) -> Table {
        let key = format!("g:month:{month}");
        let command = format!("*2\r\n$7\r\nHGETALL\r\n${}\r\n{key}\r\n", key.len());
        let answer = self.client().send(command.as_bytes(), 1).await.unwrap();
        let money::Reply::List(all) = answer else { panic!("{answer:?}") };
        let text = |reply: &money::Reply| match reply {
            money::Reply::Text(text) => String::from_utf8(text.clone()).unwrap(),
            other => panic!("{other:?}"),
        };
        all.chunks(2).map(|pair| (text(&pair[0]), text(&pair[1]))).collect()
    }
    /// So many requests are paid and no others, on this day and in its month. Nothing is held.
    async fn paid(&self, day: &str, today: u64, this_month: u64) {
        let table = self.table(&day[..7]).await;
        let spent = |period: &str| {
            let text = table.get(&format!("s:{period}:client:a")).map_or("0:0:0", |text| text);
            text.split_once(':').unwrap().1.to_owned()
        };
        assert_eq!(spent(day), format!("{}:0", today * COST), "{day}: {table:#?}");
        assert_eq!(spent(&day[..7]), format!("{}:0", this_month * COST), "{day}: {table:#?}");
        // Every hold belongs to the day in its ID, because the two sums were made by the script.
        let mut names = table.keys().map(|name| &name[..2]).collect::<Vec<_>>();
        names.dedup();
        assert!(names.iter().all(|name| ["a:", "bu", "s:"].contains(name)), "{names:?}");
    }
}
impl Drop for Ledger {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The connection of one gateway. It counts the commands of requests, and can do something just
/// before or after one.
struct Wire {
    client: money::Client,
    count: AtomicUsize,
    /// The ledger's clock says this when the next commands arrive, one after the other.
    arrivals: Mutex<Vec<i64>>,
    wall: Arc<Wall>,
    /// The store goes away after the next answer.
    last: AtomicBool,
    away: AtomicBool,
}
impl Transport for Wire {
    fn send<'a>(
        &'a self,
        payload: &'a [u8],
        commands: usize,
    ) -> BoxFuture<'a, Result<money::Reply, money::Lost>> {
        Box::pin(async move {
            // No request waits for the notes about running holds, or for an allowance.
            let is = |word: &str| payload.windows(word.len()).any(|part| part == word.as_bytes());
            let others = ["\r\nwatch\r\n", "\r\nrecent\r\n", "\r\nsnapshots\r\n", money::TAG];
            if others.into_iter().any(is) {
                return self.client.send(payload, commands).await;
            }
            self.count.fetch_add(1, SeqCst);
            if self.away.load(SeqCst) {
                return Err(money::Lost);
            }
            if let Some(now) = self.arrivals.lock().unwrap().pop() {
                self.wall.set(now);
            }
            let answer = self.client.send(payload, commands).await;
            if self.last.load(SeqCst) {
                self.away.store(true, SeqCst);
            }
            answer
        })
    }
}

struct Gateway {
    attempts: Attempts,
    provider: Provider,
    store: Arc<dyn BudgetStore>,
    lines: Arc<Mutex<Vec<String>>>,
    wire: Option<Arc<Wire>>,
}

fn act(request: &support::Request) -> (Act, Duration) {
    let act = if String::from_utf8_lossy(&request.body).contains(r#""stream":true"#) {
        let headers = vec![("content-type".into(), "text/event-stream".into())];
        let chunks = CHUNKS.iter().map(|chunk| chunk.as_bytes().into()).collect();
        Act::Answer { status: 200, headers, chunks, last: Last::Clean }
    } else {
        Act::json(200, REPLY)
    };
    (act, Duration::ZERO)
}

impl Gateway {
    /// Its clock is this many seconds ahead of the ledger's.
    fn new(ledger: &Ledger, ahead: i64, allowances: bool, daily: u64) -> Self {
        let wire = Arc::new(Wire {
            client: ledger.client(),
            count: AtomicUsize::new(0),
            arrivals: Mutex::default(),
            wall: ledger.wall.clone(),
            last: AtomicBool::new(false),
            away: AtomicBool::new(false),
        });
        let (wall, lines) = (ledger.wall.clone(), Arc::new(Mutex::new(Vec::new())));
        let log = lines.clone();
        let options = money::Options {
            allowances,
            clock: Arc::new(move || wall.now() + ahead as f64),
            log: Arc::new(move |_, line| log.lock().unwrap().push(line.to_owned())),
            ..money::Options::default()
        };
        let store = money::ValkeyBudgets::new(wire.clone(), "g", options);
        let buffered: Arc<dyn BudgetStore> = Arc::new(store.buffered());
        Self::with(Arc::new(store), Some(buffered), Some(wire), lines, daily)
    }

    fn with(
        store: Arc<dyn BudgetStore>,
        buffered: Option<Arc<dyn BudgetStore>>,
        wire: Option<Arc<Wire>>,
        lines: Arc<Mutex<Vec<String>>>,
        daily: u64,
    ) -> Self {
        let provider = Provider::choosing(Box::new(act));
        let mut parts = support::parts(&provider);
        let limits = (Some(Units(daily.into())), Some(Units(ROOM.into())));
        let cap = Cap { scope: "client:a".into(), daily: limits.0, monthly: limits.1 };
        parts.budget = Some(Budget {
            store: store.clone(),
            buffered,
            caps: [("a".to_owned(), [cap].into())].into(),
            price: support::prices(&[("openai", "gpt-4o-mini")]),
            unsettled: Unsettled::default(),
            early_notes: false,
        });
        let log = lines.clone();
        let log: Log = Arc::new(move |line| log.lock().unwrap().push(line.to_owned()));
        let attempts = Attempts::new(Settings { log, ..support::settings() }, parts);
        Self { attempts, provider, store, lines, wire }
    }

    /// The status of one request, and how many commands it cost.
    async fn ask(&self, stream: bool) -> (u16, usize) {
        let body = format!(
            r#"{{"model":"chat","max_tokens":50,"stream":{stream},"messages":[{{"role":"user","content":"Say hello."}}]}}"#
        );
        let job = Job {
            caller: support::caller("a"),
            request: ApiRequest {
                op: Operation::Chat,
                alias: "chat".into(),
                stream,
                text: JsonText::client(body.into()).unwrap(),
                upload: None,
                headers: Vec::new(),
            },
            route: Route::Direct(Arc::new(support::target("openai", "gpt-4o-mini"))),
            dialect: Dialect::OpenAi,
            hints: ClientHints::default(),
            shape: Arc::new(Plain),
            idempotency: None,
            cache: None,
            full_input: None,
            headers: Vec::new(),
        };
        let count = || self.wire.as_ref().map_or(0, |wire| wire.count.load(SeqCst));
        let before = count();
        let mut writer = Writer::new(Hooks::default());
        let got = writer.got.clone();
        self.attempts.serve(job, &mut writer).await;
        let status = got.lock().unwrap().status.unwrap();
        (status, count() - before)
    }

    fn sends(&self) -> usize {
        self.provider.seen().len()
    }

    /// Everything ends well, and the operator has nothing to read.
    async fn end(&self) {
        assert!(self.attempts.shutdown(Duration::from_secs(5), Attempts::DRAIN).await);
        self.store.close(Duration::from_secs(5)).await;
        assert_eq!(*self.lines.lock().unwrap(), [""; 0]);
    }
}

/// `true` with allowances, for each way.
async fn each(test: impl AsyncFn(bool)) {
    for allowances in [false, true] {
        test(allowances).await;
    }
}

const MONTHS: [&str; 2] = ["2027-01", "2027-02"];
/// The ends of an ordinary day and of a month: the midnight, the day before, the day after.
const ENDS: [(i64, &str, &str); 2] =
    [(JAN_30 + DAY, "2027-01-30", "2027-01-31"), (JAN_30 + 2 * DAY, "2027-01-31", "2027-02-01")];

#[test]
#[ignore = "needs valkey-server"]
fn a_request_that_crosses_midnight() {
    runtime().block_on(each(async |allowances| {
        let ledger = Ledger::start(&MONTHS).await;
        let gateway = Gateway::new(&ledger, 0, allowances, ROOM);
        gateway.ask(false).await; // The script is there from now on.
        let mut before = 1;
        for (midnight, _, new) in ENDS {
            if allowances {
                tokio::time::sleep(Duration::from_millis(1100)).await; // The last one is over then.
            }
            for stream in [false, true] {
                ledger.wall.set(midnight - 10);
                // Normally there are two commands, one to hold and one to settle.
                assert_eq!(gateway.ask(stream).await, (200, 2));
                let sends = gateway.sends();
                let wire = gateway.wire.as_ref().unwrap();
                wire.arrivals.lock().unwrap().push(midnight + 30);
                assert_eq!(gateway.ask(stream).await, (200, 3), "stream {stream}");
                assert_eq!(gateway.sends(), sends + 1);
            }
            before += 4;
            let month = if new.starts_with("2027-01") { before } else { 2 };
            ledger.paid(new, 2, month).await;
        }
        ledger.paid("2027-01-30", 3, 7).await;
        ledger.paid("2027-01-31", 4, 7).await;
        gateway.end().await;
    }));
}

/// A clock that jumps back again is no reason to ask for ever.
#[test]
#[ignore = "needs valkey-server"]
fn there_is_only_one_more_try() {
    runtime().block_on(each(async |allowances| {
        let ledger = Ledger::start(&MONTHS).await;
        let gateway = Gateway::new(&ledger, 0, allowances, ROOM);
        assert_eq!(gateway.ask(false).await.0, 200);
        for (midnight, _, _) in ENDS {
            ledger.wall.set(midnight - 10);
            let wire = gateway.wire.as_ref().unwrap();
            *wire.arrivals.lock().unwrap() = vec![midnight - 10, midnight + 30];
            assert_eq!(gateway.ask(true).await, (503, 2));
        }
        assert_eq!(gateway.sends(), 1);
        gateway.end().await; // Nothing is uncertain, so there is nothing to release.
        ledger.paid("2027-01-30", 1, 1).await;
    }));
}

/// The one request is refused once, and then counts where the ledger's clock says.
async fn with_a_clock_that_is(ahead: i64) {
    each(async |allowances| {
        for (midnight, old, new) in ENDS {
            // A month that nobody has prepared yet is no reason to refuse today's requests.
            let months = if ahead > 0 { &MONTHS[..1] } else { &MONTHS };
            let ledger = Ledger::start(months).await;
            let gateway = Gateway::new(&ledger, ahead, allowances, ROOM);
            let now = midnight - ahead.signum() * 5 * MINUTES;
            ledger.wall.set(now);
            assert_eq!(gateway.ask(false).await.0, 200);
            assert_eq!(gateway.ask(false).await, (200, 3));
            assert_eq!(gateway.ask(true).await, (200, 3));
            // Enough for allowances. They would be of the wrong day, so none may open.
            for _ in 0..20 {
                assert_eq!(gateway.ask(false).await.0, 200);
            }
            assert_eq!(gateway.sends(), 23);
            if months.len() == 1 {
                // An allowance looked for tomorrow's month, and says so once.
                let known = |line: &String| line.starts_with("Cannot read balances");
                gateway.lines.lock().unwrap().retain(|line| !known(line));
            }
            gateway.end().await;
            let (right, wrong) = if ahead > 0 { (old, new) } else { (new, old) };
            ledger.paid(right, 23, 23).await;
            if right[..7] == wrong[..7] {
                ledger.paid(wrong, 0, 23).await;
            } else if ahead < 0 {
                ledger.paid(wrong, 0, 0).await;
            }
        }
    })
    .await;
}

#[test]
#[ignore = "needs valkey-server"]
fn a_clock_that_is_ten_minutes_ahead() {
    runtime().block_on(with_a_clock_that_is(10 * MINUTES));
}

#[test]
#[ignore = "needs valkey-server"]
fn a_clock_that_is_ten_minutes_behind() {
    runtime().block_on(with_a_clock_that_is(-10 * MINUTES));
}

#[test]
#[ignore = "needs valkey-server"]
fn a_store_that_is_away() {
    runtime().block_on(each(async |allowances| {
        let ledger = Ledger::start(&MONTHS).await;
        let gateway = Gateway::new(&ledger, 0, allowances, ROOM);
        assert_eq!(gateway.ask(false).await.0, 200);
        // It goes away after it has named the reason. The second try is the last one, and only
        // that hold is uncertain.
        let slow = Gateway::new(&ledger, -10 * MINUTES, allowances, ROOM);
        assert_eq!(slow.ask(false).await.0, 200);
        ledger.wall.set(JAN_30 + DAY + 5 * MINUTES);
        slow.wire.as_ref().unwrap().last.store(true, SeqCst);
        assert_eq!(slow.ask(false).await.0, 503);
        assert_eq!(slow.sends(), 1);
        {
            let lines = slow.lines.lock().unwrap();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].contains("is uncertain. Nothing was sent. Attempt 2027-01:31:"));
        }
        // Away from the start.
        ledger.stop();
        assert_eq!(gateway.ask(false).await.0, 503);
        assert_eq!(gateway.sends(), 1);
        assert_eq!(gateway.lines.lock().unwrap().len(), 1);
        for gateway in [gateway, slow] {
            gateway.attempts.shutdown(Duration::ZERO, Attempts::DRAIN).await;
        }
    }));
}

/// Both clocks are off, in both directions. The two still share one day's money.
#[test]
#[ignore = "needs valkey-server"]
fn two_gateways_with_different_clocks() {
    runtime().block_on(each(async |allowances| {
        for (midnight, old, new) in ENDS {
            let ledger = Ledger::start(&MONTHS).await;
            let daily = 3 * COST + HELD + 100; // Four requests, and no fifth.
            let open = |ahead| Gateway::new(&ledger, ahead, allowances, daily);
            let gateways = [open(10 * MINUTES), open(-10 * MINUTES)];
            for (now, day) in [(midnight - 5 * MINUTES, old), (midnight + 5 * MINUTES, new)] {
                ledger.wall.set(now);
                for _ in 0..2 {
                    for gateway in &gateways {
                        assert_eq!(gateway.ask(false).await.0, 200, "{day}");
                    }
                }
                for gateway in &gateways {
                    assert_eq!(gateway.ask(false).await.0, 429, "{day}");
                }
            }
            for gateway in &gateways {
                assert_eq!(gateway.sends(), 4);
                gateway.end().await;
            }
            let month = if old[..7] == new[..7] { 8 } else { 4 };
            ledger.paid(old, 4, month).await;
            ledger.paid(new, 4, month).await;
        }
    }));
}

/// Midnight passes by itself, under load. One of the gateways is a second late.
#[test]
#[ignore = "needs valkey-server"]
fn a_busy_midnight() {
    runtime().block_on(each(async |allowances| {
        let ledger = Ledger::start(&MONTHS).await;
        let gateways = [0, -1].map(|ahead| Gateway::new(&ledger, ahead, allowances, ROOM));
        let midnight = JAN_30 + 2 * DAY;
        ledger.wall.set(midnight - 1);
        let one = async |gateway: &Gateway, stream: bool| {
            let mut count = 0;
            while ledger.wall.now() < (midnight + 2) as f64 {
                assert_eq!(gateway.ask(stream).await.0, 200);
                count += 1;
            }
            count
        };
        let [a, b] = &gateways;
        let (a, b, c, d) = tokio::join!(one(a, false), one(a, true), one(b, false), one(b, true));
        for gateway in &gateways {
            gateway.end().await;
        }
        let mut paid = 0;
        for month in MONTHS {
            let table = ledger.table(month).await;
            let spent = table[&format!("s:{month}:client:a")].split(':').nth(1).unwrap().to_owned();
            paid += spent.parse::<u64>().unwrap();
        }
        assert_eq!(paid, COST * (a + b + c + d));
    }));
}

/// The Python gateway's ledger code, in a process with a clock of its own. It speaks the
/// line protocol of the money crate's `interop.py`.
struct Python(Child, BufReader<std::process::ChildStdout>);
impl Python {
    fn start(ledger: &Ledger, wall: &Wall, daily: u64) -> Self {
        let script =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-store-valkey-money/tests/interop.py");
        let mut command = Command::new("python3");
        command.arg("-B").arg(script).args(["-", "worker"]);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        wall.wear(&mut command);
        let mut child = command.spawn().unwrap();
        let answers = BufReader::new(child.stdout.take().unwrap());
        let mut python = Self(child, answers);
        let cap = |limit: u64| format!("{}:{limit}", hex("client:a"));
        let limits = format!("{} {}", cap(daily), cap(ROOM));
        assert_eq!(
            python.ask(&format!("open b {} {} 0 {limits}", hex(&ledger.url), hex("g"))),
            "ok ok"
        );
        python
    }
    fn ask(&mut self, line: &str) -> String {
        writeln!(self.0.stdin.as_mut().unwrap(), "1 {line}").unwrap();
        let mut answer = String::new();
        self.1.read_line(&mut answer).unwrap();
        answer.trim_end().strip_prefix("1 ").unwrap().to_owned()
    }
}
impl Drop for Python {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

#[test]
#[ignore = "needs the Python gateway and valkey-server"]
fn python_and_rust_on_one_ledger() {
    runtime().block_on(each(async |allowances| {
        for (midnight, _, new) in ENDS {
            let ledger = Ledger::start(&MONTHS).await;
            let daily = COST + 2 * HELD;
            let right = Wall::new(&ledger.folder.0, "python", midnight + 5 * MINUTES);
            let mut python = Python::start(&ledger, &right, daily);
            let gateway = Gateway::new(&ledger, -10 * MINUTES, allowances, daily);
            ledger.wall.set(midnight + 5 * MINUTES);
            assert_eq!(gateway.ask(false).await.0, 200);

            // Python finds the native attempt on the right day, knows its terms and its cost.
            let label = format!("{}:{}:", &new[..7], &new[8..]);
            let table = ledger.table(&new[..7]).await;
            let ids: Vec<_> = table.keys().filter_map(|name| name.strip_prefix("a:")).collect();
            assert!(ids.len() == 1 && ids[0].starts_with(&label), "{ids:?}");
            let native = hex(ids[0]);
            assert_eq!(python.ask(&format!("inspect b {native} {HELD}")), format!("ok {COST}"));
            assert_eq!(python.ask(&format!("reserve b {native} {HELD}")), "ok false");
            assert_eq!(python.ask(&format!("settle b {native} {HELD} {COST}")), "ok ok");

            // Python's hold takes the rest of the same day, and the native gateway sees it.
            let own = hex(&format!("{label}{}", "0".repeat(32)));
            let held = HELD + 1;
            assert_eq!(python.ask(&format!("reserve b {own} {held}")), "ok true");
            assert_eq!(gateway.ask(false).await.0, 429);
            let rows = |balance: (u64, u64, u64)| {
                let row = |limit, (_, spent, held): (u64, u64, u64)| {
                    format!("{limit}:{spent}:{held}:{}", limit - spent - held)
                };
                format!("ok {} {}", row(daily, balance), row(ROOM, balance))
            };
            assert_eq!(python.ask(&format!("snapshots b {new}")), rows((0, COST, held)));
            assert_eq!(python.ask(&format!("settle b {own} {held} 0")), "ok ok");
            assert_eq!(gateway.ask(false).await.0, 200);
            assert_eq!(python.ask(&format!("snapshots b {new}")), rows((0, 2 * COST, 0)));
            assert_eq!(gateway.sends(), 2);
            gateway.end().await;
            ledger.paid(new, 2, 2).await;
        }
    }));
}

/// IDs in SQLite name no day, and the gateway's clock is the ledger's. So it never refuses for
/// this reason. Two processes, one a second late, over the end of a month.
#[test]
fn sqlite_never_asks_for_the_day() {
    let folder = Folder::new();
    let path = folder.0.join("spend.db");
    let id = prepare_budget_db(&path, None).unwrap();
    let start = |name: &str, late: i64| {
        let wall = Wall::new(&folder.0, name, JAN_30 + 2 * DAY - 1 - late);
        let mut child = Command::new(std::env::current_exe().unwrap());
        child.args(["--exact", "sqlite_child", "--ignored", "--nocapture"]);
        child.env("MIDNIGHT_DB", &path).env("MIDNIGHT_ID", &id).stdout(Stdio::null());
        wall.wear(&mut child);
        child.spawn().unwrap()
    };
    for mut child in [start("a", 0), start("b", 1)] {
        assert!(child.wait().unwrap().success());
    }
    let db = rusqlite::Connection::open(&path).unwrap();
    let mut query = db
        .prepare("SELECT group_concat(scope), count(*), min(actual), max(actual) FROM (SELECT * FROM budget_attempts ORDER BY scope) GROUP BY attempt")
        .unwrap();
    let rows = query.query_map([], |row| {
        let costs: (String, String) = (row.get(2)?, row.get(3)?);
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, costs))
    });
    let mut days = BTreeMap::<bool, usize>::new();
    for row in rows.unwrap() {
        let (scopes, count, costs) = row.unwrap();
        assert_eq!((count, &*costs.0, &*costs.1), (2, "138", "138"), "{scopes}");
        let has = |label: &str| scopes.contains(label);
        assert_ne!(has("2027-01-31"), has("2027-02-01"), "{scopes}");
        assert_eq!(has("2027-02-01"), scopes.matches("2027-02").count() == 2, "{scopes}");
        *days.entry(has("2027-02-01")).or_default() += 1;
    }
    assert_eq!(days.len(), 2, "{days:?}");
}

#[test]
#[ignore = "started by another test"]
fn sqlite_child() {
    if std::env::var_os("MIDNIGHT_DB").is_none() {
        return; // `--include-ignored` starts it too.
    }
    let variable = |name| std::env::var(name).unwrap();
    let store = SqliteBudget::new(Path::new(&variable("MIDNIGHT_DB")), &variable("MIDNIGHT_ID"));
    let gateway = Gateway::with(Arc::new(store.unwrap()), None, None, Arc::default(), ROOM);
    runtime().block_on(async {
        while real() < JAN_30 + 2 * DAY + 1 {
            assert_eq!(gateway.ask(false).await.0, 200);
        }
        gateway.end().await;
    });
}
