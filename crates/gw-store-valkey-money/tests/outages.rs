//! Lost connections, late replies, broken logs and shutdown never lose or repeat a charge.
use std::io::Write;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gw_store_valkey_money::{
    Client, Endpoint, Level, Lost, Options, Reply, Transport, UtcDay, ValkeyBudgets,
    provision_month, read_calendar_report, system_clock,
};
use gw_types::{BoxFuture, BudgetStore, Cap, Hold, StoreError, Units};
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, sleep, timeout};

const NOON: f64 = 1_778_760_000.0;

/// Agrees to everything while `up`, and notes each operation.
#[derive(Default)]
struct Primary {
    down: AtomicBool,
    ops: Mutex<Vec<&'static str>>,
}

impl Transport for Primary {
    fn send<'a>(&'a self, payload: &'a [u8], _: usize) -> BoxFuture<'a, Result<Reply, Lost>> {
        let text = String::from_utf8_lossy(payload);
        let op = ["reserve", "settle", "snapshots"]
            .into_iter()
            .find(|op| text.contains(op))
            .unwrap_or("split");
        // Only an allowance's own hold carries the tag here.
        let op = if op == "reserve" && text.contains(":a110ca7e") { "allowance" } else { op };
        self.ops.lock().unwrap().push(op);
        let reply = match op {
            "reserve" | "allowance" => Reply::Text(b"fresh".to_vec()),
            "snapshots" => Reply::List(vec![Reply::Int(0); 2]),
            _ => Reply::Text(b"settled".to_vec()),
        };
        let down = self.down.load(SeqCst);
        Box::pin(async move { if down { Err(Lost) } else { Ok(reply) } })
    }
}

fn caps(name: &str) -> Arc<[Cap]> {
    [Cap { scope: format!("client:{name}"), daily: Some(Units(1_000_000)), monthly: None }].into()
}

fn pooled(primary: &Arc<Primary>, log: Option<gw_store_valkey_money::Log>) -> ValkeyBudgets {
    let mut options = Options { allowances: true, clock: Arc::new(|| NOON), ..Options::default() };
    if let Some(log) = log {
        options.log = log;
    }
    ValkeyBudgets::new(primary.clone(), "test", options).buffered()
}

async fn busy(store: &ValkeyBudgets, caps: &Arc<[Cap]>) {
    for _ in 0..8 {
        let hold = Hold { attempt: store.new_attempt(), estimate: Units(10), caps: caps.clone() };
        if store.reserve(&hold).await.is_ok() {
            let _ = store.settle(&hold, Units(10)).await;
        }
    }
    sleep(Duration::from_millis(10)).await;
}

/// Runs one ignored test of this file in a process whose stderr nobody reads any more.
fn with_broken_stderr(case: &str) -> std::process::ExitStatus {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", case, "--ignored", "--nocapture"])
        .stdout(Stdio::null())
        .stderr(writer)
        .status()
        .unwrap()
}

#[test]
fn a_broken_log_pipe_does_not_end_allowances() {
    assert!(with_broken_stderr("child_recovers_after_an_outage").success());
}

#[test]
fn a_broken_log_pipe_does_not_abort_the_gateway() {
    let status = with_broken_stderr("child_waits_out_a_long_outage");
    assert!(status.success(), "{status}");
}

#[tokio::test(start_paused = true)]
#[ignore = "started by another test"]
async fn child_recovers_after_an_outage() {
    let primary = Arc::new(Primary::default());
    let store = pooled(&primary, None);
    primary.down.store(true, SeqCst);
    busy(&store, &caps("a")).await; // Logs that balances cannot be read.
    primary.down.store(false, SeqCst);
    for _ in 0..20 {
        busy(&store, &caps("a")).await;
        sleep(Duration::from_millis(200)).await;
    }
    assert!(primary.ops.lock().unwrap().contains(&"allowance"));
}

#[tokio::test(start_paused = true)]
#[ignore = "started by another test"]
async fn child_waits_out_a_long_outage() {
    let primary = Arc::new(Primary::default());
    let store = pooled(&primary, None);
    busy(&store, &caps("a")).await;
    assert!(primary.ops.lock().unwrap().contains(&"allowance"));
    primary.down.store(true, SeqCst);
    sleep(Duration::from_secs(60)).await; // Logs that the allowance still waits to settle.
    primary.down.store(false, SeqCst);
    sleep(Duration::from_secs(10)).await;
    assert_eq!(primary.ops.lock().unwrap().last(), Some(&"settle"));
}

#[tokio::test(start_paused = true)]
async fn a_client_first_seen_after_close_opens_no_allowance() {
    let primary = Arc::new(Primary::default());
    let store = pooled(&primary, None);
    busy(&store, &caps("a")).await;
    store.close(Duration::from_secs(5)).await;
    primary.ops.lock().unwrap().clear();
    busy(&store, &caps("late")).await;
    // Nobody would settle it: the process ends now.
    assert!(!primary.ops.lock().unwrap().contains(&"allowance"));
}

#[tokio::test(start_paused = true)]
async fn close_accepts_any_limit() {
    let primary = Arc::new(Primary::default());
    let store = pooled(&primary, None);
    store.prepare(&caps("a")).unwrap();
    store.close(Duration::MAX).await;
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap()
}

/// `*1 PING`
const PING: &[u8] = b"*1\r\n$4\r\nPING\r\n";

#[test]
#[ignore = "needs valkey-server"]
fn a_connection_fails_with_the_runtime_that_ran_it() {
    let server = Valkey::start("runtime");
    let client = Arc::new(server.client());
    let first = runtime();
    assert!(first.block_on(client.send(PING, 1)).is_ok());
    drop(first);
    let second = runtime();
    second.block_on(async {
        let reply = timeout(Duration::from_secs(5), client.send(PING, 1)).await;
        assert!(reply.is_ok(), "Hangs without a deadline");
        let next = timeout(Duration::from_secs(5), client.send(PING, 1)).await;
        assert!(matches!(next, Ok(Ok(_))), "{next:?}");
    });
}

#[test]
fn a_connection_attempt_that_vanished_is_not_awaited_again() {
    // Never answers AUTH, so the attempt is still open when its runtime ends.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let silent = std::thread::spawn(move || {
        listener.accept().map(|(stream, _)| (stream, listener)).unwrap()
    });
    let endpoint = Endpoint::parse(&format!("redis://:x@127.0.0.1:{port}")).unwrap();
    let client = Arc::new(Client::new(endpoint).unwrap());
    let first = runtime();
    let own = client.clone();
    first.spawn(async move { own.send(PING, 1).await });
    let (stream, listener) = silent.join().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    drop(first);
    drop(stream);
    let seen = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        for _ in 0..100 {
            if listener.accept().is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    });
    runtime().block_on(async {
        for _ in 0..2 {
            let _ = timeout(Duration::from_millis(500), client.send(PING, 1)).await;
        }
    });
    assert!(seen.join().unwrap(), "The client never connects again");
}

/// A peer that reads everything and never answers, under constant load.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn load_does_not_postpone_the_deadline() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut sink = vec![0; 1 << 20];
                while matches!(stream.read(&mut sink).await, Ok(1..)) {}
            });
        }
    });
    let endpoint = Endpoint::parse(&format!("redis://127.0.0.1:{port}")).unwrap();
    let client = Arc::new(Client::new(endpoint).unwrap().with_timeout(Duration::from_millis(300)));
    let stop = Arc::new(AtomicBool::new(false));
    let first = tokio::spawn({
        let client = client.clone();
        async move {
            let start = Instant::now();
            assert_eq!(client.send(PING, 1).await, Err(Lost));
            start.elapsed()
        }
    });
    sleep(Duration::from_millis(50)).await;
    let load: Vec<_> = (0..3)
        .map(|_| {
            let (client, stop) = (client.clone(), stop.clone());
            tokio::spawn(async move {
                while !stop.load(SeqCst) {
                    for _ in 0..50 {
                        let _ = timeout(Duration::ZERO, client.send(PING, 1)).await; // Impatient callers.
                    }
                    tokio::task::yield_now().await;
                }
            })
        })
        .collect();
    let waited = timeout(Duration::from_secs(6), first).await;
    stop.store(true, SeqCst);
    for task in load {
        task.await.unwrap();
    }
    let waited = waited.expect("Still waiting after 6 s").unwrap();
    println!("waited {waited:?}");
    assert!(waited < Duration::from_millis(900), "{waited:?}");
}

struct Valkey {
    child: Child,
    folder: std::path::PathBuf,
}

impl Valkey {
    fn start(name: &str) -> Self {
        let folder = std::env::temp_dir().join(format!("gw-valkey-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let socket = folder.join("v.sock");
        let child = Command::new("valkey-server")
            .args(["--port", "0", "--save", "", "--unixsocket"])
            .arg(&socket)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        for _ in 0..200 {
            if std::os::unix::net::UnixStream::connect(&socket).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Self { child, folder }
    }

    fn client(&self) -> Client {
        Client::new(Endpoint::parse(&format!("unix://{}/v.sock", self.folder.display())).unwrap())
            .unwrap()
    }

    /// Cut every client, in the middle of whatever it is doing.
    fn cut(&self) {
        let command =
            b"*6\r\n$6\r\nCLIENT\r\n$4\r\nKILL\r\n$4\r\nTYPE\r\n$6\r\nnormal\r\n$6\r\nSKIPME\r\n$3\r\nyes\r\n";
        let mut stream =
            std::os::unix::net::UnixStream::connect(self.folder.join("v.sock")).unwrap();
        stream.write_all(command).unwrap();
        let mut reply = [0; 64];
        let _ = std::io::Read::read(&mut stream, &mut reply);
    }
}

impl Drop for Valkey {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

/// Four threads, three clients of one team, callers that vanish at any await, and connections
/// cut under load. Afterwards every unit is where it belongs and nothing is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs valkey-server"]
async fn every_unit_is_accounted_for() {
    let server = Arc::new(Valkey::start("stress"));
    let client = Arc::new(server.client());
    let today = UtcDay::at(system_clock()());
    provision_month(&*client, "s", &today.month()).await.unwrap();
    let errors = Arc::new(Mutex::new(vec![]));
    let sink = errors.clone();
    let options = Options {
        allowances: true,
        log: Arc::new(move |level, text| {
            if level == Level::Error {
                sink.lock().unwrap().push(text.to_string());
            }
        }),
        ..Options::default()
    };
    let store = ValkeyBudgets::new(client.clone(), "s", options).buffered();
    let limit = 1 << 40;
    let all: Vec<Arc<[Cap]>> = (0..3)
        .map(|i| {
            let cap = |scope: String| Cap {
                scope,
                daily: Some(Units(limit)),
                monthly: Some(Units(limit)),
            };
            [cap(format!("client:{i}")), cap("team:t".into())].into()
        })
        .collect();
    let spent = Arc::new(AtomicU64::new(0));
    let counts: Arc<[AtomicUsize; 3]> = Arc::default();
    let end = Instant::now() + Duration::from_secs(12);
    let tasks: Vec<_> = (0..96)
        .map(|task: usize| {
            let (store, caps) = (store.clone(), all[task % 3].clone());
            let (spent, counts) = (spent.clone(), counts.clone());
            tokio::spawn(async move {
                let give_up = || Duration::from_micros(rand::random_range(0..400));
                while Instant::now() < end {
                    let estimate = rand::random_range(0..1000);
                    let hold = Hold {
                        attempt: store.new_attempt(),
                        estimate: Units(estimate),
                        caps: caps.clone(),
                    };
                    let admitted = if rand::random_bool(0.1) {
                        timeout(give_up(), store.reserve(&hold))
                            .await
                            .unwrap_or(Err(StoreError::Unavailable))
                    } else {
                        store.reserve(&hold).await
                    };
                    let mut actual = 0;
                    match admitted {
                        Ok(true) => {
                            counts[0].fetch_add(1, SeqCst);
                            actual = rand::random_range(
                                0..=if rand::random_bool(0.05) { 3000 } else { estimate },
                            );
                            let slow = if rand::random_bool(0.001) {
                                6000
                            } else {
                                rand::random_range(0..5)
                            };
                            sleep(Duration::from_millis(slow)).await;
                            if rand::random_bool(0.03) {
                                let _ = store.leave_pending(&hold).await;
                            }
                        }
                        Err(StoreError::Unavailable) => drop(counts[1].fetch_add(1, SeqCst)),
                        other => panic!("{other:?}"),
                    }
                    let mut settled = false;
                    if rand::random_bool(0.1) {
                        settled = timeout(give_up(), store.settle(&hold, Units(actual))).await
                            == Ok(Ok(()));
                    }
                    while !settled {
                        settled = match store.settle(&hold, Units(actual)).await {
                            Ok(()) => true,
                            // Nothing was ever reserved.
                            Err(StoreError::Missing) => actual == 0,
                            Err(StoreError::Unavailable) => false,
                            other => panic!("{other:?}"),
                        };
                    }
                    spent.fetch_add(actual as u64, SeqCst);
                }
            })
        })
        .collect();
    let cutter = tokio::spawn({
        let (server, counts) = (server.clone(), counts.clone());
        async move {
            while Instant::now() < end {
                sleep(Duration::from_millis(300)).await;
                let server = server.clone();
                tokio::task::spawn_blocking(move || server.cut()).await.unwrap();
                counts[2].fetch_add(1, SeqCst);
            }
        }
    });
    for task in tasks {
        task.await.unwrap();
    }
    cutter.await.unwrap();
    store.close(Duration::from_secs(20)).await;
    let team = ["team:t".to_string()];
    let report = read_calendar_report(&*client, "s", today, &team, &team).await.unwrap();
    let balance = report.monthly[0].1.unwrap();
    println!(
        "admitted {}, uncertain {}, cuts {}, {balance:?}",
        counts[0].load(SeqCst),
        counts[1].load(SeqCst),
        counts[2].load(SeqCst)
    );
    assert_eq!(
        (balance.committed, balance.held, report.pending_attempts),
        (spent.load(SeqCst), 0, 0)
    );
    assert!(errors.lock().unwrap().is_empty(), "{:?}", errors.lock().unwrap());
}

/// Two gateways, or one before and after a restart, that disagree about a limit.
#[tokio::test]
#[ignore = "needs valkey-server"]
async fn a_changed_limit_changes_nothing() {
    let server = Valkey::start("limits");
    let client = Arc::new(server.client());
    provision_month(&*client, "s", &UtcDay::at(system_clock()()).month()).await.unwrap();
    let hold = |store: &ValkeyBudgets, limit| Hold {
        attempt: store.new_attempt(),
        estimate: Units(10),
        caps: [Cap { scope: "client:a".into(), daily: None, monthly: Some(Units(limit)) }].into(),
    };
    let (old, new) = (
        ValkeyBudgets::new(client.clone(), "s", Options::default()),
        ValkeyBudgets::new(client, "s", Options::default()),
    );
    let first = hold(&old, 100);
    assert_eq!(old.reserve(&first).await, Ok(true));
    assert_eq!(new.reserve(&hold(&new, 1000)).await, Err(StoreError::Unavailable));
    let changed = Hold { caps: hold(&new, 1000).caps, ..first.clone() };
    assert_eq!(new.settle(&changed, Units(5)).await, Err(StoreError::Unavailable));
    old.settle(&first, Units(5)).await.unwrap();
    let balance = old.balances(&first.caps).await.unwrap()[0].1;
    assert_eq!((balance.committed, balance.pending), (Units(5), Units(0)));
}
