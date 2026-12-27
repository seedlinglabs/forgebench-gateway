//! Certificates, scripted servers and requests for the tests.
#![allow(dead_code)]

pub mod cut;

use bytes::Bytes;
use gw_http_client::{Client, Options, Trust};
use gw_types::{AttemptCx, AuthStyle, Body, Destination, Family, Outbound, Secret, Target};
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, date_time_ymd};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::time::Instant;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio_rustls::rustls::{self, ServerConfig};

pub const KEY: &str = "synthetic-key-0123456789";
pub const OK: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 7\r\n\r\n{\"a\":1}";

pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}
pub type Stream = Box<dyn Duplex>;

/// A certificate authority.
pub struct Ca {
    issuer: Issuer<'static, KeyPair>,
    pub pem: String,
}

impl Ca {
    pub fn new(name: &str) -> Self {
        let mut params = CertificateParams::new(vec![]).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params.distinguished_name.push(rcgen::DnType::CommonName, name);
        let key = KeyPair::generate().unwrap();
        let pem = params.self_signed(&key).unwrap().pem();
        Self { issuer: Issuer::new(params, key), pem }
    }

    pub fn server(&self, names: &[&str]) -> Arc<ServerConfig> {
        self.dated(names, 2020, 2100)
    }

    pub fn dated(&self, names: &[&str], from: i32, to: i32) -> Arc<ServerConfig> {
        let (params, key) = leaf(names, from, to);
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        config(cert.der().clone(), &key, rustls::DEFAULT_VERSIONS)
    }

    pub fn tls12(&self, names: &[&str]) -> Arc<ServerConfig> {
        let (params, key) = leaf(names, 2020, 2100);
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        config(cert.der().clone(), &key, &[&rustls::version::TLS12])
    }
}

fn leaf(names: &[&str], from: i32, to: i32) -> (CertificateParams, KeyPair) {
    let mut params =
        CertificateParams::new(names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>()).unwrap();
    params.not_before = date_time_ymd(from, 1, 1);
    params.not_after = date_time_ymd(to, 1, 1);
    (params, KeyPair::generate().unwrap())
}

/// A certificate that signs itself, and its PEM text.
pub fn self_signed(names: &[&str], ca: bool) -> (Arc<ServerConfig>, String) {
    let (mut params, key) = leaf(names, 2020, 2100);
    if ca {
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    }
    let cert = params.self_signed(&key).unwrap();
    (config(cert.der().clone(), &key, rustls::DEFAULT_VERSIONS), cert.pem())
}

fn config(
    cert: rustls::pki_types::CertificateDer<'static>,
    key: &KeyPair,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> Arc<ServerConfig> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let builder =
        ServerConfig::builder_with_provider(provider).with_protocol_versions(versions).unwrap();
    Arc::new(builder.with_no_client_auth().with_single_cert(vec![cert], key).unwrap())
}

/// A listener that hands every connection, after TLS if any, to `handler` with its number.
pub struct Server {
    pub address: SocketAddr,
    pub accepted: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub async fn start<F, R>(tls: Option<Arc<ServerConfig>>, handler: F) -> Self
    where
        F: Fn(Stream, usize) -> R + Send + Sync + 'static,
        R: Future<Output = ()> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let (count, handler) = (accepted.clone(), Arc::new(handler));
        let task = tokio::spawn(async move {
            loop {
                // Ending here would close the listener and reset everyone who waits. A test
                // that runs out of descriptors must say so.
                let tcp = match listener.accept().await {
                    Ok((tcp, _)) => tcp,
                    Err(e) => {
                        eprintln!("the test server can't accept: {e}");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                };
                let n = count.fetch_add(1, Ordering::SeqCst);
                let (tls, handler) = (tls.clone(), handler.clone());
                tokio::spawn(async move {
                    let _ = tcp.set_nodelay(true);
                    match tls {
                        None => handler(Box::new(tcp), n).await,
                        Some(tls) => {
                            if let Ok(stream) = TlsAcceptor::from(tls).accept(tcp).await {
                                handler(Box::new(stream), n).await;
                            }
                        }
                    }
                });
            }
        });
        Self { address, accepted, task }
    }

    /// Answers every request with the same bytes.
    pub async fn fixed(tls: Option<Arc<ServerConfig>>, reply: &'static [u8]) -> Self {
        Self::start(tls, move |mut s, _| async move {
            while read_request(&mut s).await.is_some() {
                if s.write_all(reply).await.is_err() || s.flush().await.is_err() {
                    return;
                }
            }
        })
        .await
    }

    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    pub fn url(&self, scheme: &str, host: &str) -> String {
        format!("{scheme}://{host}:{}/v1/x", self.address.port())
    }
}

/// Head and body of one request, or `None` at the end of the connection.
pub async fn read_request(stream: &mut (impl AsyncRead + Unpin)) -> Option<(String, Vec<u8>)> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    let head = String::from_utf8(head).unwrap();
    let length = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length: "))
        .map_or(0, |n| n.parse().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.ok()?;
    Some((head, body))
}

pub fn outbound(url: &str, body: impl Into<Bytes>) -> Outbound {
    let headers = vec![("content-type", "application/json".to_owned())];
    Outbound { url: url.into(), headers, auth: AuthStyle::Bearer, body: Body::Owned(body.into()) }
}

pub fn target(key: &str) -> Target {
    Target {
        family: Family("openai"),
        model: "m".into(),
        key: Secret::new(key),
        destination: Destination::Fixed,
        timeout: Duration::from_secs(10),
        replicas: vec![],
    }
}

pub fn cx(seconds: f64) -> AttemptCx {
    AttemptCx::new(Instant::now() + Duration::from_secs_f64(seconds))
}

pub fn stream_cx(seconds: f64, idle: f64) -> AttemptCx {
    AttemptCx { stream_idle: Some(Duration::from_secs_f64(idle)), ..cx(seconds) }
}

pub fn trusting(pem: &str) -> Trust {
    let mut trust = Trust::empty();
    if !pem.is_empty() {
        trust.add_pem(pem.as_bytes()).unwrap();
    }
    trust
}

pub fn client(pem: &str) -> Client {
    client_with(pem, |_| {})
}

pub fn client_with(pem: &str, change: impl FnOnce(&mut Options)) -> Client {
    let mut options = Options::new(trusting(pem));
    change(&mut options);
    Client::new(options).unwrap()
}
