//! The shared connection against a small in-process server. Follows `test_valkey_pipeline.py`.
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gw_store_valkey_money::{Client, Endpoint, Lost, Reply, Transport};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::time::{sleep, timeout};

/// Replies to `*1` commands with their own text. `AUTH` gets `+OK` while `handshake` is set.
struct Server {
    port: u16,
    connections: AtomicUsize,
    ran: Mutex<Vec<Vec<u8>>>,
    handshake: AtomicBool,
    replies: AtomicBool,
    reading: watch::Sender<bool>,
}

fn command(text: &[u8]) -> Vec<u8> {
    let mut out = format!("*1\r\n${}\r\n", text.len()).into_bytes();
    out.extend_from_slice(text);
    out.extend_from_slice(b"\r\n");
    out
}

fn next(input: &mut Vec<u8>) -> Option<Vec<Vec<u8>>> {
    let mut at = 0;
    let number = |at: &mut usize| {
        let end = input[*at..].windows(2).position(|w| w == b"\r\n")? + *at;
        let n = std::str::from_utf8(&input[*at + 1..end]).unwrap().parse::<usize>().unwrap();
        *at = end + 2;
        Some(n)
    };
    let count = number(&mut at)?;
    let mut parts = vec![];
    for _ in 0..count {
        let n = number(&mut at)?;
        parts.push(input.get(at..at + n + 2)?[..n].to_vec());
        at += n + 2;
    }
    input.drain(..at);
    Some(parts)
}

impl Server {
    async fn start() -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = Arc::new(Self {
            port: listener.local_addr().unwrap().port(),
            connections: AtomicUsize::new(0),
            ran: Mutex::default(),
            handshake: AtomicBool::new(true),
            replies: AtomicBool::new(true),
            reading: watch::channel(true).0,
        });
        let own = server.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                own.connections.fetch_add(1, SeqCst);
                let (own, mut reading) = (own.clone(), own.reading.subscribe());
                tokio::spawn(async move {
                    let mut input = vec![];
                    loop {
                        reading.wait_for(|on| *on).await.unwrap();
                        if !matches!(stream.read_buf(&mut input).await, Ok(1..)) {
                            return;
                        }
                        while let Some(parts) = next(&mut input) {
                            let reply = if parts[0] == b"AUTH" {
                                if !own.handshake.load(SeqCst) {
                                    continue;
                                }
                                b"+OK\r\n".to_vec()
                            } else {
                                own.ran.lock().unwrap().push(parts[0].clone());
                                if !own.replies.load(SeqCst) {
                                    continue;
                                }
                                if parts[0] == b"extra" {
                                    b"+extra\r\n+unasked\r\n".to_vec()
                                } else {
                                    [format!("${}\r\n", parts[0].len()).as_bytes(), &parts[0], b"\r\n"].concat()
                                }
                            };
                            if stream.write_all(&reply).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        server
    }

    fn client(&self) -> Arc<Client> {
        let endpoint = Endpoint::parse(&format!("redis://:x@127.0.0.1:{}", self.port)).unwrap();
        Arc::new(Client::new(endpoint).unwrap().with_timeout(Duration::from_millis(300)))
    }

    fn ran(&self) -> Vec<Vec<u8>> {
        self.ran.lock().unwrap().clone()
    }
}

async fn call(client: &Client, text: &[u8]) -> Result<Vec<u8>, Lost> {
    match client.send(&command(text), 1).await? {
        Reply::Text(text) => Ok(text),
        other => panic!("{other:?}"),
    }
}

fn many(client: &Arc<Client>, count: usize) -> Vec<tokio::task::JoinHandle<Result<Vec<u8>, Lost>>> {
    (0..count)
        .map(|i| {
            let client = client.clone();
            tokio::spawn(async move { call(&client, i.to_string().as_bytes()).await })
        })
        .collect()
}

#[tokio::test]
async fn waiting_callers_share_one_failed_attempt() {
    let server = Server::start().await;
    server.handshake.store(false, SeqCst);
    let client = server.client();
    let start = Instant::now();
    for task in many(&client, 20) {
        assert_eq!(task.await.unwrap(), Err(Lost));
    }
    assert!(start.elapsed() < Duration::from_secs(1));
    assert_eq!((server.connections.load(SeqCst), server.ran().len()), (1, 0));
    server.handshake.store(true, SeqCst);
    assert_eq!(call(&client, b"next").await, Ok(b"next".to_vec()));
}

#[tokio::test]
async fn cancelled_callers_keep_their_place() {
    let server = Server::start().await;
    let client = server.client();
    // While connecting, and again on an open connection.
    for _ in 0..2 {
        let tasks = many(&client, 9);
        tokio::task::yield_now().await;
        tasks[0].abort();
        tasks[4].abort();
        for (i, task) in tasks.into_iter().enumerate() {
            match task.await {
                Ok(reply) => assert_eq!(reply, Ok(i.to_string().into_bytes())),
                Err(error) => assert!(error.is_cancelled() && (i == 0 || i == 4)),
            }
        }
    }
    assert_eq!(server.connections.load(SeqCst), 1);
}

#[tokio::test]
async fn unsent_commands_never_run_after_their_callers_failed() {
    let server = Server::start().await;
    let client = server.client();
    call(&client, b"open").await.unwrap();
    server.reading.send_replace(false);
    server.replies.store(false, SeqCst);
    let large = vec![b'x'; 16_000_000];
    // The server's pending read takes the first command, then stops.
    let results = tokio::join!(call(&client, b"first"), call(&client, &large), call(&client, b"unsent"));
    assert_eq!(results, (Err(Lost), Err(Lost), Err(Lost)));
    server.reading.send_replace(true);
    sleep(Duration::from_millis(300)).await;
    assert!(!server.ran().contains(&b"unsent".to_vec()));
}

#[tokio::test]
async fn a_lost_reply_is_never_sent_again() {
    let server = Server::start().await;
    let client = server.client();
    server.replies.store(false, SeqCst);
    assert_eq!(call(&client, b"once").await, Err(Lost));
    server.replies.store(true, SeqCst);
    assert_eq!(call(&client, b"after").await, Ok(b"after".to_vec()));
    assert_eq!(server.ran(), [b"once".to_vec(), b"after".to_vec()]);
    assert_eq!(server.connections.load(SeqCst), 2);
}

#[tokio::test]
async fn an_unasked_reply_ends_the_connection() {
    let server = Server::start().await;
    let client = server.client();
    assert_eq!(call(&client, b"extra").await, Ok(b"extra".to_vec()));
    sleep(Duration::from_millis(50)).await;
    // Otherwise this would read the surplus reply as its own.
    assert_eq!(call(&client, b"mine").await, Ok(b"mine".to_vec()));
    assert_eq!(server.connections.load(SeqCst), 2);
}

#[tokio::test]
async fn several_commands_return_the_last_reply() {
    let server = Server::start().await;
    let client = server.client();
    let batch = [command(b"a"), command(b"b"), command(b"c")].concat();
    let (last, other) = tokio::join!(client.send(&batch, 3), call(&client, b"d"));
    assert_eq!((last, other), (Ok(Reply::Text(b"c".to_vec())), Ok(b"d".to_vec())));
}

#[tokio::test]
async fn an_idle_connection_stays_open() {
    let server = Server::start().await;
    let client = server.client();
    for _ in 0..3 {
        call(&client, b"x").await.unwrap();
        sleep(Duration::from_millis(400)).await;
    }
    assert_eq!(server.connections.load(SeqCst), 1);
}

#[tokio::test]
async fn close_fails_everything_at_once() {
    let server = Server::start().await;
    let open = server.client();
    call(&open, b"open").await.unwrap();
    server.replies.store(false, SeqCst);
    server.handshake.store(false, SeqCst);
    for client in [open, server.client()] {
        let waiting = many(&client, 3);
        sleep(Duration::from_millis(50)).await;
        client.close();
        for task in waiting {
            assert_eq!(timeout(Duration::from_millis(100), task).await.unwrap().unwrap(), Err(Lost));
        }
        assert_eq!(call(&client, b"late").await, Err(Lost));
    }
    assert!(!server.ran().contains(&b"late".to_vec()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replies_match_under_load() {
    let server = Server::start().await;
    let client = server.client().clone();
    let tasks: Vec<_> = (0..64)
        .map(|i| {
            let client = client.clone();
            tokio::spawn(async move {
                for j in 0..200 {
                    let text = format!("{i}.{j}").into_bytes();
                    if j % 7 == 0 {
                        let _ = timeout(Duration::ZERO, call(&client, b"dropped")).await;
                    }
                    assert_eq!(call(&client, &text).await, Ok(text));
                }
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    assert_eq!(server.connections.load(SeqCst), 1);
}
