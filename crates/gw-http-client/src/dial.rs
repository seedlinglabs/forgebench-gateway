//! From a name to a connection that is ready for a request. No request byte is written here,
//! so every failure in this file proves that nothing was sent.

use crate::errors::{Fail, Kind};
use crate::proxy::Proxy;
use crate::url::Url;
use crate::wire::Head;
use bytes::BytesMut;
use gw_types::Secret;
use rustls::pki_types::ServerName;
use rustls::{CertificateError, ClientConfig};
use socket2::{SockRef, TcpKeepalive};
use std::collections::VecDeque;
use std::io::{self, IoSlice};
use std::mem::MaybeUninit;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// Head start of each address over the next one (RFC 8305).
const STAGGER: Duration = Duration::from_millis(250);

/// A connection. TLS can run inside TLS when the proxy itself uses it.
pub(crate) enum Io {
    Plain(TcpStream),
    Tls(Box<TlsStream<Io>>),
}

impl Io {
    fn tcp(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => tls.get_ref().0.tcp(),
        }
    }

    fn tcp_mut(&mut self) -> &mut TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => tls.get_mut().0.tcp_mut(),
        }
    }

    /// Whether the kernel holds something that we haven't read: bytes, the end or an error. The
    /// runtime isn't asked.
    pub fn unread(&self) -> bool {
        let peeked = SockRef::from(self.tcp()).peek(&mut [MaybeUninit::uninit()]);
        !matches!(peeked, Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted))
    }

    /// Give the same socket to the runtime as if it were new, so that it looks again.
    pub fn register_again(&mut self) -> io::Result<()> {
        let tcp = self.tcp_mut();
        let same: std::net::TcpStream = SockRef::from(&*tcp).try_clone()?.into();
        *tcp = TcpStream::from_std(same)?;
        Ok(())
    }

    /// Whether the runtime believes that there is something to read.
    #[cfg(test)]
    pub fn known(&self) -> bool {
        self.tcp().try_io(tokio::io::Interest::READABLE, || Ok(())).is_ok()
    }

    /// Make the runtime forget that there is something to read, as a lost event would.
    #[cfg(test)]
    pub fn forget(&self) -> bool {
        let nothing = || Err::<(), _>(io::ErrorKind::WouldBlock.into());
        self.tcp().try_io(tokio::io::Interest::READABLE, nothing).is_err()
    }

    /// Nothing has arrived since the last reply. Anything else means that the peer closed the
    /// connection or is out of step. The kernel is asked directly, because the runtime can be
    /// a moment behind.
    pub fn quiet(&mut self) -> bool {
        let silent = |tcp: &TcpStream| {
            let peeked = SockRef::from(tcp).peek(&mut [MaybeUninit::uninit()]);
            matches!(peeked, Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        };
        if matches!(self, Self::Tls(_)) {
            // Lets the TLS layer take session tickets, which servers send at any time.
            let (mut byte, mut cx) = ([0], Context::from_waker(Waker::noop()));
            if Pin::new(&mut *self).poll_read(&mut cx, &mut ReadBuf::new(&mut byte)).is_ready() {
                return false;
            }
        }
        silent(self.tcp())
    }

    /// Acknowledge the reply head at once, so that the provider's first small event isn't held
    /// back by a delayed acknowledgement. Linux makes this a one-time hint.
    pub fn quick_ack(&self) {
        #[cfg(target_os = "linux")]
        let _ = SockRef::from(self.tcp()).set_tcp_quickack(true);
    }
}

impl AsyncRead for Io {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Io {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write_vectored(cx, bufs),
            Self::Tls(s) => Pin::new(s).poll_write_vectored(cx, bufs),
        }
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

fn failed(detail: impl Into<String>) -> Fail {
    Fail::new(Kind::ConnectError, detail)
}

/// Connect to `url`, or to its proxy and through it. `pin` replaces the name lookup and is
/// never combined with a proxy.
pub(crate) async fn connect(
    url: &Url,
    pin: Option<IpAddr>,
    proxy: Option<&Proxy>,
    tls: &Arc<ClientConfig>,
    lookups: &Arc<Semaphore>,
) -> Result<Io, Fail> {
    let Some(proxy) = proxy else {
        let io = Io::Plain(tcp(&url.host, url.port, pin, lookups).await?);
        return if url.https { secure(io, &url.host, tls).await } else { Ok(io) };
    };
    let mut io = Io::Plain(tcp(&proxy.host, proxy.port, None, lookups).await?);
    if proxy.https {
        io = secure(io, &proxy.host, tls).await?;
    }
    if url.https {
        tunnel(&mut io, &url.host_port(), proxy.authorization.as_ref()).await?;
        io = secure(io, &url.host, tls).await?;
    }
    Ok(io)
}

/// Look a name up. The place is held until the lookup really ends, even if the caller has left.
async fn lookup(host: &str, port: u16, limit: &Arc<Semaphore>) -> Result<Vec<SocketAddr>, Fail> {
    let lost = || failed("Name lookup failed");
    let permit = limit.clone().acquire_owned().await.map_err(|_| lost())?;
    let host = host.to_owned();
    let task = tokio::spawn(async move {
        let found = tokio::net::lookup_host((host, port)).await.map(Iterator::collect);
        drop(permit);
        found
    });
    task.await.map_err(|_| lost())?.map_err(|_| lost())
}

/// Notice a path that died without a word, such as a lost entry in an address translation. A
/// provider may think for minutes, so its silence means nothing, but its kernel always answers.
/// After 20 s of silence it is asked every 10 s, and three missing answers end the connection.
/// Without this, such a call would wait for its whole time limit. An idle connection of the pool
/// that has died is found the same way, before the next request is written to it.
fn watch_path(stream: &TcpStream) {
    let ask = TcpKeepalive::new().with_time(Duration::from_secs(20));
    let ask = ask.with_interval(Duration::from_secs(10)).with_retries(3);
    // Best effort: a connection works without it. No `TCP_USER_TIMEOUT`: it would also end an
    // upload that a healthy provider reads slowly.
    let _ = SockRef::from(stream).set_tcp_keepalive(&ask);
}

async fn tcp(
    host: &str,
    port: u16,
    pin: Option<IpAddr>,
    lookups: &Arc<Semaphore>,
) -> Result<TcpStream, Fail> {
    let found: Vec<SocketAddr> = match pin.or_else(|| host.parse().ok()) {
        Some(ip) => vec![(ip, port).into()],
        None => lookup(host, port, lookups).await?,
    };
    // Alternate between the families, starting with the resolver's first choice.
    let first = found.first().is_some_and(SocketAddr::is_ipv6);
    let (mut a, mut b): (VecDeque<_>, VecDeque<_>) =
        found.into_iter().partition(|x| x.is_ipv6() == first);
    let mut waiting = VecDeque::new();
    while !(a.is_empty() && b.is_empty()) {
        waiting.extend(a.pop_front().into_iter().chain(b.pop_front()));
    }
    let mut last = failed("The name has no address");
    let mut tries = JoinSet::new(); // Dropping it ends the attempts that lost.
    loop {
        if let Some(address) = waiting.pop_front() {
            tries.spawn(TcpStream::connect(address));
        }
        tokio::select! {
            done = tries.join_next() => match done {
                Some(Ok(Ok(stream))) => {
                    let _ = stream.set_nodelay(true);
                    watch_path(&stream);
                    return Ok(stream);
                }
                Some(Ok(Err(e))) => last = failed(connect_reason(&e)),
                Some(Err(_)) => last = failed("Connection attempt ended"),
                None => return Err(last),
            },
            () = tokio::time::sleep(STAGGER), if !waiting.is_empty() => {}
        }
    }
}

/// `ErrorKind` has no name for the one cause that an operator can fix.
fn connect_reason(error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(23 | 24) => "too many open files".into(), // ENFILE and EMFILE
        _ => error.kind().to_string(),
    }
}

async fn secure(io: Io, host: &str, tls: &Arc<ClientConfig>) -> Result<Io, Fail> {
    let name =
        ServerName::try_from(host.to_owned()).map_err(|_| failed("Invalid TLS server name"))?;
    match TlsConnector::from(tls.clone()).connect(name, io).await {
        Ok(stream) => Ok(Io::Tls(Box::new(stream))),
        Err(e) => Err(failed(tls_reason(&e))),
    }
}

/// Fixed texts: the original ones can name internal hosts.
fn tls_reason(error: &io::Error) -> &'static str {
    use CertificateError as C;
    match error.get_ref().and_then(|e| e.downcast_ref::<rustls::Error>()) {
        Some(rustls::Error::InvalidCertificate(why)) => match why {
            C::Expired | C::ExpiredContext { .. } => "Certificate has expired",
            C::NotValidYet | C::NotValidYetContext { .. } => "Certificate is not valid yet",
            C::NotValidForName | C::NotValidForNameContext { .. } => {
                "Certificate is for another host"
            }
            C::UnknownIssuer => "Certificate is from an unknown authority",
            _ => "Certificate is invalid",
        },
        Some(_) => "TLS handshake failed",
        None => "Connection lost during the TLS handshake",
    }
}

/// Ask the proxy for a tunnel. The proxy sees the provider's name and nothing of the request.
async fn tunnel(io: &mut Io, target: &str, authorization: Option<&Secret>) -> Result<(), Fail> {
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nAccept: */*\r\n");
    if let Some(value) = authorization {
        request.push_str(&format!("Proxy-Authorization: {}\r\n", value.expose()));
    }
    request.push_str("\r\n");
    let broken = |_| failed("Proxy closed the connection");
    io.write_all(request.as_bytes()).await.map_err(broken)?;
    io.flush().await.map_err(broken)?;
    let (mut buf, mut seen) = (BytesMut::new(), 0);
    let bad = |fail: Fail| Fail::new(Kind::ProxyError, fail.detail);
    loop {
        match Head::take(&mut buf, &mut seen).map_err(bad)? {
            Some(head) if head.reply.status < 200 => continue,
            Some(head) if head.reply.status < 300 => break,
            Some(head) => {
                return Err(Fail::new(
                    Kind::ProxyError,
                    format!("{} {}", head.reply.status, head.reason),
                ));
            }
            None => {}
        }
        if io.read_buf(&mut buf).await.map_err(broken)? == 0 {
            return Err(failed("Proxy closed the connection"));
        }
    }
    // In TLS the client speaks first.
    if buf.is_empty() {
        Ok(())
    } else {
        Err(Fail::new(Kind::ProxyError, "Unexpected data from the proxy"))
    }
}
