//! One shared pipelined Valkey connection with the failure rules of valkey_pipeline.py.
//!
//! Replies return in order. A script is resent only after NOSCRIPT, which proves it did
//! not run. Any other lost reply is ambiguous: every request in flight fails, and the
//! next request opens a new connection.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};

use crate::http::put_int;

const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, PartialEq)]
pub enum Reply {
    Text(Vec<u8>),
    Error(Vec<u8>),
    Int(i64),
    List(Vec<Reply>),
    Nil,
}

/// The reply was lost or never came. The command may have run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Lost;

struct State {
    out: Vec<u8>,
    waiting: VecDeque<(Instant, oneshot::Sender<Reply>)>,
    dead: bool,
}

struct Link {
    state: Mutex<State>,
    wake: Notify,
}

type Opening = watch::Receiver<Option<Result<Arc<Link>, Lost>>>;

#[derive(Default)]
struct Slot {
    link: Option<Arc<Link>>,
    opening: Option<Opening>,
}

pub struct Client {
    address: String,
    slot: Mutex<Slot>,
}

impl Client {
    pub fn new(address: String) -> Arc<Self> {
        Arc::new(Self { address, slot: Mutex::default() })
    }

    pub async fn send(self: &Arc<Self>, payload: &[u8]) -> Result<Reply, Lost> {
        self.link().await?.send(payload)?.await.map_err(|_| Lost)
    }

    async fn link(self: &Arc<Self>) -> Result<Arc<Link>, Lost> {
        // Everyone waiting shares one attempt and its outcome.
        let mut opening = {
            let mut slot = self.slot.lock().unwrap();
            if let Some(link) = &slot.link {
                if !link.state.lock().unwrap().dead {
                    return Ok(link.clone());
                }
                slot.link = None;
            }
            match &slot.opening {
                Some(opening) => opening.clone(),
                None => {
                    let (tx, rx) = watch::channel(None);
                    slot.opening = Some(rx.clone());
                    let client = self.clone();
                    tokio::spawn(async move {
                        let result =
                            match timeout(TIMEOUT, TcpStream::connect(&client.address)).await {
                                Ok(Ok(stream)) => Ok(Link::start(stream)),
                                _ => Err(Lost),
                            };
                        let mut slot = client.slot.lock().unwrap();
                        slot.link = result.as_ref().ok().cloned();
                        slot.opening = None;
                        let _ = tx.send(Some(result));
                    });
                    rx
                }
            }
        };
        let result = opening.wait_for(Option::is_some).await.map_err(|_| Lost)?;
        result.clone().unwrap_or(Err(Lost))
    }
}

impl Link {
    #[allow(deprecated)]
    fn start(stream: TcpStream) -> Arc<Self> {
        let _ = stream.set_nodelay(true);
        // Closing must drop unsent scripts whose callers have already failed.
        let _ = stream.set_linger(Some(Duration::ZERO));
        let link = Arc::new(Self {
            state: Mutex::new(State { out: vec![], waiting: VecDeque::new(), dead: false }),
            wake: Notify::new(),
        });
        let own = link.clone();
        tokio::spawn(async move {
            own.run(stream).await;
            let mut state = own.state.lock().unwrap();
            state.dead = true;
            state.out = vec![];
            state.waiting.clear(); // Dropping the senders fails their callers.
        });
        link
    }

    fn send(&self, payload: &[u8]) -> Result<oneshot::Receiver<Reply>, Lost> {
        let (tx, rx) = oneshot::channel();
        let mut state = self.state.lock().unwrap();
        if state.dead {
            return Err(Lost);
        }
        // Both queues change under one lock, so replies match requests.
        state.waiting.push_back((Instant::now() + TIMEOUT, tx));
        let first = state.out.is_empty();
        state.out.extend_from_slice(payload);
        drop(state);
        if first {
            self.wake.notify_one();
        }
        Ok(rx)
    }

    /// Returns when the connection can no longer be trusted.
    async fn run(&self, mut stream: TcpStream) {
        let (mut r, mut w) = stream.split();
        let (mut input, mut used) = (Vec::with_capacity(64 << 10), 0);
        let (mut out, mut sent) = (Vec::new(), 0);
        let timer = sleep_until(Instant::now() + TIMEOUT);
        tokio::pin!(timer);
        loop {
            tokio::select! {
                biased;
                n = r.read_buf(&mut input) => {
                    if !matches!(n, Ok(1..)) {
                        return;
                    }
                    loop {
                        let mut at = used;
                        match parse(&input, &mut at, 0) {
                            Ok(Some(reply)) => {
                                used = at;
                                // A caller that gave up still owns its place in the order.
                                let Some((_, tx)) = self.state.lock().unwrap().waiting.pop_front() else { return };
                                let _ = tx.send(reply);
                            }
                            Ok(None) => break,
                            Err(()) => return,
                        }
                    }
                    input.drain(..used);
                    used = 0;
                    input.reserve(16 << 10);
                }
                n = w.write(&out[sent..]), if sent < out.len() => match n {
                    Ok(n @ 1..) => sent += n,
                    _ => return,
                },
                _ = self.wake.notified(), if sent == out.len() => {
                    out.clear();
                    sent = 0;
                    std::mem::swap(&mut out, &mut self.state.lock().unwrap().out);
                }
                _ = &mut timer => {
                    let front = self.state.lock().unwrap().waiting.front().map(|w| w.0);
                    let now = Instant::now();
                    match front {
                        Some(deadline) if deadline <= now => return,
                        Some(deadline) => timer.as_mut().reset(deadline),
                        None => timer.as_mut().reset(now + TIMEOUT),
                    }
                }
            }
        }
    }
}

fn parse(b: &[u8], at: &mut usize, depth: u32) -> Result<Option<Reply>, ()> {
    let Some(end) = memchr::memchr(b'\n', &b[*at..]).map(|n| *at + n) else {
        return if b.len() - *at > 64 << 10 { Err(()) } else { Ok(None) };
    };
    if end < *at + 2 || b[end - 1] != b'\r' {
        return Err(());
    }
    let (kind, line) = (b[*at], &b[*at + 1..end - 1]);
    let int = || std::str::from_utf8(line).ok().and_then(|s| s.parse::<i64>().ok()).ok_or(());
    *at = end + 1;
    Ok(Some(match kind {
        b'+' => Reply::Text(line.to_vec()),
        b'-' => Reply::Error(line.to_vec()),
        b':' => Reply::Int(int()?),
        b'$' => match int()? {
            -1 => Reply::Nil,
            n @ 0..=0x100000 => {
                let n = n as usize;
                if b.len() < *at + n + 2 {
                    return Ok(None);
                }
                let text = b[*at..*at + n].to_vec();
                if &b[*at + n..*at + n + 2] != b"\r\n" {
                    return Err(());
                }
                *at += n + 2;
                Reply::Text(text)
            }
            _ => return Err(()),
        },
        b'*' if depth == 0 => match int()? {
            -1 => Reply::Nil,
            n @ 0..=1024 => {
                let mut items = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    match parse(b, at, 1)? {
                        Some(item) => items.push(item),
                        None => return Ok(None),
                    }
                }
                Reply::List(items)
            }
            _ => return Err(()),
        },
        _ => return Err(()),
    }))
}

pub fn put_bulk(out: &mut Vec<u8>, part: &[u8]) {
    out.push(b'$');
    put_int(out, part.len());
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(part);
    out.extend_from_slice(b"\r\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_at_every_split() {
        let wire = b"$5\r\nfresh\r\n*2\r\n:1\r\n$-1\r\n-ERR x\r\n";
        for cut in 0..wire.len() {
            let mut at = 0;
            while let Some(_) = parse(&wire[..cut], &mut at.clone(), 0).unwrap() {
                parse(&wire[..cut], &mut at, 0).unwrap();
            }
            let mut seen = vec![];
            while at < wire.len() {
                seen.push(parse(wire, &mut at, 0).unwrap().unwrap());
            }
            assert_eq!(seen.last(), Some(&Reply::Error(b"ERR x".to_vec())));
        }
        let mut at = 11;
        assert_eq!(parse(wire, &mut at, 0), Ok(Some(Reply::List(vec![Reply::Int(1), Reply::Nil]))));
        assert!(parse(b"?\r\n", &mut 0, 0).is_err());
    }
}
