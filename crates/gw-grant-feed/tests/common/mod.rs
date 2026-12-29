//! A feed on a socket of its own, a clock to turn, and a publisher that may misbehave.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, dead_code, missing_docs)]

use gw_grant_feed::{Feed, Grants, Limits, Listen, Options, Running};
use gw_types::{Caller, Clock, KeyStore, Secret, StoreError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const NOW: u64 = 2_000_000_000;
pub const TOKEN: &str = "synthetic-feed-token-0123456789abcdef";

/// Milliseconds.
pub struct Hands {
    pub mono: AtomicU64,
    pub wall: AtomicU64,
}
impl Clock for Hands {
    fn mono(&self) -> Duration {
        Duration::from_millis(self.mono.load(SeqCst))
    }
    fn wall(&self) -> f64 {
        self.wall.load(SeqCst) as f64 / 1000.0
    }
}
impl Hands {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { mono: 5_000.into(), wall: (NOW * 1000 + 500).into() })
    }
    pub fn pass(&self, ms: u64) {
        self.mono.fetch_add(ms, SeqCst);
        self.wall.fetch_add(ms, SeqCst);
    }
    pub fn step(&self, ms: i64) {
        self.wall.store(self.wall.load(SeqCst).checked_add_signed(ms).unwrap(), SeqCst);
    }
}

pub fn root() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!("gw-grant-feed-{}-{}", std::process::id(), NEXT.fetch_add(1, SeqCst));
    let root = std::env::temp_dir().join(name);
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    root
}

pub fn sha(key: &str) -> [u8; 32] {
    Sha256::digest(key).into()
}
pub fn hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}
pub fn grant(key: &str, client: &str) -> Value {
    json!({"digest": hex(&sha(key)), "client_id": client, "models": ["m"], "operations": ["/v1/chat/completions"]})
}

pub struct Lab {
    pub root: PathBuf,
    pub clock: Arc<Hands>,
    pub grants: Arc<Grants>,
    pub ready: Arc<AtomicBool>,
    pub log: Arc<Mutex<Vec<String>>>,
    pub running: Option<Running>,
}
impl Drop for Lab {
    fn drop(&mut self) {
        self.running.take();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub fn quick() -> Limits {
    Limits {
        head: Duration::from_millis(400),
        idle: Duration::from_millis(400),
        total: Duration::from_millis(1500),
        ..Limits::default()
    }
}

impl Lab {
    pub fn new() -> Self {
        Self::with(quick(), None, Hands::new())
    }
    pub fn with(limits: Limits, token: Option<&str>, clock: Arc<Hands>) -> Self {
        let root = root();
        let options = Options {
            listen: Listen::Unix(root.join("feed.sock")),
            token: token.map(Secret::new),
            lease_seconds: 7,
            limits,
        };
        let log = Arc::new(Mutex::new(Vec::new()));
        let lines = log.clone();
        let feed = Feed::open(
            options,
            clock.clone(),
            Arc::new(move |line| lines.lock().unwrap().push(line.to_owned())),
        );
        let feed = feed.unwrap();
        let (grants, ready) = (feed.grants(), Arc::new(AtomicBool::new(true)));
        let flag = ready.clone();
        let running = feed.start(Arc::new(move |now| flag.store(now, SeqCst))).unwrap();
        Self { root, clock, grants, ready, log, running: Some(running) }
    }
    pub fn connect(&self) -> UnixStream {
        UnixStream::connect(self.root.join("feed.sock")).unwrap()
    }
    pub fn now(&self) -> u64 {
        self.clock.wall.load(SeqCst) / 1000
    }
    pub fn state(&self) -> String {
        self.grants.status().state
    }
    pub fn send(&self, method: &str, state: &str, body: &Value) -> (u16, Value) {
        ask(&mut self.connect(), &request(method, state, &body.to_string()))
    }
    pub fn put(&self, revision: u64, grants: &[Value]) -> (u16, Value) {
        let body = json!({"revision": revision, "issued_at": self.now(), "grants": grants});
        self.send("PUT", &self.state(), &body)
    }
    pub fn patch(&self, base: u64, revision: u64, lists: Value) -> (u16, Value) {
        self.send("PATCH", &self.state(), &self.message(base, revision, lists))
    }
    pub fn message(&self, base: u64, revision: u64, mut lists: Value) -> Value {
        let fields = lists.as_object_mut().unwrap();
        fields.insert("base".into(), base.into());
        fields.insert("revision".into(), revision.into());
        fields.insert("issued_at".into(), self.now().into());
        lists
    }
    pub fn look(&self, key: &str) -> Result<Option<Caller>, StoreError> {
        look(&self.grants, &sha(key))
    }
    /// 200, 401 or 503, as the gateway would answer.
    pub fn status(&self, key: &str) -> u16 {
        match self.look(key) {
            Ok(Some(_)) => 200,
            Ok(None) => 401,
            Err(_) => 503,
        }
    }
}

pub fn look(grants: &Grants, digest: &[u8; 32]) -> Result<Option<Caller>, StoreError> {
    let mut lookup = grants.lookup(digest);
    match lookup.as_mut().poll(&mut std::task::Context::from_waker(std::task::Waker::noop())) {
        std::task::Poll::Ready(answer) => answer,
        std::task::Poll::Pending => panic!("a lookup waited"),
    }
}

pub fn request(method: &str, state: &str, body: &str) -> Vec<u8> {
    let head = format!(
        "{method} /v1/grants HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {TOKEN}\r\nif-match: \"{state}\"\r\ncontent-length: {}\r\n\r\n",
        body.len()
    );
    [head.as_bytes(), body.as_bytes()].concat()
}

pub fn ask(stream: &mut (impl Read + Write), raw: &[u8]) -> (u16, Value) {
    let _ = stream.write_all(raw);
    answer(stream).expect("an answer")
}

pub fn answer(stream: &mut impl Read) -> Option<(u16, Value)> {
    let mut out = Vec::new();
    let _ = stream.read_to_end(&mut out);
    let text = String::from_utf8(out).unwrap();
    let text = text.strip_prefix("HTTP/1.1 100 Continue\r\n\r\n").unwrap_or(&text);
    let (head, body) = text.split_once("\r\n\r\n")?;
    Some((head[9..12].parse().unwrap(), serde_json::from_str(body).unwrap()))
}
