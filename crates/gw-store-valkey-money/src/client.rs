//! One shared pipelined connection, with the failure rules of `valkey_pipeline.py`.
//!
//! Requests issued together leave in one write and replies return in order. Nothing is ever
//! resent here. If a connection fails, every request in flight fails with it, and the next
//! request opens a new one.
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::{Notify, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};

use crate::endpoint::{Address, Endpoint};
use crate::resp::{Reply, command, parse};
use gw_types::BoxFuture;

const TIMEOUT: Duration = Duration::from_secs(2);

/// The reply was lost or never came. The command may have run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Lost;

/// Sends encoded commands. Tests replace it with a model.
pub trait Transport: Send + Sync {
    /// Send `payload`, which holds `commands` whole commands, and return the last reply.
    /// All its commands stay together on one connection.
    fn send<'a>(&'a self, payload: &'a [u8], commands: usize) -> BoxFuture<'a, Result<Reply, Lost>>;
}

/// The TLS settings can't be used. Never holds an address or credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientError(&'static str);
impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ClientError {}

struct State {
    out: Vec<u8>,
    /// Deadline and receiver of every reply still due. `None` for replies nobody needs.
    waiting: VecDeque<(Instant, Option<oneshot::Sender<Reply>>)>,
    dead: bool,
}

/// One open connection. It fails as a whole and never recovers.
struct Link {
    state: Mutex<State>,
    wake: Notify,
}

type Opened = Option<Result<Arc<Link>, Lost>>;

#[derive(Default)]
struct Slot {
    link: Option<Arc<Link>>,
    opening: Option<watch::Receiver<Opened>>,
}

struct Shared {
    endpoint: Endpoint,
    tls: Option<(tokio_rustls::TlsConnector, ServerName<'static>)>,
    timeout: Duration,
    slot: Mutex<Slot>,
    closed: watch::Sender<bool>,
}

/// Cheap to share behind an `Arc` by every store. Connects on first use. The connection
/// belongs to the Tokio runtime that opened it.
pub struct Client(Arc<Shared>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Client {
    /// TLS trusts the system's roots, or `SSL_CERT_FILE` and `SSL_CERT_DIR`, and always checks
    /// the host name.
    pub fn new(endpoint: Endpoint) -> Result<Self, ClientError> {
        let mut roots = rustls::RootCertStore::empty();
        if matches!(endpoint.address, Address::Tcp { tls: true, .. }) {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        }
        Self::trusting(endpoint, roots)
    }

    fn trusting(endpoint: Endpoint, roots: rustls::RootCertStore) -> Result<Self, ClientError> {
        let tls = match &endpoint.address {
            Address::Tcp { host, tls: true, .. } => {
                if roots.is_empty() {
                    return Err(ClientError("No trusted certificates for the Valkey connection"));
                }
                let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
                let mut config = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|_| ClientError("Unsupported TLS versions"))?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                // rustls doesn't check the certificate again when it resumes a session. A server
                // that can resume an earlier session, which was fully checked, would be accepted
                // on a reconnect even if its certificate has expired or changed since. A stranger
                // can't resume, so its certificate was always refused.
                config.resumption = rustls::client::Resumption::disabled();
                // A scoped address such as fe80::1%eth0 is checked without its zone.
                let name = host.split('%').next().unwrap_or_default().to_string();
                let name = ServerName::try_from(name).map_err(|_| ClientError("Invalid Valkey host name for TLS"))?;
                Some((Arc::new(config).into(), name))
            }
            _ => None,
        };
        Ok(Self(Arc::new(Shared {
            endpoint,
            tls,
            timeout: TIMEOUT,
            slot: Mutex::default(),
            closed: watch::channel(false).0,
        })))
    }

    /// Change the limit for connecting and for each reply. The default is two seconds.
    pub fn with_timeout(self, timeout: Duration) -> Self {
        let (endpoint, tls) = (self.0.endpoint.clone(), self.0.tls.clone());
        Self(Arc::new(Shared { endpoint, tls, timeout, slot: Mutex::default(), closed: watch::channel(false).0 }))
    }

    /// Fail everything in flight and refuse later requests. Settle open allowances first.
    pub fn close(&self) {
        let link = {
            let mut slot = lock(&self.0.slot);
            self.0.closed.send_replace(true);
            slot.opening = None;
            slot.link.take()
        };
        if let Some(link) = link {
            link.fail();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

impl Transport for Client {
    fn send<'a>(&'a self, payload: &'a [u8], commands: usize) -> BoxFuture<'a, Result<Reply, Lost>> {
        Box::pin(async move {
            let link = self.0.link().await?;
            let reply = link.send(payload, commands, self.0.timeout)?;
            reply.await.map_err(|_| Lost)
        })
    }
}

impl Shared {
    async fn link(self: &Arc<Self>) -> Result<Arc<Link>, Lost> {
        // Everyone waiting shares one attempt and its outcome. It runs in its own task, so
        // a caller that gives up does not end it for the others.
        let mut opening = {
            let mut slot = lock(&self.slot);
            if *self.closed.borrow() {
                return Err(Lost);
            }
            if let Some(link) = &slot.link {
                if !lock(&link.state).dead {
                    return Ok(link.clone());
                }
                slot.link = None;
            }
            match &slot.opening {
                // Its sender is gone if the attempt died with its runtime.
                Some(opening) if opening.has_changed().is_ok() => opening.clone(),
                _ => {
                    let (done, opening) = watch::channel(None);
                    slot.opening = Some(opening.clone());
                    let shared = self.clone();
                    tokio::spawn(async move {
                        let mut closed = shared.closed.subscribe();
                        let mut opened = tokio::select! {
                            opened = timeout(shared.timeout, shared.open()) => opened.unwrap_or(Err(Lost)),
                            _ = closed.wait_for(|closed| *closed) => Err(Lost),
                        };
                        {
                            let mut slot = lock(&shared.slot);
                            if *closed.borrow() {
                                if let Ok(link) = std::mem::replace(&mut opened, Err(Lost)) {
                                    link.fail();
                                }
                            } else {
                                slot.opening = None;
                                slot.link = opened.as_ref().ok().cloned();
                            }
                        }
                        done.send_replace(Some(opened));
                    });
                    opening
                }
            }
        };
        let opened = opening.wait_for(Option::is_some).await.map_err(|_| Lost)?;
        opened.clone().unwrap_or(Err(Lost))
    }

    async fn open(&self) -> Result<Arc<Link>, Lost> {
        match &self.endpoint.address {
            Address::Unix(path) => {
                let stream = UnixStream::connect(path).await.map_err(|_| Lost)?;
                self.start(stream).await
            }
            Address::Tcp { host, port, .. } => {
                let stream = TcpStream::connect((host.as_str(), *port)).await.map_err(|_| Lost)?;
                stream.set_nodelay(true).map_err(|_| Lost)?;
                // Closing must drop unsent scripts whose callers have already failed. With a
                // zero timeout, closing does not block, which is why Tokio warns about others.
                #[allow(deprecated)]
                stream.set_linger(Some(Duration::ZERO)).map_err(|_| Lost)?;
                match &self.tls {
                    Some((connector, name)) => {
                        let stream = connector.connect(name.clone(), stream).await.map_err(|_| Lost)?;
                        self.start(stream).await
                    }
                    None => self.start(stream).await,
                }
            }
        }
    }

    /// Sign in and select the database before the connection carries any script.
    async fn start<S: AsyncRead + AsyncWrite + Send + Unpin + 'static>(
        &self,
        mut stream: S,
    ) -> Result<Arc<Link>, Lost> {
        let mut hello = vec![];
        let password = self.endpoint.password.as_ref().map_or("", |password| password.expose()).as_bytes();
        let mut replies = 0;
        if let Some(username) = &self.endpoint.username {
            command(&mut hello, &[b"AUTH", username.as_bytes(), password]);
            replies += 1;
        } else if self.endpoint.password.is_some() {
            command(&mut hello, &[b"AUTH", password]);
            replies += 1;
        }
        if self.endpoint.database != 0 {
            command(&mut hello, &[b"SELECT", self.endpoint.database.to_string().as_bytes()]);
            replies += 1;
        }
        if replies > 0 {
            stream.write_all(&hello).await.map_err(|_| Lost)?;
            stream.flush().await.map_err(|_| Lost)?;
            let (mut input, mut used) = (vec![], 0);
            while replies > 0 {
                let mut at = used;
                match parse(&input, &mut at).map_err(|_| Lost)? {
                    Some(Reply::Text(text)) if text == b"OK" => {
                        used = at;
                        replies -= 1;
                    }
                    Some(_) => return Err(Lost),
                    None => {
                        if stream.read_buf(&mut input).await.map_err(|_| Lost)? == 0 {
                            return Err(Lost);
                        }
                    }
                }
            }
            if used != input.len() {
                return Err(Lost);
            }
        }
        let link = Arc::new(Link {
            state: Mutex::new(State { out: vec![], waiting: VecDeque::new(), dead: false }),
            wake: Notify::new(),
        });
        // Also fails its callers if the task panics or its runtime ends.
        let own = FailOnDrop(link.clone());
        tokio::spawn(async move {
            // The stream closes before its callers learn that it failed.
            own.0.run(stream).await;
        });
        Ok(link)
    }
}

struct FailOnDrop(Arc<Link>);
impl Drop for FailOnDrop {
    fn drop(&mut self) {
        self.0.fail();
    }
}

impl Link {
    fn send(&self, payload: &[u8], commands: usize, limit: Duration) -> Result<oneshot::Receiver<Reply>, Lost> {
        let (done, reply) = oneshot::channel();
        let deadline = Instant::now() + limit;
        let mut state = lock(&self.state);
        if state.dead {
            return Err(Lost);
        }
        // Both queues change under one lock, so replies match requests.
        for _ in 1..commands {
            state.waiting.push_back((deadline, None));
        }
        state.waiting.push_back((deadline, Some(done)));
        let first = state.out.is_empty();
        state.out.extend_from_slice(payload);
        drop(state);
        if first {
            self.wake.notify_one();
        }
        Ok(reply)
    }

    /// Dropping the senders fails their callers.
    fn fail(&self) {
        let waiting = {
            let mut state = lock(&self.state);
            state.dead = true;
            state.out = vec![];
            std::mem::take(&mut state.waiting)
        };
        drop(waiting);
        self.wake.notify_one();
    }

    /// Hand each complete reply to its caller. An error means the connection is unusable.
    fn deliver(&self, input: &mut Vec<u8>) -> Result<(), Lost> {
        let mut used = 0;
        while used < input.len() {
            let mut at = used;
            let Some(reply) = parse(input, &mut at).map_err(|_| Lost)? else { break };
            used = at;
            // A caller that gave up still owns its place in the order.
            let (_, caller) = lock(&self.state).waiting.pop_front().ok_or(Lost)?;
            if let Some(caller) = caller {
                let _ = caller.send(reply);
            }
        }
        input.drain(..used);
        if input.is_empty() {
            input.shrink_to(1 << 20);
        }
        Ok(())
    }

    /// Returns when the connection can no longer be trusted.
    async fn run<S: AsyncRead + AsyncWrite>(&self, stream: S) {
        let (mut r, mut w) = tokio::io::split(stream);
        let mut input = Vec::with_capacity(64 << 10);
        let (mut out, mut sent, mut flushed) = (Vec::new(), 0, true);
        let idle = sleep_until(Instant::now());
        tokio::pin!(idle);
        loop {
            // The oldest reply has the first deadline. With none due, only new work matters.
            let due = {
                let mut state = lock(&self.state);
                if state.dead {
                    return;
                }
                if sent == out.len() && flushed && !state.out.is_empty() {
                    out.clear();
                    out.shrink_to(1 << 20);
                    std::mem::swap(&mut out, &mut state.out);
                    (sent, flushed) = (0, false);
                }
                state.waiting.front().map(|(deadline, _)| *deadline)
            };
            if let Some(due) = due
                && idle.deadline() != due
            {
                idle.as_mut().reset(due);
            }
            tokio::select! {
                biased;
                n = r.read_buf(&mut input) => {
                    if !matches!(n, Ok(1..)) || self.deliver(&mut input).is_err() {
                        return;
                    }
                    input.reserve(16 << 10);
                }
                // TLS may keep written bytes until a flush.
                pushed = async {
                    if sent < out.len() { w.write(&out[sent..]).await } else { w.flush().await.map(|()| 0) }
                }, if sent < out.len() || !flushed => match pushed {
                    Ok(0) if sent < out.len() => return,
                    Ok(0) => flushed = true,
                    Ok(n) => sent += n,
                    Err(_) => return,
                },
                () = self.wake.notified() => {}
                () = &mut idle, if due.is_some() => return,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, date_time_ymd};
    use rustls::ServerConfig;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

    struct Ca(Issuer<'static, KeyPair>, rustls::pki_types::CertificateDer<'static>);
    impl Ca {
        fn new() -> Self {
            let mut params = CertificateParams::new(vec![]).unwrap();
            params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
            let key = KeyPair::generate().unwrap();
            let own = params.self_signed(&key).unwrap().der().clone();
            Self(Issuer::new(params, key), own)
        }

        fn server(&self, until: i32, version: &'static rustls::SupportedProtocolVersion) -> ServerConfig {
            let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
            (params.not_before, params.not_after) = (date_time_ymd(2020, 1, 1), date_time_ymd(until, 1, 1));
            let key = KeyPair::generate().unwrap();
            let cert = params.signed_by(&key, &self.0).unwrap().der().clone();
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::aws_lc_rs::default_provider()))
                .with_protocol_versions(&[version])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert], key)
                .unwrap()
        }
    }

    /// One client reconnects five times. The server can resume its first session throughout, and
    /// shows an expired and a stranger's certificate in between.
    #[tokio::test]
    async fn a_reconnect_checks_the_certificate_again() {
        for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
            let ca = Ca::new();
            let good = ca.server(2100, version);
            let same_sessions = |mut config: ServerConfig| {
                config.session_storage = good.session_storage.clone();
                config
            };
            let expired = same_sessions(ca.server(2021, version));
            let stranger = same_sessions(Ca::new().server(2100, version));
            let configs = [good.clone(), good.clone(), expired, stranger, good.clone()];
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = tokio::spawn(async move {
                let mut commands = vec![];
                for config in configs {
                    let (tcp, _) = listener.accept().await.unwrap();
                    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
                    let mut got = [0; 14];
                    let read = async {
                        let mut tls = acceptor.accept(tcp).await?;
                        tls.read_exact(&mut got).await?;
                        tls.write_all(b"+PONG\r\n").await?;
                        tls.shutdown().await
                    };
                    commands.push(read.await.is_ok() && &got == b"*1\r\n$4\r\nPING\r\n");
                }
                commands
            });

            let mut roots = rustls::RootCertStore::empty();
            roots.add(ca.1.clone()).unwrap();
            let endpoint = Endpoint::parse(&format!("rediss://localhost:{port}/0")).unwrap();
            let client = Client::trusting(endpoint, roots).unwrap();
            let mut answers = vec![];
            for _ in 0..5 {
                answers.push(client.send(b"*1\r\n$4\r\nPING\r\n", 1).await.is_ok());
                // Until the client has noticed that the server closed the connection.
                while lock(&client.0.slot).link.as_ref().is_some_and(|link| !lock(&link.state).dead) {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            }
            assert_eq!(answers, [true, true, false, false, true], "{version:?}");
            assert_eq!(server.await.unwrap(), answers, "no command reached a refused server");
        }
    }
}
