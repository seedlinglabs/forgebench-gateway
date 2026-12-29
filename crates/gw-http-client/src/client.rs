//! One send: connect, write once, read the head, and turn everything but a 2xx into an error.

use crate::body::{Body, Conn, Framed};
use crate::dial::{self, Io};
use crate::errors::{Fail, Kind, MAX_ERROR_BODY, OMITTED, all_secrets, provider_error, too_busy};
use crate::evidence::request_id;
use crate::inflate::{Inflater, decode_all};
use crate::pool::{Key, Lease, Pool};
use crate::proxy::{Proxies, Proxy};
use crate::tls::Trust;
use crate::url::Url;
use crate::wire::{Framing, Head, MAX_HEAD, invalid, is_header_value, is_token};
use bytes::{Bytes, BytesMut};
use gw_types::{
    AttemptCx, AuthStyle, BoxFuture, ConfigError, GatewayError, Outbound, ProviderClient,
    ProviderReply, ReplyHead, Secret, Target,
};
use rustls::ClientConfig;
use std::fmt;
use std::future::poll_fn;
use std::io::IoSlice;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, sleep, timeout_at};

/// Sizes and times of the pools. The defaults are Python's
/// with its `aiohttp` transport.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Connections per origin, idle ones included.
    pub connections: usize,
    /// Idle connections per origin. As many as may be open: after a burst each one that was
    /// closed would cost the next burst a TLS handshake.
    pub idle: usize,
    /// How long an idle connection is kept.
    pub keep_alive: Duration,
    /// Longest wait for a place in the pool, and again for name lookup, TCP, proxy and TLS
    /// together.
    pub connect: Duration,
    /// Origins with a pinned address.
    pub pinned_origins: usize,
    /// Idle connections per pinned origin.
    pub pinned_idle: usize,
    /// Longest wait for the first line of a streamed reply. `None`: as long as the call may take.
    pub stream_start: Option<Duration>,
}

type Log = Arc<dyn Fn(&str) + Send + Sync>;

/// Counts and logs bytes of a provider that the runtime never told us about. There should be none.
#[derive(Clone, Default)]
pub struct LostEvents {
    /// How many so far.
    pub count: Arc<AtomicU64>,
    /// Receives a line for each.
    pub log: Option<Log>,
}

impl LostEvents {
    pub(crate) fn report(&self) {
        self.count.fetch_add(1, Ordering::Relaxed);
        if let Some(log) = &self.log {
            log("A provider's reply was waiting unread. The gateway found it and goes on");
        }
    }
}

impl fmt::Debug for LostEvents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LostEvents").field("count", &self.count).finish_non_exhaustive()
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 500,
            idle: 500,
            keep_alive: Duration::from_secs(120),
            connect: Duration::from_secs(5),
            pinned_origins: 64,
            pinned_idle: 8,
            stream_start: None,
        }
    }
}

/// Everything a [`Client`] needs.
#[derive(Debug)]
pub struct Options {
    /// Certificate authorities.
    pub trust: Trust,
    /// Forward proxies.
    pub proxies: Proxies,
    /// Pool sizes and times.
    pub limits: Limits,
    /// Sent unless the translator sets its own. `None` sends no such header.
    /// The default holds this crate's version. The gateway sets `forgebench-gateway/VERSION`
    /// with its own.
    pub user_agent: Option<String>,
    /// Ask for gzip and deflate. Compressed replies are decoded either way.
    pub accept_compressed: bool,
    /// Where lost events are counted and logged.
    pub lost: LostEvents,
}

impl Options {
    /// No proxies and the default limits.
    pub fn new(trust: Trust) -> Self {
        Self {
            trust,
            proxies: Proxies::default(),
            limits: Limits::default(),
            user_agent: Some(concat!("forgebench-gateway/", env!("CARGO_PKG_VERSION")).into()),
            accept_compressed: true,
            lost: LostEvents::default(),
        }
    }

    /// Read the proxy variables, `SSL_CERT_FILE` and `SSL_CERT_DIR`.
    pub fn from_env(vars: impl IntoIterator<Item = (String, String)>) -> Result<Self, ConfigError> {
        let vars: Vec<_> = vars.into_iter().collect();
        let get = |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| &**v);
        let trust = Trust::from_settings(get("SSL_CERT_FILE"), get("SSL_CERT_DIR"))?;
        Ok(Self { proxies: Proxies::from_env(vars)?, ..Self::new(trust) })
    }
}

/// The provider client. Share one per process.
pub struct Client {
    pool: Arc<Pool>,
    tls: Arc<ClientConfig>,
    proxies: Proxies,
    limits: Limits,
    user_agent: Option<String>,
    accept_compressed: bool,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client").field("limits", &self.limits).finish_non_exhaustive()
    }
}

/// What a [`Client::object`] request does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    /// Read. It has no body.
    Get,
    /// Create or change.
    Post,
    /// Delete. It has no body.
    Delete,
}

/// A request about something that the provider keeps: a file, a batch or a stored response.
///
/// The time limits are those of the [`AttemptCx`], as for every other request.
#[derive(Clone)]
pub struct ObjectRequest {
    /// HTTP method.
    pub method: Method,
    /// Absolute URL.
    pub url: String,
    /// Lowercase names. Never host, content-length, authorization or any key header.
    pub headers: Vec<(&'static str, String)>,
    /// Where the client puts the key.
    pub auth: AuthStyle,
    /// Written in order and never copied together, so that a multipart upload can put its own
    /// text around a file. Must be empty for GET and DELETE.
    pub body: Vec<Bytes>,
    /// Longest reply after decompression. A longer one is an error, at once if it says so
    /// itself and otherwise at the first byte too many.
    pub max_reply: u64,
    /// Ignore the configured proxies.
    pub direct: bool,
}

impl fmt::Debug for ObjectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not the URL either: it names a stored object.
        f.debug_struct("ObjectRequest")
            .field("method", &self.method)
            .field("body_len", &self.body.iter().map(Bytes::len).sum::<usize>())
            .field("max_reply", &self.max_reply)
            .field("direct", &self.direct)
            .finish_non_exhaustive()
    }
}

/// What a provider said, whatever its status. See [`Client::answer`].
#[derive(Debug)]
pub enum Answer {
    /// A 2xx whose body is still arriving.
    Reply(ProviderReply),
    /// Any other status.
    Refused(Box<Refusal>),
}

/// A refusal with its original text, for a caller that builds its own error from it.
pub struct Refusal {
    /// Status and headers. Not masked.
    pub head: ReplyHead,
    /// The whole explanation, decoded, or a fixed text if it was too long or damaged. Not masked.
    pub body: Bytes,
    /// The error that [`ProviderClient::send`] returns. Masked.
    pub error: GatewayError,
}

impl fmt::Debug for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The other fields can quote the credential.
        f.debug_struct("Refusal").field("error", &self.error).finish_non_exhaustive()
    }
}

/// Both kinds of request, as they are written.
struct Request<'a> {
    method: &'static str,
    url: &'a str,
    headers: &'a [(&'static str, String)],
    auth: AuthStyle,
    /// `None` sends no `content-length`.
    body: Option<Vec<&'a [u8]>>,
    max_reply: Option<u64>,
    direct: bool,
    /// The status of a refusal counts even if its explanation breaks off.
    keep_status: bool,
}

impl<'a> Request<'a> {
    fn post(out: &'a Outbound, cx: &AttemptCx) -> Self {
        Self {
            method: "POST",
            url: &out.url,
            headers: &out.headers,
            auth: out.auth,
            body: Some(out.body.parts()),
            max_reply: None,
            direct: false,
            // For a stream the status alone is worth more than its missing explanation.
            keep_status: cx.stream_idle.is_some(),
        }
    }

    fn object(object: &'a ObjectRequest) -> Self {
        let parts: Vec<&[u8]> =
            object.body.iter().map(|part| &part[..]).filter(|part| !part.is_empty()).collect();
        let method = match object.method {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Delete => "DELETE",
        };
        Self {
            method,
            url: &object.url,
            headers: &object.headers,
            auth: object.auth,
            body: (object.method == Method::Post || !parts.is_empty()).then_some(parts),
            max_reply: Some(object.max_reply),
            direct: object.direct,
            keep_status: true,
        }
    }
}

/// How the upload ended.
enum Upload {
    Whole,
    /// The provider refused before it had read everything.
    Refused,
    Broken(Fail),
}

impl Client {
    /// Check the options. This opens no connection.
    pub fn new(options: Options) -> Result<Self, ConfigError> {
        let Options { trust, proxies, limits, user_agent, accept_compressed, lost } = options;
        if limits.connections == 0 || limits.pinned_origins == 0 {
            return Err(ConfigError("Provider pools need at least one connection".into()));
        }
        if user_agent.as_deref().is_some_and(|v| v.is_empty() || !is_header_value(v)) {
            return Err(ConfigError("Invalid user agent".into()));
        }
        let tls = trust.config()?;
        Ok(Self {
            pool: Pool::new(limits.clone(), lost),
            tls,
            proxies,
            limits,
            user_agent,
            accept_compressed,
        })
    }

    /// Like [`ProviderClient::send`], but connect to exactly this address: no name lookup and
    /// no proxy. The caller has checked the address. The URL's name still decides the Host
    /// header and the certificate check. Only `https` is allowed.
    pub async fn send_pinned(
        &self,
        out: &Outbound,
        target: &Target,
        cx: &AttemptCx,
        pin: IpAddr,
    ) -> Result<ProviderReply, GatewayError> {
        self.run(Request::post(out, cx), target, cx, Some(pin)).await
    }

    /// Like [`ProviderClient::send`], but a refusal comes back with its headers and its text.
    /// An error means that no usable answer arrived.
    pub async fn answer(
        &self,
        out: &Outbound,
        target: &Target,
        cx: &AttemptCx,
    ) -> Result<Answer, GatewayError> {
        self.exchange(Request::post(out, cx), target, cx, None).await
    }

    /// GET, POST or DELETE something that the provider keeps.
    ///
    /// Everything is as in [`ProviderClient::send`]: pools, TLS, the proof of sending, one write
    /// at most, only 2xx as a reply, and masked errors. A GET isn't repeated either. After a
    /// refusal the status is reported even if the connection broke inside its explanation.
    pub async fn object(
        &self,
        request: ObjectRequest,
        target: &Target,
        cx: &AttemptCx,
    ) -> Result<ProviderReply, GatewayError> {
        self.run(Request::object(&request), target, cx, None).await
    }

    /// Refuse new requests and close idle connections. Replies in progress may finish.
    pub fn close(&self) {
        self.pool.close();
    }

    /// (busy, idle) connections now.
    pub fn connections(&self) -> (usize, usize) {
        self.pool.counts()
    }

    async fn run(
        &self,
        out: Request<'_>,
        target: &Target,
        cx: &AttemptCx,
        pin: Option<IpAddr>,
    ) -> Result<ProviderReply, GatewayError> {
        match self.exchange(out, target, cx, pin).await? {
            Answer::Reply(reply) => Ok(reply),
            Answer::Refused(refusal) => Err(refusal.error),
        }
    }

    async fn exchange(
        &self,
        out: Request<'_>,
        target: &Target,
        cx: &AttemptCx,
        pin: Option<IpAddr>,
    ) -> Result<Answer, GatewayError> {
        let mut secrets = all_secrets(&target.key, &cx.secrets);
        let url = Url::parse(out.url).map_err(|e| {
            Fail::new(Kind::LocalProtocolError, e)
                .unanswered(cx.sent(), secrets.iter().map(Secret::expose))
        })?;
        let proxy = if pin.is_some() || out.direct { None } else { self.proxies.for_url(&url) };
        if let Some(proxy) = proxy {
            secrets.extend(proxy.secrets.iter().cloned());
        }
        let shown = || secrets.iter().map(Secret::expose);
        // Reads the flag after the failure, so it covers this send and any before it.
        let unanswered = |fail: Fail| fail.unanswered(cx.sent(), shown());

        if pin.is_some() && !url.https {
            let why = "Pinned requests require https";
            return Err(unanswered(Fail::new(Kind::LocalProtocolError, why)));
        }
        let head =
            self.request_head(&out, &url, proxy.map(|p| &**p), &target.key).map_err(unanswered)?;
        let (lease, io) = self
            .connect(&url, pin, proxy.map(|p| &**p), &target.key, cx)
            .await
            .map_err(unanswered)?;
        if Instant::now() >= cx.deadline {
            return Err(unanswered(Fail::deadline())); // Without starting to write.
        }

        let conn = Conn { io, lease, buf: BytesMut::new() };
        let (head, mut framed) = match timeout_at(
            cx.deadline,
            exchange(conn, &head, &out, cx, self.limits.stream_start),
        )
        .await
        {
            Ok(result) => result.map_err(unanswered)?,
            Err(_) => return Err(unanswered(Fail::deadline())),
        };
        let exposed: Vec<&str> = shown().collect();
        if out.method == "POST"
            && let Some((provider, id)) =
                request_id(target.family, out.url, &head.reply.headers, &exposed)
        {
            cx.evidence.observe(provider, id);
        }
        cx.note_reply(&head.reply.headers, shown());
        let status = head.reply.status;
        if !(200..300).contains(&status) {
            let body = match timeout_at(cx.deadline, error_body(&mut framed, &head)).await {
                Ok(Ok(body)) => {
                    if too_busy(target.family, status, &body) {
                        cx.mark_busy();
                    }
                    body
                }
                Ok(Err(_)) if out.keep_status => Vec::new(),
                Ok(Err(fail)) => return Err(unanswered(fail)),
                Err(_) => return Err(unanswered(Fail::deadline())),
            };
            let error = provider_error(status, &head.reply.headers, &body, shown());
            let refusal = Refusal { head: head.reply, body: body.into(), error };
            return Ok(Answer::Refused(Box::new(refusal)));
        }
        let inflater = Inflater::for_encoding(&head.joined("content-encoding"))
            .map_err(|why| Fail::new(Kind::DecodingError, why).accepted(shown()))?;
        // A compressed length says little about the decoded one.
        if let (Framing::Length(n), Some(max), None) = (&framed.framing, out.max_reply, &inflater)
            && *n > max
        {
            return Err(Fail::too_large().accepted(shown()));
        }
        if let (Some(_), Some(conn)) = (cx.stream_idle, &framed.conn) {
            conn.io.quick_ack();
        }
        let body = Body {
            framed,
            inflater,
            packed: Bytes::new(),
            deadline: cx.deadline,
            idle: cx.stream_idle,
            idle_until: None,
            started: false,
            failed: None,
            left: out.max_reply,
            secrets,
        };
        Ok(Answer::Reply(ProviderReply { head: head.reply, body: Box::new(body) }))
    }

    /// A connection that is ready to write to. Tries again only here, where nothing was sent.
    async fn connect(
        &self,
        url: &Url,
        pin: Option<IpAddr>,
        proxy: Option<&Proxy>,
        secret: &Secret,
        cx: &AttemptCx,
    ) -> Result<(Lease, Io), Fail> {
        let key = Key { https: url.https, host: url.host.clone(), port: url.port, pin };
        let limited =
            |fail: Fail| if Instant::now() >= cx.deadline { Fail::deadline() } else { fail };
        let limit = || cx.deadline.min(Instant::now() + self.limits.connect);
        let mut attempt = 1;
        loop {
            if Instant::now() >= cx.deadline {
                return Err(Fail::deadline());
            }
            let fail = match timeout_at(limit(), self.pool.acquire(&key, secret)).await {
                Ok(Ok((lease, Some(io)))) => return Ok((lease, io)),
                Ok(Ok((lease, None))) => {
                    match timeout_at(
                        limit(),
                        dial::connect(url, pin, proxy, &self.tls, lease.lookups()),
                    )
                    .await
                    {
                        Ok(Ok(io)) => return Ok((lease, io)),
                        Ok(Err(fail)) => fail,
                        Err(_) => limited(Fail::new(
                            Kind::ConnectTimeout,
                            "Provider connection timed out",
                        )),
                    }
                }
                Ok(Err(fail)) => fail,
                Err(_) => limited(Fail::new(Kind::PoolTimeout, "Provider pool timed out")),
            };
            let again =
                matches!(fail.kind, Kind::PoolTimeout | Kind::ConnectTimeout | Kind::ConnectError);
            if !again || attempt >= cx.max_connects.min(3) {
                return Err(fail);
            }
            let pause = Duration::from_millis(50) * u32::from(attempt);
            if timeout_at(cx.deadline, sleep(pause)).await.is_err() {
                return Err(Fail::deadline());
            }
            attempt += 1;
        }
    }

    fn request_head(
        &self,
        out: &Request<'_>,
        url: &Url,
        proxy: Option<&Proxy>,
        key: &Secret,
    ) -> Result<Vec<u8>, Fail> {
        let bad = |why| Fail::new(Kind::LocalProtocolError, why);
        if out.method != "POST" && out.body.is_some() {
            return Err(bad("Only a POST has a body"));
        }
        let mut head = Vec::with_capacity(512);
        let mut add =
            |parts: &[&str]| parts.iter().for_each(|p| head.extend_from_slice(p.as_bytes()));
        let authority = url.authority();
        // A proxy that forwards plain HTTP needs the whole URL. A tunnel looks like no proxy.
        match proxy.filter(|_| !url.https) {
            None => add(&[out.method, " ", &url.path, " HTTP/1.1\r\nhost: ", &authority, "\r\n"]),
            Some(proxy) => {
                add(&[
                    out.method,
                    " http://",
                    &authority,
                    &url.path,
                    " HTTP/1.1\r\nhost: ",
                    &authority,
                    "\r\n",
                ]);
                if let Some(value) = &proxy.authorization {
                    add(&["proxy-authorization: ", value.expose(), "\r\n"]);
                }
            }
        }
        let given = |name: &str| out.headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));
        for (name, value) in [
            ("accept", Some("*/*")),
            ("accept-encoding", self.accept_compressed.then_some("gzip, deflate")),
            ("user-agent", self.user_agent.as_deref()),
        ] {
            if let Some(value) = value.filter(|_| !given(name)) {
                add(&[name, ": ", value, "\r\n"]);
            }
        }
        for (i, (name, value)) in out.headers.iter().enumerate() {
            const OURS: [&str; 14] = [
                "host",
                "content-length",
                "transfer-encoding",
                "connection",
                "upgrade",
                "te",
                "expect",
                "cookie",
                "authorization",
                "proxy-authorization",
                "x-api-key",
                "api-key",
                "x-goog-api-key",
                "xi-api-key",
            ];
            if OURS.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                return Err(bad("A translator set a header that belongs to the client"));
            }
            if out.headers[..i].iter().any(|(n, _)| n.eq_ignore_ascii_case(name)) {
                return Err(bad("Repeated header"));
            }
            if !is_token(name) || !is_header_value(value) {
                return Err(bad("Illegal header"));
            }
            add(&[name, ": ", value, "\r\n"]);
        }
        let secret = key.expose();
        if secret.is_empty() || !is_header_value(secret) {
            return Err(bad("The provider credential can't be sent in a header"));
        }
        let name = match out.auth {
            AuthStyle::Bearer => "authorization: Bearer ",
            AuthStyle::DeepgramToken => "authorization: Token ",
            AuthStyle::XApiKey => "x-api-key: ",
            AuthStyle::ApiKey => "api-key: ",
            AuthStyle::GoogApiKey => "x-goog-api-key: ",
            AuthStyle::XiApiKey => "xi-api-key: ",
        };
        add(&[name, secret, "\r\n"]);
        if let Some(body) = &out.body {
            let length: usize = body.iter().map(|part| part.len()).sum();
            add(&["content-length: ", &length.to_string(), "\r\n"]);
        }
        add(&["\r\n"]);
        Ok(head)
    }
}

impl ProviderClient for Client {
    fn send<'a>(
        &'a self,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(async move { self.run(Request::post(&out, cx), target, cx, None).await })
    }
}

/// Write the request and read the reply's head. From the first line on, a byte may be out.
async fn exchange(
    mut conn: Conn,
    head: &[u8],
    out: &Request<'_>,
    cx: &AttemptCx,
    start: Option<Duration>,
) -> Result<(Head, Framed), Fail> {
    let mut slices = vec![IoSlice::new(head)];
    slices.extend(out.body.iter().flatten().map(|p| IoSlice::new(p)));
    cx.mark_sent();
    let upload = upload(&mut conn, &mut slices).await;
    let read = read_head(&mut conn);
    let mut head = match upload {
        Upload::Whole | Upload::Refused => match start.filter(|_| cx.stream_idle.is_some()) {
            Some(start) => tokio::time::timeout(start, read).await.map_err(|_| {
                Fail::new(Kind::ReadTimeout, "The provider did not begin its stream in time")
            })??,
            None => read.await?,
        },
        // The provider can have refused the request before it stopped reading.
        Upload::Broken(ref fail) => {
            match tokio::time::timeout(Duration::from_secs(1), read).await {
                Ok(Ok(head)) if head.reply.status >= 300 => head,
                _ => return Err(fail.clone()),
            }
        }
    };
    let reusable = head.keep && matches!(upload, Upload::Whole);
    let framing = std::mem::replace(&mut head.framing, Framing::Done);
    Ok((head, Framed { conn: Some(conn), framing, reusable }))
}

/// Write everything, and notice a refusal while the provider isn't reading.
async fn upload(conn: &mut Conn, mut slices: &mut [IoSlice<'_>]) -> Upload {
    let broken =
        |e: std::io::Error| Upload::Broken(Fail::new(Kind::WriteError, e.kind().to_string()));
    poll_fn(|cx| {
        loop {
            let io = Pin::new(&mut conn.io);
            if slices.is_empty() {
                match io.poll_flush(cx) {
                    Poll::Ready(Ok(())) => return Poll::Ready(Upload::Whole),
                    Poll::Ready(Err(e)) => return Poll::Ready(broken(e)),
                    Poll::Pending => break,
                }
            }
            match io.poll_write_vectored(cx, slices) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(broken(std::io::ErrorKind::WriteZero.into()));
                }
                Poll::Ready(Ok(n)) => IoSlice::advance_slices(&mut slices, n),
                Poll::Ready(Err(e)) => return Poll::Ready(broken(e)),
                Poll::Pending => break,
            }
        }
        while conn.buf.len() < MAX_HEAD {
            let mut space = [0; 4096];
            let mut read = ReadBuf::new(&mut space);
            match Pin::new(&mut conn.io).poll_read(cx, &mut read) {
                Poll::Pending => break,
                Poll::Ready(Err(e)) => return Poll::Ready(broken(e)),
                Poll::Ready(Ok(())) if read.filled().is_empty() => {
                    return Poll::Ready(Upload::Broken(invalid(
                        "Provider closed the connection during the upload",
                    )));
                }
                Poll::Ready(Ok(())) => conn.buf.extend_from_slice(read.filled()),
            }
            if refused(&conn.buf) {
                return Poll::Ready(Upload::Refused);
            }
        }
        Poll::Pending
    })
    .await
}

/// A final status from 300 on. A 2xx before the end of the upload changes nothing: the
/// provider may still want the rest.
fn refused(buf: &[u8]) -> bool {
    let (mut copy, mut seen) = (BytesMut::from(buf), 0);
    loop {
        match Head::take(&mut copy, &mut seen) {
            Ok(Some(head)) if head.reply.status < 200 => {}
            Ok(Some(head)) => return head.reply.status >= 300,
            Ok(None) => return false,
            Err(_) => return true, // Not HTTP. Reading the head will say so.
        }
    }
}

async fn read_head(conn: &mut Conn) -> Result<Head, Fail> {
    let (mut seen, mut interim) = (0, 0);
    loop {
        match Head::take(&mut conn.buf, &mut seen)? {
            Some(head) if head.reply.status >= 200 => return Ok(head),
            Some(_) if interim == 16 => return Err(invalid("Too many interim responses")),
            Some(_) => {
                interim += 1;
                continue;
            }
            None => {}
        }
        if !conn.fill().await? {
            return Err(invalid("Server disconnected without sending a response."));
        }
    }
}

/// The complete explanation of an error, or a fixed text if it is too long or damaged.
async fn error_body(framed: &mut Framed, head: &Head) -> Result<Vec<u8>, Fail> {
    if matches!(framed.framing, Framing::Length(n) if n > MAX_ERROR_BODY as u64) {
        return Ok(OMITTED.to_vec());
    }
    let mut raw = Vec::new();
    while let Some(chunk) = framed.next().await? {
        if raw.len() + chunk.len() > MAX_ERROR_BODY {
            return Ok(OMITTED.to_vec());
        }
        raw.extend_from_slice(&chunk);
    }
    let encoding = head.joined("content-encoding");
    Ok(decode_all(raw, &encoding, MAX_ERROR_BODY).unwrap_or_else(|| OMITTED.to_vec()))
}
