//! Keep-alive connections to the provider. A request is never sent twice.
use std::io::IoSlice;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};

use crate::http::{Framing, MAX_HEAD, fill, framing};

const CONNECT: Duration = Duration::from_secs(5);
const IDLE: Duration = Duration::from_secs(300);
/// Shorter than common server keep-alive limits, so a reused connection is rarely closing.
const POOLED: Duration = Duration::from_secs(4);
const MAX_POOLED: usize = 2048;

pub struct Upstream {
    pub host: String,
    idle: Mutex<Vec<(TcpStream, Instant)>>,
}

/// A status for the client. `AtomicBool sent` says whether the provider may have seen the request.
pub struct Failed(pub u16);

pub struct Response {
    stream: TcpStream,
    pub status: u16,
    pub content_type: Vec<u8>,
    pub retry_after: Option<Vec<u8>>,
    body: Framing,
    buf: Vec<u8>,
    at: usize,
    reusable: bool,
}

impl Upstream {
    pub fn new(host: String) -> Arc<Self> {
        Arc::new(Self { host, idle: Mutex::default() })
    }

    fn pooled(&self) -> Option<TcpStream> {
        let mut idle = self.idle.lock().unwrap();
        while let Some((stream, since)) = idle.pop() {
            if since.elapsed() > POOLED {
                idle.clear(); // Everything below is older.
                return None;
            }
            // Anything but silence means that the connection is closed or out of step.
            if matches!(stream.try_read(&mut [0]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock)
            {
                return Some(stream);
            }
        }
        None
    }

    async fn connect(&self) -> Result<TcpStream, Failed> {
        match timeout(CONNECT, TcpStream::connect(&self.host)).await {
            Ok(Ok(stream)) => {
                let _ = stream.set_nodelay(true);
                Ok(stream)
            }
            Ok(Err(_)) => Err(Failed(502)),
            Err(_) => Err(Failed(504)),
        }
    }

    /// `sent` is true whenever the provider may have received any part of the request.
    pub async fn send(&self, parts: &[&[u8]], sent: &AtomicBool) -> Result<Response, Failed> {
        let mut pooled = self.pooled();
        loop {
            let fresh = pooled.is_none();
            let mut stream = match pooled.take() {
                Some(stream) => stream,
                None => self.connect().await?,
            };
            sent.store(true, SeqCst);
            let mut buf = Vec::with_capacity(16 << 10);
            let mut left = IDLE;
            let mut whole = false;
            {
                let mut slices: Vec<IoSlice> =
                    parts.iter().filter(|p| !p.is_empty()).map(|p| IoSlice::new(p)).collect();
                let mut slices = &mut slices[..];
                let (mut r, mut w) = stream.split();
                let mut any = false;
                loop {
                    if slices.is_empty() {
                        whole = true;
                        break;
                    }
                    tokio::select! {
                        biased;
                        n = timeout(IDLE, w.write_vectored(slices)) => match n {
                            Ok(Ok(n @ 1..)) => {
                                any = true;
                                IoSlice::advance_slices(&mut slices, n);
                            }
                            // A refused first write proves that no byte was accepted.
                            _ if !any => break sent.store(false, SeqCst),
                            // The provider may have replied before it stopped reading.
                            _ => break left = Duration::from_secs(1),
                        },
                        // An early reply ends the upload.
                        _ = fill(&mut r, &mut buf, 16 << 10) => break,
                    }
                }
            }
            if !sent.load(SeqCst) {
                if fresh {
                    return Err(Failed(502));
                }
                continue;
            }
            return Self::head(stream, buf, whole, left).await;
        }
    }

    async fn head(
        mut stream: TcpStream,
        mut buf: Vec<u8>,
        whole: bool,
        left: Duration,
    ) -> Result<Response, Failed> {
        loop {
            if !buf.is_empty() {
                let mut headers = [httparse::EMPTY_HEADER; 128];
                let mut head = httparse::Response::new(&mut headers);
                match head.parse(&buf) {
                    Err(_) => return Err(Failed(502)),
                    Ok(httparse::Status::Partial) if buf.len() > MAX_HEAD => {
                        return Err(Failed(502));
                    }
                    Ok(httparse::Status::Partial) => {}
                    Ok(httparse::Status::Complete(n)) => {
                        let status = head.code.unwrap_or(0);
                        if (100..200).contains(&status) && status != 101 {
                            buf.drain(..n);
                            continue;
                        }
                        if !(200..600).contains(&status) {
                            return Err(Failed(502));
                        }
                        let get = |name: &str| {
                            head.headers
                                .iter()
                                .find(|h| h.name.eq_ignore_ascii_case(name))
                                .map(|h| h.value)
                        };
                        let body = match framing(head.headers).ok_or(Failed(502))? {
                            _ if matches!(status, 204 | 304) => Framing::Done,
                            body => body.unwrap_or(Framing::Close),
                        };
                        let close = get("connection").is_some_and(|v| {
                            v.to_ascii_lowercase().windows(5).any(|w| w == b"close")
                        });
                        return Ok(Response {
                            status,
                            content_type: get("content-type")
                                .unwrap_or(b"application/json")
                                .to_vec(),
                            retry_after: get("retry-after").map(<[u8]>::to_vec),
                            reusable: whole
                                && !close
                                && head.version == Some(1)
                                && !matches!(body, Framing::Close),
                            body,
                            stream,
                            at: n,
                            buf,
                        });
                    }
                }
            }
            match timeout(left, fill(&mut stream, &mut buf, 16 << 10)).await {
                Ok(0) => return Err(Failed(502)),
                Ok(_) => {}
                Err(_) => return Err(Failed(504)),
            }
        }
    }

    /// Keep the connection if its reply is complete, or becomes so within a second.
    pub fn recycle(self: &Arc<Self>, mut response: Response) {
        if !response.reusable {
            return;
        }
        if response.body.done() {
            return self.keep(response);
        }
        let own = self.clone();
        tokio::spawn(async move {
            let mut rest = vec![];
            let drained = timeout(Duration::from_secs(1), async {
                while rest.len() < 64 << 10 {
                    match response.next(&mut rest).await {
                        Ok(true) => return true,
                        Ok(false) => {}
                        Err(()) => return false,
                    }
                }
                false
            });
            if drained.await == Ok(true) {
                own.keep(response);
            }
        });
    }

    fn keep(&self, response: Response) {
        let mut idle = self.idle.lock().unwrap();
        if response.at == response.buf.len() && idle.len() < MAX_POOLED {
            idle.push((response.stream, Instant::now()));
        }
    }
}

impl Response {
    /// Body bytes have arrived that `next` returns without waiting.
    pub fn buffered(&self) -> bool {
        self.at < self.buf.len() || self.body.done()
    }

    /// Append the next available body bytes. True once the body is complete, Err if it broke off.
    pub async fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, ()> {
        if self.body.done() {
            return Ok(true);
        }
        if self.at == self.buf.len() {
            self.buf.clear();
            self.at = 0;
            match timeout(IDLE, fill(&mut self.stream, &mut self.buf, 16 << 10)).await {
                Err(_) => return Err(()),
                Ok(0) if matches!(self.body, Framing::Close) => {
                    self.body = Framing::Done;
                    return Ok(true);
                }
                Ok(0) => return Err(()),
                Ok(_) => {}
            }
        }
        self.at += self.body.feed(&self.buf[self.at..], out)?;
        Ok(self.body.done())
    }
}
