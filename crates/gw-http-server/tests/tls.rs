//! TLS with a certificate made on the spot.
#![allow(missing_docs)]
mod common;
use common::*;
use gw_http_server::{Config, tls};
use rustls::pki_types::{CertificateDer, ServerName};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};

struct Files {
    dir: std::path::PathBuf,
    cert: CertificateDer<'static>,
}

fn files(name: &str) -> Files {
    let made = rcgen::generate_simple_self_signed(["localhost".to_owned()]).unwrap();
    let dir = std::env::temp_dir().join(format!("gw-http-server-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (cert, key) = (made.cert.pem(), made.signing_key.serialize_pem());
    std::fs::write(dir.join("cert.pem"), &cert).unwrap();
    std::fs::write(dir.join("key.pem"), &key).unwrap();
    std::fs::write(dir.join("both.pem"), key + &cert).unwrap();
    Files { dir, cert: made.cert.der().clone() }
}

fn connector(cert: &CertificateDer<'static>, protocols: &[&[u8]], old: bool) -> TlsConnector {
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.clone()).unwrap();
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let versions: &[_] = if old { &[&rustls::version::TLS12] } else { &[&rustls::version::TLS13] };
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = protocols.iter().map(|p| p.to_vec()).collect();
    TlsConnector::from(Arc::new(config))
}

async fn connect(s: &Running, c: &TlsConnector) -> std::io::Result<Client<TlsStream<TcpStream>>> {
    let tcp = TcpStream::connect(s.address).await?;
    tcp.set_nodelay(true)?;
    c.connect(ServerName::try_from("localhost").unwrap(), tcp).await.map(Client::new)
}

#[tokio::test]
async fn requests_streams_and_disconnects() {
    let f = files("requests");
    let tls = tls::load(&f.dir.join("cert.pem"), Some(&f.dir.join("key.pem"))).unwrap();
    let head_timeout = Duration::from_millis(500);
    let s = Running::new(Config { tls: Some(tls), head_timeout, ..Config::default() });
    for old in [false, true] {
        let connector = connector(&f.cert, &[b"h2", b"http/1.1"], old);
        for reused in [false, true] {
            let mut c = connect(&s, &connector).await.unwrap();
            assert_eq!(c.s.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
            assert_eq!(c.ask(post("/p", "hello")).await.text(), "POST /p - 5:hello");
            let resumed = c.s.get_ref().1.handshake_kind() == Some(rustls::HandshakeKind::Resumed);
            assert_eq!(resumed, reused);
            // 5 MiB each way.
            let big = "b".repeat(5 * MIB);
            let r = c.ask(post("/p", &big)).await;
            assert!(r.text().ends_with(&big));
            // Each chunk leaves at once, not when a record is full.
            c.send(get("/drip")).await;
            c.head().await;
            for _ in 0..5 {
                let (t, data) = seconds(c.chunk()).await;
                assert!(data == b"xxx" && t < 0.2, "{t}");
            }
            s.app.notes.lock().unwrap().clear();
            c.s.shutdown().await.unwrap();
            let (t, ()) = seconds(s.app.until("gone")).await;
            assert!(t < 0.2, "{t}");
        }
    }
    // Clients that never start TLS don't stay.
    let (t, got) = seconds(s.all("")).await;
    assert!(got.is_empty() && t < 1.0, "{t}");
    s.all(get("/")).await;
    assert!(connect(&s, &connector(&f.cert, &[b"h2"], false)).await.is_err());
    assert_eq!(s.finish().await.cut, 0);
}

#[test]
fn files_and_mistakes() {
    let (a, b) = (files("a"), files("b"));
    assert!(tls::load(&a.dir.join("both.pem"), None).is_ok());
    for (cert, key) in [
        (a.dir.join("none.pem"), None),
        (a.dir.join("cert.pem"), None),
        (a.dir.join("key.pem"), Some(a.dir.join("key.pem"))),
        (a.dir.join("cert.pem"), Some(b.dir.join("key.pem"))),
    ] {
        let error = tls::load(&cert, key.as_deref()).unwrap_err().to_string();
        assert!(!error.contains("/tmp"), "{error}");
    }
}
