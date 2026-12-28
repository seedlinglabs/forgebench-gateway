//! `measure KEYS...`: what a lookup costs, and what snapshots and changes cost with so many keys.
//! The publisher is in the same process and writes its text piece by piece.
#![allow(clippy::unwrap_used, missing_docs)]

use gw_grant_feed::{Feed, Grants, Limits, Listen, Options};
use gw_store_sqlite::{KeyRegistry, SqliteKeys};
use gw_types::{KeyStore, SystemClock};
use sha2::{Digest, Sha256};
use std::hint::black_box;
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn sha(i: usize) -> [u8; 32] {
    Sha256::digest(format!("synthetic-{i}")).into()
}
fn hex(digest: &[u8]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}
fn grant(i: usize) -> String {
    let more = if i.is_multiple_of(7) { ",\"/v1/messages\"" } else { "" };
    format!(
        r#"{{"digest":"{}","client_id":"client-{i:09}","models":["gpt-4o-mini","claude-sonnet","embed-small"],"operations":["/v1/chat/completions","/v1/responses","/v1/models"{more}],"expires_at":null}}"#,
        hex(&sha(i))
    )
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}
fn memory(field: &str) -> u64 {
    let text = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = text.lines().find(|line| line.starts_with(field)).unwrap();
    line.split_whitespace().nth(1).unwrap().parse::<u64>().unwrap() / 1024
}

fn send(
    at: &Path,
    grants: &Grants,
    method: &str,
    length: usize,
    body: impl FnOnce(&mut dyn Write),
) -> String {
    let mut stream = UnixStream::connect(at).unwrap();
    let state = grants.status().state;
    let mut out = BufWriter::with_capacity(1 << 16, &mut stream);
    write!(
        out,
        "{method} /v1/grants HTTP/1.1\r\nif-match: {state}\r\ncontent-length: {length}\r\n\r\n"
    )
    .unwrap();
    body(&mut out);
    out.flush().unwrap();
    drop(out);
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    answer
}

fn snapshot(at: &Path, grants: &Grants, keys: usize, revision: u64) {
    let head = format!(r#"{{"revision":{revision},"issued_at":{},"grants":["#, now());
    let short = grant(1).len();
    let long = keys.div_ceil(7);
    let length =
        head.len() + keys * short + long * (grant(0).len() - short) + keys.saturating_sub(1) + 2;
    send(at, grants, "PUT", length, |out| {
        out.write_all(head.as_bytes()).unwrap();
        for i in 0..keys {
            if i > 0 {
                out.write_all(b",").unwrap();
            }
            out.write_all(grant(i).as_bytes()).unwrap();
        }
        out.write_all(b"]}").unwrap();
    });
}

fn change(at: &Path, grants: &Grants, lists: &str) {
    let base = grants.status().revision.unwrap();
    let body = format!(r#"{{"base":{base},"revision":{},"issued_at":{}{lists}}}"#, base + 1, now());
    send(at, grants, "PATCH", body.len(), |out| out.write_all(body.as_bytes()).unwrap());
}

/// Nanoseconds of each lookup by one thread that never rests, and the gaps between them.
fn watch(grants: &Grants, keys: usize, work: impl FnOnce()) -> Vec<u32> {
    let stop = AtomicBool::new(false);
    let digests: Vec<_> = (0..1000).map(|i| sha(i * keys.max(1000) / 1000)).collect();
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let (mut times, mut last) = (Vec::with_capacity(40_000_000), Instant::now());
            for digest in digests.iter().cycle() {
                black_box(ready(grants, digest));
                let now = Instant::now();
                if times.len() < 40_000_000 {
                    times.push((now - last).as_nanos() as u32);
                }
                last = now;
                if stop.load(SeqCst) {
                    break;
                }
            }
            times.sort_unstable();
            times
        });
        work();
        stop.store(true, SeqCst);
        reader.join().unwrap()
    })
}

fn ready(grants: &Grants, digest: &[u8; 32]) -> bool {
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    matches!(grants.lookup(digest).as_mut().poll(&mut context), std::task::Poll::Ready(Ok(Some(_))))
}

fn show(name: &str, times: &[u32]) {
    let at = |share: f64| f64::from(times[(times.len() as f64 * share) as usize]) / 1000.0;
    let over = times.iter().filter(|t| **t > 1_000_000).count();
    println!(
        "  {name:28} n {:>9} p50 {:.2} p99 {:.2} p99.99 {:.1} max {:.0} us, {over} above 1 ms",
        times.len(),
        at(0.5),
        at(0.99),
        at(0.9999),
        f64::from(times[times.len() - 1]) / 1000.0
    );
}

fn sqlite(root: &Path, keys: usize) {
    let path = root.join(format!("keys-{keys}.db"));
    KeyRegistry::open(&path, true).unwrap();
    let mut db = rusqlite::Connection::open(&path).unwrap();
    let tx = db.transaction().unwrap();
    for i in 0..keys {
        tx.execute(
            "INSERT INTO client_keys VALUES (?1, ?2, ?3, ?4, ?5, NULL, 0)",
            rusqlite::params![
                format!("{i:032x}"),
                sha(i),
                format!("client-{i:09}"),
                r#"["gpt-4o-mini", "claude-sonnet", "embed-small"]"#,
                r#"["/v1/chat/completions", "/v1/responses", "/v1/models"]"#
            ],
        )
        .unwrap();
    }
    tx.commit().unwrap();
    drop(db);
    let store = SqliteKeys::open(&path, false).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).build().unwrap();
    let digests: Vec<_> = (0..1000).map(|i| sha(i * keys / 1000)).collect();
    runtime.block_on(async {
        for (name, rounds) in [("first lookup", 1), ("known key", 100)] {
            let begun = Instant::now();
            for _ in 0..rounds {
                for digest in &digests {
                    assert!(store.lookup(digest).await.unwrap().is_some());
                }
            }
            println!(
                "  sqlite, {name}: {:.2} us",
                begun.elapsed().as_secs_f64() * 1e6 / (rounds * 1000) as f64
            );
        }
    });
}

fn main() {
    let root = std::env::temp_dir().join(format!("gw-measure-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    for keys in std::env::args().skip(1).map(|text| text.parse::<usize>().unwrap()) {
        println!("{keys} keys");
        let at = root.join("feed.sock");
        let options = Options {
            listen: Listen::Unix(at.clone()),
            token: None,
            lease_seconds: 600,
            limits: Limits::default(),
        };
        let feed = Feed::open(options, Arc::new(SystemClock::new()), Arc::new(|_| ())).unwrap();
        let grants = feed.grants();
        let running = feed.start(Arc::new(|_| ())).unwrap();
        let before = memory("VmRSS");
        let begun = Instant::now();
        snapshot(&at, &grants, keys, 1);
        let first = begun.elapsed();
        std::thread::sleep(Duration::from_millis(500));
        let one = memory("VmRSS");
        let begun = Instant::now();
        snapshot(&at, &grants, keys, 2);
        let second = begun.elapsed();
        std::thread::sleep(Duration::from_millis(500));
        println!(
            "  snapshot {:.0} then {:.0} ms with its publisher, memory {before} -> {one} -> {} MiB, peak {} MiB",
            first.as_secs_f64() * 1e3,
            second.as_secs_f64() * 1e3,
            memory("VmRSS"),
            memory("VmHWM")
        );
        let digests: Vec<_> = (0..1000).map(|i| sha(i * keys / 1000)).collect();
        let begun = Instant::now();
        for _ in 0..1000 {
            for digest in &digests {
                assert!(ready(&grants, digest));
            }
        }
        println!("  feed lookup: {:.3} us", begun.elapsed().as_secs_f64());
        let mut each = Vec::new();
        for i in 0..500 {
            let begun = Instant::now();
            change(&at, &grants, &format!(r#","revoke":["{}"]"#, hex(&sha(i))));
            each.push(begun.elapsed());
            assert!(!ready(&grants, &sha(i)));
        }
        each.sort_unstable();
        println!(
            "  revoke one, to the answer: p50 {:?} p99 {:?} max {:?}",
            each[250], each[494], each[499]
        );
        let list: Vec<_> =
            (500..keys.min(100_500)).map(|i| format!("\"{}\"", hex(&sha(i)))).collect();
        let begun = Instant::now();
        change(&at, &grants, &format!(r#","revoke":[{}]"#, list.join(",")));
        println!("  revoke {} in one: {:?}", list.len(), begun.elapsed());
        // The same work twice, for these grants and for those of another feed. What differs is the
        // effect of the exchange itself. The rest is the noise of a shared machine.
        let other_at = root.join("other.sock");
        let options = Options {
            listen: Listen::Unix(other_at.clone()),
            token: None,
            lease_seconds: 600,
            limits: Limits::default(),
        };
        let other = Feed::open(options, Arc::new(SystemClock::new()), Arc::new(|_| ())).unwrap();
        let other_grants = other.grants();
        let other = other.start(Arc::new(|_| ())).unwrap();
        snapshot(&at, &grants, keys, 1_000_000);
        snapshot(&other_at, &other_grants, keys, 1_000_000);
        show("nothing else", &watch(&grants, keys, || std::thread::sleep(Duration::from_secs(2))));
        for round in 0..2 {
            for (name, at, sent) in
                [("elsewhere", &other_at, &other_grants), ("here", &at, &grants)]
            {
                show(
                    &format!("{round} snapshots {name}"),
                    &watch(&grants, keys, || {
                        let begun = Instant::now();
                        while begun.elapsed() < Duration::from_secs(4) {
                            snapshot(at, sent, keys, sent.status().revision.unwrap() + 1);
                        }
                    }),
                );
                show(
                    &format!("{round} changes {name}"),
                    &watch(&grants, keys, || {
                        let begun = Instant::now();
                        let mut i = 0;
                        while begun.elapsed() < Duration::from_secs(2) {
                            let key = hex(&sha(i % keys));
                            change(at, sent, &format!(r#","revoke":["{key}"]"#));
                            change(at, sent, &format!(r#","add":[{}]"#, grant(i % keys)));
                            i += 1;
                        }
                    }),
                );
            }
        }
        drop(other);
        drop(running);
        if (1000..=100_000).contains(&keys) {
            sqlite(&root, keys);
        }
    }
    std::fs::remove_dir_all(&root).unwrap();
}
