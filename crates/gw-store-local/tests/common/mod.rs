//! What the differential tests share: the Python process, a fake clock, random numbers.
#![allow(dead_code)]

use gw_types::{Bounds, Clock, MinuteAnswer, StoreError};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct Oracle {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl Oracle {
    pub fn start() -> Self {
        let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/oracle.py");
        let mut child = Command::new("python3")
            .arg(script)
            .env("PYTHONPATH", std::env::var("PYTHONPATH").unwrap_or("/p/src".into()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take();
        let output = BufReader::new(child.stdout.take().unwrap());
        Self { child, input, output }
    }

    pub fn send(&mut self, command: &Value) {
        writeln!(self.input.as_mut().unwrap(), "{command}").unwrap();
    }

    pub fn receive(&mut self) -> Value {
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("the Python process stopped"))
    }

    pub fn ask(&mut self, command: Value) -> Value {
        self.send(&command);
        self.receive()
    }

    pub fn time(&mut self, clock: &FakeClock) {
        self.ask(json!({"op": "time", "mono": clock.mono().as_secs_f64(), "wall": clock.wall()}));
    }
}

impl Drop for Oracle {
    fn drop(&mut self) {
        self.input = None;
        let _ = self.child.wait();
    }
}

pub struct FakeClock(Mutex<(Duration, f64)>);

impl FakeClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new((Duration::from_nanos(123_456_789), 1_790_000_000.123_456))))
    }
    pub fn pass(&self, nanos: u64) {
        let mut now = self.0.lock().unwrap();
        now.0 += Duration::from_nanos(nanos);
        now.1 += nanos as f64 / 1e9;
    }
    /// The wall clock is corrected. The other never goes back.
    pub fn step_wall(&self, seconds: f64) {
        self.0.lock().unwrap().1 += seconds;
    }
}

impl Clock for FakeClock {
    fn mono(&self) -> Duration {
        self.0.lock().unwrap().0
    }
    fn wall(&self) -> f64 {
        self.0.lock().unwrap().1
    }
}

/// SplitMix64.
pub struct Random(pub u64);

impl Random {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, end: u64) -> u64 {
        self.next() % end
    }
    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
    /// Mostly short waits, sometimes to or near the end of a minute.
    pub fn wait(&mut self) -> u64 {
        match self.below(12) {
            0 => 60_000_000_000,
            1 => 59_999_999_999,
            2 => self.below(70_000_000_000),
            3 => 1,
            4..=6 => self.below(15) * 1_000_000_000,
            _ => self.below(3_000_000_000),
        }
    }
}

/// `STEPS` in the environment, or this many.
pub fn steps(default: u64) -> u64 {
    std::env::var("STEPS").ok().and_then(|text| text.parse().ok()).unwrap_or(default)
}

/// A private directory in memory, so that `synchronous=EXTRA` costs nothing.
pub struct Directory(pub PathBuf);

impl Directory {
    pub fn new(name: &str) -> Self {
        use std::os::unix::fs::DirBuilderExt;
        let path = PathBuf::from(format!("/dev/shm/gw-store-local-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    pub fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A store's answer in the oracle's form.
pub fn answer_json(answer: &Result<MinuteAnswer, StoreError>, asked: u64) -> Value {
    let (status, retry, windows) = match answer {
        Ok(MinuteAnswer::Held { windows, .. }) => (200, None, windows),
        Ok(MinuteAnswer::Refused { retry_after, windows }) => (429, *retry_after, windows),
        Err(StoreError::Missing) => return json!({"status": 403}),
        Err(_) => return json!({"status": 503}),
    };
    let mut headers = gw_store_local::RateHeaders::default();
    headers.record(answer.as_ref().unwrap(), asked);
    let windows: Vec<_> =
        windows.iter().map(|w| json!([w.bounds.rpm, w.bounds.tpm, w.requests, w.tokens])).collect();
    json!({
        "status": status,
        "retry": retry.map(|seconds| seconds.to_string()),
        "windows": windows,
        "headers": headers.render(status).into_iter().collect::<BTreeMap<_, _>>(),
    })
}

/// Python checks in-process windows in the order of their addresses.
pub fn sort_windows(answer: &mut Value) {
    if let Some(windows) = answer.get_mut("windows").and_then(Value::as_array_mut) {
        windows.sort_by_key(Value::to_string);
    }
}

pub fn random_bounds(random: &mut Random) -> Bounds {
    let rpm = 1 + random.below(12);
    let tpm = match random.below(10) {
        0 => u64::MAX,
        1 => 1,
        _ => 1 + random.below(2_000),
    };
    match random.below(3) {
        0 => Bounds { rpm: Some(rpm), tpm: None },
        1 => Bounds { rpm: None, tpm: Some(tpm) },
        _ => Bounds { rpm: Some(rpm), tpm: Some(tpm) },
    }
}

pub fn random_tokens(random: &mut Random) -> u64 {
    match random.below(40) {
        0 => u64::MAX,
        1 => u64::MAX / 2,
        2..=6 => 0,
        7..=10 => random.below(2_500),
        _ => random.below(300),
    }
}

/// The last name belongs to nobody. Some need escapes in JSON.
pub const CLIENTS: [&str; 7] =
    ["a", "b", "caf\u{e9} \"x\"\\", "\u{1f600}\u{7f}\n", "\u{ffff}", "z z", "nobody"];
pub const TEAMS: [&str; 3] = ["a", "t\u{fc}", "\u{10000}"];
pub const ALIASES: [&str; 3] = ["chat", "embed\t", "other"];

pub fn random_limits(random: &mut Random) -> gw_store_local::MinuteLimits {
    let mut limits = gw_store_local::MinuteLimits::default();
    let shape = random.below(5);
    let known = &CLIENTS[..6];
    if shape != 0 {
        let mut clients = BTreeMap::new();
        for id in known {
            if random.chance(80) {
                clients.insert(id.to_string(), random_bounds(random));
                for alias in ALIASES {
                    if random.chance(25) {
                        limits
                            .client_models
                            .insert((id.to_string(), alias.into()), random_bounds(random));
                    }
                }
            }
        }
        limits.clients = Some(clients);
    }
    if shape < 3 {
        let mut teams = BTreeMap::new();
        for id in TEAMS {
            teams.insert(id.to_string(), random_bounds(random));
            for alias in ALIASES {
                if random.chance(25) {
                    limits.team_models.insert((id.into(), alias.into()), random_bounds(random));
                }
            }
        }
        limits.teams = Some(teams);
        limits.membership.insert(known[0].into(), TEAMS[0].into());
        for id in &known[1..] {
            if random.chance(85) {
                limits.membership.insert(id.to_string(), random.pick(&TEAMS).to_string());
            }
        }
    }
    limits
}

/// The oracle's command that builds the same limits.
pub fn limits_json(limits: &gw_store_local::MinuteLimits, store: &str, path: Value) -> Value {
    let owners = |map: &Option<BTreeMap<String, Bounds>>| {
        map.as_ref()
            .map(|map| map.iter().map(|(id, b)| json!([id, b.rpm, b.tpm])).collect::<Vec<_>>())
    };
    let models = |map: &BTreeMap<(String, String), Bounds>| {
        map.iter().map(|((id, alias), b)| json!([id, alias, b.rpm, b.tpm])).collect::<Vec<_>>()
    };
    json!({
        "op": "minutes", "store": store, "path": path,
        "clients": owners(&limits.clients), "client_models": models(&limits.client_models),
        "teams": owners(&limits.teams), "team_models": models(&limits.team_models),
        "membership": limits.membership,
    })
}

/// Stops a store's worker inside its next transaction, where it reads the clock.
pub struct GateClock {
    state: Mutex<Gate>,
    changed: std::sync::Condvar,
}

#[derive(PartialEq)]
enum Gate {
    Open,
    Armed,
    Stopped,
}

impl GateClock {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(Gate::Open), changed: std::sync::Condvar::new() })
    }
    /// The next reading waits for `open`.
    pub fn arm(&self) {
        *self.state.lock().unwrap() = Gate::Armed;
    }
    pub fn wait_until_stopped(&self) {
        let state = self.state.lock().unwrap();
        drop(self.changed.wait_while(state, |state| *state != Gate::Stopped).unwrap());
    }
    pub fn open(&self) {
        *self.state.lock().unwrap() = Gate::Open;
        self.changed.notify_all();
    }
}

impl Clock for GateClock {
    fn mono(&self) -> Duration {
        Duration::ZERO
    }
    fn wall(&self) -> f64 {
        let mut state = self.state.lock().unwrap();
        if *state == Gate::Armed {
            *state = Gate::Stopped;
            self.changed.notify_all();
        }
        drop(self.changed.wait_while(state, |state| *state == Gate::Stopped).unwrap());
        1_790_000_000.0
    }
}

/// When a caller gives up on a call it has started.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Leave {
    /// Before the worker took the job.
    Queued,
    /// While the worker is inside the transaction.
    Working,
    /// After the worker answered, before the caller looked.
    Answered,
}

/// Start `call` and drop it at exactly that point. The worker is then still stopped, except
/// after `Answered`, so a later call can be queued before `gate.open()`. `blocker` is any
/// other call to the same store, and only `Queued` uses it.
pub fn abandon<T, B>(
    gate: &GateClock,
    leave: Leave,
    blocker: impl Future<Output = B>,
    call: impl Future<Output = T>,
) {
    struct Woken(std::sync::mpsc::SyncSender<()>);
    impl std::task::Wake for Woken {
        fn wake(self: Arc<Self>) {
            let _ = self.0.try_send(());
        }
    }
    let (woken, wait) = std::sync::mpsc::sync_channel(1);
    let waker = Arc::new(Woken(woken)).into();
    let mut context = std::task::Context::from_waker(&waker);
    let mut call = Box::pin(call);
    gate.arm();
    if leave == Leave::Queued {
        // Alive until the worker has it, or the worker would skip it.
        let mut blocker = Box::pin(blocker);
        start(&mut blocker);
        gate.wait_until_stopped();
    }
    assert!(call.as_mut().poll(&mut context).is_pending());
    if leave != Leave::Queued {
        gate.wait_until_stopped();
    }
    if leave == Leave::Answered {
        gate.open();
        wait.recv().unwrap();
    }
    drop(call);
}

/// Poll once, which queues the job.
pub fn start<F: Future>(call: &mut std::pin::Pin<Box<F>>) {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(call.as_mut().poll(&mut context).is_pending());
}
