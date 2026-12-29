//! The body of a 2xx reply. It reads from the provider only when asked, so a slow client slows
//! the provider down.

use crate::dial::Io;
use crate::errors::{Fail, Kind};
use crate::inflate::Inflater;
use crate::pool::Lease;
use crate::wire::{Framing, invalid};
use bytes::{Bytes, BytesMut};
use gw_types::{BoxFuture, GatewayError, ProviderBody, Secret};
use std::io;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::time::{Instant, timeout, timeout_at};

const READ: usize = 16 * 1024;
/// How often the kernel is asked for unread bytes while a provider is silent.
const CHECK: Duration = Duration::from_secs(5);
/// How long the runtime has to tell us what the kernel already knows.
const GRACE: Duration = Duration::from_millis(250);

/// One connection in use, with what was read from it but not used yet.
pub(crate) struct Conn {
    pub io: Io,
    pub lease: Lease,
    pub buf: BytesMut,
}

impl Conn {
    /// Read more. `Ok(false)` at the end of the connection.
    ///
    /// While nothing comes, the kernel is asked now and then. If it holds something and the runtime
    /// doesn't say so, the event for it was lost, and without this the reply would never be read.
    pub async fn fill(&mut self) -> Result<bool, Fail> {
        self.buf.reserve(READ);
        let read = loop {
            // The timer is only set if there is nothing to read.
            if let Ok(read) = timeout(CHECK, self.io.read_buf(&mut self.buf)).await {
                break read;
            }
            if !self.io.unread() {
                continue;
            }
            // Perhaps it came just now, and the event is still on its way.
            if let Ok(read) = timeout(GRACE, self.io.read_buf(&mut self.buf)).await {
                break read;
            }
            if self.io.unread() {
                self.lease.lost().report();
                if let Err(e) = self.io.register_again() {
                    break Err(e);
                }
            }
        };
        match read {
            Ok(n) => Ok(n > 0),
            // TLS without its closing message. The missing part could be anything.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                Err(invalid("Connection closed without a TLS close"))
            }
            Err(e) => Err(Fail::new(Kind::ReadError, e.kind().to_string())),
        }
    }

    /// Back to the pool, unless the provider sent more than its reply.
    pub fn keep(self) {
        if self.buf.is_empty() {
            self.lease.keep(self.io);
        }
    }
}

/// The part of a body that knows where it ends.
pub(crate) struct Framed {
    /// `None` once the body ended or broke.
    pub conn: Option<Conn>,
    pub framing: Framing,
    pub reusable: bool,
}

impl Framed {
    /// The next bytes, still compressed. `None` at a proven end. Safe to cancel.
    pub async fn next(&mut self) -> Result<Option<Bytes>, Fail> {
        loop {
            if self.framing.done() {
                self.release();
                return Ok(None);
            }
            let Some(conn) = &mut self.conn else { return Err(invalid("Response body is closed")) };
            let (data, result) = self.framing.take(&mut conn.buf);
            if self.framing.done() {
                self.release(); // Now, and not only when the caller asks for more.
            } else if result.is_err() {
                self.conn = None;
            }
            if !data.is_empty() {
                // After an error the next call finds no connection and fails too.
                return Ok(Some(data));
            }
            result?;
            let Some(conn) = &mut self.conn else { continue };
            match conn.fill().await {
                Ok(true) => {}
                Ok(false) if matches!(self.framing, Framing::Close) => self.framing = Framing::Done,
                Ok(false) => {
                    self.conn = None;
                    return Err(invalid("Connection closed before the end of the body"));
                }
                Err(fail) => {
                    self.conn = None;
                    return Err(fail);
                }
            }
        }
    }

    fn release(&mut self) {
        if let Some(conn) = self.conn.take().filter(|_| self.reusable) {
            conn.keep();
        }
    }
}

pub(crate) struct Body {
    pub framed: Framed,
    pub inflater: Option<Inflater>,
    /// Compressed bytes that were not decoded yet.
    pub packed: Bytes,
    pub deadline: Instant,
    /// `None` for a buffered reply: the deadline then covers all of it.
    pub idle: Option<Duration>,
    /// When the present wait for the provider ends. A caller that cancels `next` and calls it
    /// again continues the same wait.
    pub idle_until: Option<Instant>,
    pub started: bool,
    pub failed: Option<Fail>,
    /// Bytes that may still come, if the request had a limit.
    pub left: Option<u64>,
    pub secrets: Vec<Secret>,
}

impl Body {
    async fn step(&mut self) -> Result<Option<Bytes>, Fail> {
        loop {
            if let Some(inflater) = &mut self.inflater {
                let decoding = |why| Fail::new(Kind::DecodingError, why);
                let out = inflater.step(&mut self.packed).map_err(decoding)?;
                if !out.is_empty() {
                    return Ok(Some(out.into()));
                }
            }
            let next = match self.idle.filter(|_| self.started) {
                Some(idle) => {
                    let until = *self.idle_until.get_or_insert_with(|| Instant::now() + idle);
                    let next = timeout_at(until, self.framed.next()).await;
                    self.idle_until = None;
                    next.map_err(|_| Fail::new(Kind::ReadTimeout, "Provider stream idle timeout"))?
                }
                None => timeout_at(self.deadline, self.framed.next())
                    .await
                    .map_err(|_| Fail::deadline())?,
            }?;
            match (next, &self.inflater) {
                (Some(data), Some(_)) => self.packed = data,
                (None, Some(inflater)) if !inflater.finished() => {
                    return Err(Fail::new(Kind::DecodingError, "Compressed body ended early"));
                }
                (next, _) => return Ok(next),
            }
        }
    }
}

impl ProviderBody for Body {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, GatewayError>> {
        Box::pin(async {
            let result = match &self.failed {
                Some(fail) => Err(fail.clone()), // Once broken, always broken.
                None => self.step().await.and_then(|next| {
                    if let (Some(left), Some(chunk)) = (&mut self.left, &next) {
                        *left = left.checked_sub(chunk.len() as u64).ok_or_else(Fail::too_large)?;
                    }
                    Ok(next)
                }),
            };
            result.inspect(|next| self.started |= next.is_some()).map_err(|fail| {
                self.framed.conn = None;
                self.failed = Some(fail.clone());
                fail.accepted(self.secrets.iter().map(Secret::expose))
            })
        })
    }

    fn close(&mut self) -> BoxFuture<'_, ()> {
        // A connection with an unread body is dropped here. After a clean end it is back in
        // the pool already.
        self.framed.conn = None;
        if !self.framed.framing.done() && self.failed.is_none() {
            self.failed = Some(invalid("Response body is closed"));
        }
        Box::pin(std::future::ready(()))
    }
}

/// Read a whole reply of at most `limit` bytes.
///
/// A longer one is an error with an unknown proof, because the provider may bill it.
pub async fn read_all(body: &mut dyn ProviderBody, limit: usize) -> Result<Bytes, GatewayError> {
    let mut all = BytesMut::new();
    let mut first: Option<Bytes> = None;
    while let Some(chunk) = body.next().await? {
        if first.as_ref().map_or(0, Bytes::len) + all.len() + chunk.len() > limit {
            body.close().await;
            return Err(GatewayError::reply_rejected("Provider reply too large"));
        }
        if first.is_none() && all.is_empty() {
            first = Some(chunk); // Most replies are one chunk. Don't copy it.
        } else {
            all.extend_from_slice(&first.take().unwrap_or_default());
            all.extend_from_slice(&chunk);
        }
    }
    Ok(first.unwrap_or_else(|| all.freeze()))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::client::{Limits, LostEvents};
    use crate::pool::{Key, Pool};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncWrite, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::sleep;
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    /// Bytes are there, and the event for them is lost. Without a look at the kernel, `fill` waits
    /// for ever.
    async fn forgotten(io: Io, mut peer: impl AsyncWrite + Unpin) {
        peer.write_all(b"HTTP/1.1 200 OK").await.unwrap();
        peer.flush().await.unwrap();
        while !(io.unread() && io.known()) {
            sleep(Duration::from_millis(1)).await;
        }
        assert!(io.forget() && !io.known() && io.unread());

        let lines = Arc::new(Mutex::new(Vec::new()));
        let log = lines.clone();
        let lost = LostEvents {
            log: Some(Arc::new(move |line| log.lock().unwrap().push(line.to_owned()))),
            ..LostEvents::default()
        };
        let pool = Pool::new(Limits::default(), lost.clone());
        let key = Key { https: false, host: "x".into(), port: 1, pin: None };
        let (lease, _) = pool.acquire(&key, &Secret::new("k")).await.unwrap();
        let mut conn = Conn { io, lease, buf: BytesMut::new() };
        let began = Instant::now();
        assert!(conn.fill().await.unwrap());
        assert_eq!((&conn.buf[..], began.elapsed().as_secs()), (&b"HTTP/1.1 200 OK"[..], 5));
        assert_eq!((lost.count.load(Ordering::Relaxed), lines.lock().unwrap().len()), (1, 1));

        // The new registration works like the old one, for later bytes and for the end. What
        // comes late but in the ordinary way is no lost event.
        let late = async {
            sleep(Duration::from_secs(12)).await;
            peer.write_all(b"!").await.unwrap();
            peer.shutdown().await.unwrap();
        };
        let (read, ()) = tokio::join!(conn.fill(), late);
        assert!(read.unwrap() && conn.buf.ends_with(b"!") && !conn.fill().await.unwrap());
        assert_eq!(lost.count.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn forgotten_bytes_are_found() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        forgotten(Io::Plain(tcp), listener.accept().await.unwrap().0).await;
    }

    #[tokio::test]
    async fn forgotten_bytes_are_found_below_tls() {
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        let mut trust = crate::Trust::empty();
        trust.add_pem(cert.pem().as_bytes()).unwrap();
        let der = rustls::pki_types::PrivateKeyDer::Pkcs8(key.serialize_der().into());
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let server = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], der)
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        let (far, _) = listener.accept().await.unwrap();
        let connector = TlsConnector::from(trust.config().unwrap());
        let (near, peer) = tokio::join!(
            connector.connect("localhost".try_into().unwrap(), Io::Plain(tcp)),
            TlsAcceptor::from(Arc::new(server)).accept(far)
        );
        let mut io = Io::Tls(Box::new(near.unwrap()));
        while !io.quiet() {
            sleep(Duration::from_millis(1)).await; // Takes the session tickets.
        }
        forgotten(io, peer.unwrap()).await;
    }
}
