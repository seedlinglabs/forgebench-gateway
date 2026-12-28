//! The limit on the memory of all request bodies, over real sockets: refused before the body is
//! read, with nothing held, and with all the room back afterwards.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

use gw_http_client::{Client, Options, Trust};
use gw_http_server::{Config as Http, Server, Stop};
use gw_server::{Extras, Reroute, build};
use gw_store_sqlite::{ClientAccess, KeyRegistry};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::time::timeout;

const MIB: usize = 1 << 20;
const REPLY: &str = r#"{"id":"c","object":"chat.completion","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
const EVENT: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}"#;
const LAST: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
const USAGE: &str = r#"{"id":"c","object":"chat.completion.chunk","created":1,"model":"gpt-4o-mini","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;

struct Lab {
    root: PathBuf,
    address: SocketAddr,
    /// Lets the provider finish what it holds back.
    open: watch::Sender<bool>,
    stop: watch::Sender<Stop>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Answers every request once its whole body is there. Then it begins a stream at once, but ends it,
/// and answers a call with `"n":1`, only when `open` says so.
async fn provider(listener: TcpListener, open: watch::Receiver<bool>) {
    while let Ok((mut stream, _)) = listener.accept().await {
        let mut open = open.clone();
        tokio::spawn(async move {
            while let Some((head, mut got)) = head(&mut stream).await {
                let length = head.lines().find_map(|l| l.strip_prefix("content-length: "));
                let length: usize = length.unwrap().parse().unwrap();
                while got.len() < length {
                    if stream.read_buf(&mut got).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                let asks = |text: &[u8]| memchr::memmem::find(&got, text).is_some();
                if asks(br#""stream":true"#) {
                    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
                    let first = format!("{head}data: {EVENT}\n\ndata: {EVENT}\n\n");
                    stream.write_all(first.as_bytes()).await.unwrap();
                    let _ = open.wait_for(|open| *open).await;
                    let last = format!("data: {LAST}\n\ndata: {USAGE}\n\ndata: [DONE]\n\n");
                    let _ = stream.write_all(last.as_bytes()).await;
                    return;
                }
                if asks(br#""n":1"#) {
                    let _ = open.wait_for(|open| *open).await;
                }
                let head = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: ";
                let reply = format!("{head}{}\r\n\r\n{REPLY}", REPLY.len());
                stream.write_all(reply.as_bytes()).await.unwrap();
            }
        });
    }
}

/// The head, and what came after it.
async fn head(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let mut all = Vec::new();
    loop {
        if let Some(at) = memchr::memmem::find(&all, b"\r\n\r\n") {
            let rest = all.split_off(at + 4);
            return Some((String::from_utf8(all).unwrap().to_lowercase(), rest));
        }
        if stream.read_buf(&mut all).await.unwrap_or(0) == 0 {
            return None;
        }
    }
}

fn private(path: &Path, mode: u32) {
    std::fs::set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
}

async fn lab(name: &str) -> Lab {
    let root = std::env::temp_dir().join(format!("gw-memory-{name}-{}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    private(&root, 0o700);
    let registry = KeyRegistry::open(&root.join("keys.db"), true).unwrap();
    for client in ["a", "b", "c"] {
        let access = ClientAccess {
            client_id: client.into(),
            models: ["m".to_owned()].into(),
            operations: Some(["/v1/chat/completions".to_owned()].into()),
            expires_at: None,
        };
        registry.register(&format!("key-{client}"), &access).unwrap();
    }
    let cap = r#"{"daily":1000000000,"monthly":1000000000}"#;
    let policy = format!(
        r#"{{"version":1,"key_db":"{0}/keys.db","budget_db":"{0}/budget.db","client_budgets":{{"a":{cap},"b":{cap},"c":{cap}}},"model_prices":{{"openai":{{"gpt-4o-mini":{{"text":{{"input_per_token":1,"output_per_token":1,"reserve_max_output":true}}}}}}}}}}"#,
        root.display()
    );
    let file = root.join("policy.json");
    std::fs::write(&file, policy).unwrap();
    private(&file, 0o600);
    let env = HashMap::from([
        ("FORGEBENCH_GATEWAY_POLICY", file.to_string_lossy().into_owned()),
        ("FORGEBENCH_GATEWAY_MODELS", r#"{"m":"openai/gpt-4o-mini"}"#.to_owned()),
        ("OPENAI_API_KEY", "provider-key".to_owned()),
    ]);
    let config = gw_policy_config::load(&|name| env.get(name).cloned()).unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", upstream.local_addr().unwrap());
    let (open, opened) = watch::channel(false);
    tokio::spawn(provider(upstream, opened));
    let client = Client::new(Options::new(Trust::empty())).unwrap();
    let extras = Extras {
        client: Some(Arc::new(Reroute::new(Arc::new(client), &url))),
        max_body: 4 * MIB as u64,
        body_memory: (Some(8 * MIB as u64), Some(4 * MIB as u64)),
        ..Extras::default()
    };
    let app = build(config, extras).unwrap();
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), Http::default()).unwrap();
    let address = server.address();
    let (stop, stopped) = watch::channel(Stop::No);
    tokio::spawn(async move { server.serve(Arc::new(app), stopped).await });
    Lab { root, address, open, stop }
}

fn body(size: usize) -> Vec<u8> {
    let start = r#"{"model":"m","max_tokens":5,"messages":[{"role":"user","content":""#;
    let fill = "x".repeat(size - start.len() - 4);
    format!("{start}{fill}\"}}]}}").into_bytes()
}

impl Lab {
    async fn begin(&self, client: &str, length: &str) -> TcpStream {
        let mut stream = TcpStream::connect(self.address).await.unwrap();
        let head = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nhost: x\r\nauthorization: Bearer key-{client}\r\n{length}\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream
    }

    async fn sized(&self, client: &str, size: usize) -> TcpStream {
        self.begin(client, &format!("content-length: {size}")).await
    }

    /// The balances and the holds that are still open.
    fn holds(&self) -> (usize, usize) {
        let db = rusqlite::Connection::open(self.root.join("budget.db")).unwrap();
        let count = |sql: &str| db.query_row(sql, [], |row| row.get(0)).unwrap();
        (
            count("SELECT COUNT(DISTINCT attempt) FROM budget_attempts"),
            count("SELECT COUNT(DISTINCT attempt) FROM budget_attempts WHERE actual IS NULL"),
        )
    }
}

async fn answer(stream: &mut TcpStream) -> String {
    let (head, _) = timeout(Duration::from_secs(10), head(stream)).await.unwrap().unwrap();
    head
}

#[tokio::test(flavor = "multi_thread")]
async fn a_body_without_room_is_refused_before_it_is_read() {
    let lab = lab("refuse").await;
    // Two customers have announced 7 of the 8 MiB. Of these, not one byte has been sent.
    let size = 7 * MIB / 2;
    let (mut a, mut b) = (lab.sized("a", size).await, lab.sized("b", size).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let refused = |head: &str, status: &str| {
        assert!(head.starts_with(&format!("http/1.1 {status} ")), "{head}");
        assert!(head.contains("retry-after: 1\r\n"), "{head}");
    };
    // No body byte leaves this test before the refusal comes.
    refused(&answer(&mut lab.sized("a", MIB).await).await, "429");
    refused(&answer(&mut lab.sized("c", 2 * MIB).await).await, "503");
    let chunked = "transfer-encoding: chunked\r\nexpect: 100-continue";
    let mut c = lab.begin("c", chunked).await;
    assert!(answer(&mut c).await.starts_with("http/1.1 100 "));
    // The first MiB fits. What comes after it doesn't.
    let piece = vec![b' '; 1300 << 10];
    let mut sent = format!("{:x}\r\n", piece.len()).into_bytes();
    sent.extend_from_slice(&piece);
    let _ = c.write_all(&sent).await;
    refused(&answer(&mut c).await, "503");
    // Small requests still pass.
    let small = body(1000);
    let mut c = lab.sized("c", small.len()).await;
    c.write_all(&small).await.unwrap();
    assert!(answer(&mut c).await.starts_with("http/1.1 200 "));
    assert_eq!(lab.holds(), (1, 0));
    // Whoever was let in finishes.
    let large = body(size);
    for stream in [&mut a, &mut b] {
        stream.write_all(&large).await.unwrap();
        let head = answer(stream).await;
        assert!(head.starts_with("http/1.1 200 "), "{head}");
    }
    assert_eq!(lab.holds(), (3, 0));
    let _ = lab.stop.send(Stop::Now);
}

#[tokio::test(flavor = "multi_thread")]
async fn all_room_comes_back() {
    let lab = lab("return").await;
    let large = body(3 * MIB);
    // Clients that leave half way, bodies that aren't JSON, and lists that need far more memory
    // than their text. With a leak, any of them would lock the customer out.
    let mut zeros =
        br#"{"model":"m","max_tokens":5,"messages":[{"role":"user","content":"x"}],"a":[0"#
            .to_vec();
    zeros.extend(b",0".repeat(MIB / 2));
    zeros.extend(b"]}");
    for _ in 0..5 {
        let mut gone = lab.sized("a", large.len()).await;
        gone.write_all(&large[..MIB]).await.unwrap();
        drop(gone);
        tokio::time::sleep(Duration::from_millis(100)).await;
        for (text, status) in [(&large[1..], "400"), (&zeros[..], "413"), (&large[..], "200")] {
            let mut stream = lab.sized("a", text.len()).await;
            stream.write_all(text).await.unwrap();
            let head = answer(&mut stream).await;
            assert!(head.starts_with(&format!("http/1.1 {status} ")), "{head}");
            // The room is free before the client can know that, or a moment later.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert_eq!(lab.holds(), (5, 0));
    let _ = lab.stop.send(Stop::Now);
}

/// Many small values take far more memory as a tree than as text, and the tree lives as long as
/// the call.
#[tokio::test(flavor = "multi_thread")]
async fn the_tree_of_a_body_counts_too() {
    let lab = lab("tree").await;
    let parts = [r#"{"type":"text","text":"x"}"#; 13_000].join(",");
    let start = r#"{"model":"m","n":1,"max_tokens":5,"messages":[{"role":"user","content":"#;
    let many = format!("{start}[{parts}]}}]}}");
    // A third of a MiB of text, and 39,000 values.
    assert!(many.len() < MIB / 2);
    let mut a = lab.sized("a", many.len()).await;
    a.write_all(many.as_bytes()).await.unwrap();
    while lab.holds().0 == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // With its tree there is no room for 2 MiB more. With its text alone there would be.
    let head = answer(&mut lab.sized("a", 2 * MIB).await).await;
    assert!(head.starts_with("http/1.1 429 "), "{head}");
    lab.open.send_replace(true);
    assert!(answer(&mut a).await.starts_with("http/1.1 200 "));
    let _ = lab.stop.send(Stop::Now);
}

/// A stream can run for many minutes. Its request is no use any more once the provider has it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_gives_its_room_back_at_once() {
    let lab = lab("stream").await;
    let large = String::from_utf8(body(3 * MIB)).unwrap();
    let large = large.replacen('{', r#"{"stream":true,"#, 1);
    let mut a = lab.sized("a", large.len()).await;
    a.write_all(large.as_bytes()).await.unwrap();
    assert!(answer(&mut a).await.starts_with("http/1.1 200 "));
    // The stream is still open. 3 MiB more are over this client's share only if it still counts.
    let next = body(3 * MIB);
    let mut b = lab.sized("a", next.len()).await;
    b.write_all(&next).await.unwrap();
    let head = answer(&mut b).await;
    assert!(head.starts_with("http/1.1 200 "), "{head}");
    assert_eq!(lab.holds(), (2, 1));
    lab.open.send_replace(true);
    let mut rest = Vec::new();
    timeout(Duration::from_secs(10), async {
        while !rest.ends_with(b"\r\n0\r\n\r\n") {
            assert_ne!(a.read_buf(&mut rest).await.unwrap(), 0);
        }
    })
    .await
    .unwrap();
    assert_eq!(lab.holds(), (2, 0));
    let _ = lab.stop.send(Stop::Now);
}
