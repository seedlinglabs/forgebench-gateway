//! A service with one path per behaviour, and a raw client.
#![allow(dead_code)]
use bytes::Bytes;
use gw_http_server::{Config, Exchange, Report, Server, Service, Stop, refuse_body};
use gw_types::{BoxFuture, HttpRequest};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

pub const MIB: usize = 1 << 20;

#[derive(Default)]
pub struct App {
    /// What happened, in order.
    pub notes: Mutex<Vec<String>>,
    pub calls: AtomicUsize,
}

impl App {
    pub fn note(&self, text: impl Into<String>) {
        self.notes.lock().unwrap().push(text.into());
    }

    pub async fn until(&self, text: &str) {
        for _ in 0..500 {
            if self.notes.lock().unwrap().iter().any(|n| n == text) {
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
        panic!("never: {text}, only {:?}", self.notes.lock().unwrap());
    }
}

pub fn plain() -> Vec<(String, String)> {
    vec![("content-type".into(), "text/plain".into())]
}

impl Service for App {
    fn call<'a>(&'a self, req: HttpRequest, out: &'a mut dyn Exchange) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            self.calls.fetch_add(1, SeqCst);
            let route = out.route().to_owned();
            match route.as_str() {
                "/unread" => {
                    let _ = out.buffered(401, plain(), Bytes::from_static(b"no")).await;
                    return;
                }
                "/panic" => panic!("on purpose"),
                "/silent" => return,
                "/inject" => {
                    let headers = vec![("x".into(), "a\r\nb: c".into())];
                    assert!(out.buffered(200, headers, Bytes::new()).await.is_err());
                    return;
                }
                _ => {}
            }
            let body = match out.read_body(16 * MIB as u64).await {
                Ok(body) => body,
                Err(e) => {
                    self.note(format!("{e:?}"));
                    return refuse_body(out, e).await;
                }
            };
            match route.as_str() {
                "/204" => drop(out.buffered(204, plain(), Bytes::from_static(b"x")).await),
                "/304" => drop(out.buffered(304, vec![], Bytes::new()).await),
                "/alias" => {
                    out.granted_alias(std::str::from_utf8(&body).unwrap());
                    let _ = out.buffered(200, plain(), Bytes::new()).await;
                }
                "/wait" => {
                    self.note("waiting");
                    out.gone().await;
                    self.note("gone");
                }
                "/deaf" => {
                    self.note("waiting");
                    std::future::pending::<()>().await;
                }
                "/slow" => {
                    self.note("waiting");
                    sleep(Duration::from_millis(400)).await;
                    let sent = out.buffered(200, plain(), Bytes::from_static(b"slow")).await;
                    self.note(format!("slow {}", sent.is_ok()));
                }
                "/stream" | "/torn" | "/drip" | "/flood" => {
                    if out.start(200, plain()).await.is_err() {
                        return;
                    }
                    let n = if route == "/stream" { 5 } else { 1 << 20 };
                    let data = vec![b'x'; if route == "/flood" { 1 << 16 } else { 3 }];
                    for i in 0..n {
                        if out.chunk(&data).await.is_err() {
                            return self.note(format!("write failed after {i}"));
                        }
                        if route == "/torn" {
                            return;
                        }
                        if route != "/flood" {
                            tokio::select! {
                                () = out.gone() => return self.note("gone"),
                                () = sleep(Duration::from_millis(20)) => {}
                            }
                        }
                    }
                    let _ = out.end().await;
                }
                _ => {
                    let query = req.query.as_deref().unwrap_or("-");
                    let text = format!("{} {route} {query} {}:", req.method, body.len());
                    let whole = [text.as_bytes(), &body].concat();
                    let _ = out.buffered(200, plain(), whole.into()).await;
                }
            }
        })
    }
}

pub struct Running {
    pub address: SocketAddr,
    pub app: Arc<App>,
    pub stop: watch::Sender<Stop>,
    pub task: JoinHandle<Report>,
}

impl Running {
    pub fn new(config: Config) -> Self {
        let app = Arc::new(App::default());
        Self::with(config, app.clone(), app)
    }

    pub fn with(config: Config, app: Arc<App>, service: Arc<dyn Service>) -> Self {
        let server = Server::bind(([127, 0, 0, 1], 0).into(), config).unwrap();
        let address = server.address();
        let (stop, stopped) = watch::channel(Stop::No);
        let task = tokio::spawn(server.serve(service, stopped));
        Self { address, app, stop, task }
    }

    pub async fn client(&self) -> Client<TcpStream> {
        Client::new(TcpStream::connect(self.address).await.unwrap())
    }

    /// Send `raw` and read until the server closes.
    pub async fn all(&self, raw: impl AsRef<[u8]>) -> String {
        let mut c = self.client().await;
        c.send(raw).await;
        c.rest().await
    }

    pub async fn finish(self) -> Report {
        self.stop.send_replace(Stop::Graceful);
        timeout(Duration::from_secs(10), self.task).await.unwrap().unwrap()
    }
}

pub struct Client<S> {
    pub s: S,
    pub buf: Vec<u8>,
}

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub head: String,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn all(&self, name: &str) -> Vec<&str> {
        self.head
            .split("\r\n")
            .filter_map(|l| l.split_once(": "))
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v)
            .collect()
    }

    pub fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

pub fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nhost: t\r\n\r\n")
}

pub fn post(path: &str, body: &str) -> String {
    format!("POST {path} HTTP/1.1\r\nhost: t\r\ncontent-length: {}\r\n\r\n{body}", body.len())
}

impl<S: AsyncRead + AsyncWrite + Unpin> Client<S> {
    pub fn new(s: S) -> Self {
        Self { s, buf: vec![] }
    }

    pub async fn send(&mut self, raw: impl AsRef<[u8]>) {
        let _ = self.s.write_all(raw.as_ref()).await;
        let _ = self.s.flush().await;
    }

    /// False at the end of the connection.
    pub async fn more(&mut self) -> bool {
        self.buf.reserve(64 << 10);
        let read = timeout(Duration::from_secs(8), self.s.read_buf(&mut self.buf));
        read.await.expect("nothing for 8 s").unwrap_or(0) > 0
    }

    pub async fn rest(&mut self) -> String {
        while self.more().await {}
        String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned()
    }

    async fn take(&mut self, n: usize) -> Vec<u8> {
        while self.buf.len() < n {
            assert!(self.more().await, "closed inside a response");
        }
        self.buf.drain(..n).collect()
    }

    async fn line(&mut self, end: &[u8]) -> String {
        loop {
            if let Some(i) = self.buf.windows(end.len()).position(|w| w == end) {
                return String::from_utf8(self.take(i + end.len()).await).unwrap();
            }
            assert!(self.more().await, "closed inside a response");
        }
    }

    pub async fn head(&mut self) -> Reply {
        let head = self.line(b"\r\n\r\n").await;
        Reply { status: head[9..12].parse().unwrap(), head, body: vec![] }
    }

    pub async fn chunk(&mut self) -> Vec<u8> {
        let size = usize::from_str_radix(self.line(b"\r\n").await.trim_end(), 16).unwrap();
        let data = self.take(size).await;
        assert_eq!(self.take(2).await, b"\r\n");
        data
    }

    pub async fn read(&mut self) -> Reply {
        let mut reply = self.head().await;
        if let Some(n) = reply.all("content-length").first() {
            let n = n.parse().unwrap();
            reply.body = self.take(n).await;
        } else if !reply.all("transfer-encoding").is_empty() {
            loop {
                let data = self.chunk().await;
                if data.is_empty() {
                    break;
                }
                reply.body.extend(data);
            }
        }
        reply
    }

    pub async fn ask(&mut self, raw: impl AsRef<[u8]>) -> Reply {
        self.send(raw).await;
        self.read().await
    }
}

pub async fn seconds<T>(f: impl Future<Output = T>) -> (f64, T) {
    let start = Instant::now();
    let done = f.await;
    (start.elapsed().as_secs_f64(), done)
}
