//! Certificates, names, proxies and pinned addresses. Every refusal here happens before the
//! request is written, so it must prove that nothing was sent.

mod common;

use common::{
    Ca, KEY, OK, Server, client, client_with, cx, outbound, read_request, self_signed, target,
};
use gw_http_client::{Client, Options, Proxies, Trust, read_all};
use gw_types::{ErrorKind, GatewayError, Proof, ProviderClient, Sent};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional};
use tokio::net::TcpStream;
use tokio_rustls::rustls::ServerConfig;

async fn fetch(client: &Client, url: &str) -> Result<String, GatewayError> {
    let (target, cx) = (target(KEY), cx(5.0));
    let result = async {
        let mut reply = client.send(outbound(url, "{}"), &target, &cx).await?;
        read_all(&mut *reply.body, 1 << 20).await
    };
    let result = result.await;
    if let Err(e) = &result {
        assert_eq!(e.sent, cx.sent());
    }
    result.map(|b| String::from_utf8(b.to_vec()).unwrap())
}

fn assert_unsent(result: Result<String, GatewayError>, message: &str) {
    let e = result.unwrap_err();
    assert_eq!(
        (e.kind, e.status, e.sent, e.proof),
        (ErrorKind::Transport, None, Sent::No, Proof::Unsent)
    );
    assert_eq!(e.message, message);
}

/// A server that counts the connections that got through the handshake.
async fn counted(tls: Arc<ServerConfig>) -> (Server, Arc<AtomicUsize>) {
    let n = Arc::new(AtomicUsize::new(0));
    let count = n.clone();
    let server = Server::start(Some(tls), move |mut s, _| {
        let count = count.clone();
        async move {
            while read_request(&mut s).await.is_some() {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(OK).await;
                let _ = s.flush().await;
            }
        }
    })
    .await;
    (server, n)
}

#[tokio::test]
async fn bad_certificates_are_refused_before_anything_is_sent() {
    let (ca, other) = (Ca::new("known"), Ca::new("other"));
    let client = client(&ca.pem);
    let (own_ca, _) = self_signed(&["localhost"], true);
    let (own_leaf, _) = self_signed(&["localhost"], false);
    for (name, tls, message) in [
        ("expired", ca.dated(&["localhost"], 2020, 2021), "Certificate has expired"),
        ("future", ca.dated(&["localhost"], 2098, 2099), "Certificate is not valid yet"),
        ("wrong host", ca.server(&["example.com"]), "Certificate is for another host"),
        (
            "near miss",
            ca.server(&["localhost.example.com", "*.localhost"]),
            "Certificate is for another host",
        ),
        ("no name", ca.server(&[]), "Certificate is for another host"),
        ("unknown CA", other.server(&["localhost"]), "Certificate is from an unknown authority"),
        ("self-signed", own_leaf, "Certificate is from an unknown authority"),
        ("self-signed CA", own_ca, "Certificate is invalid"),
    ] {
        let (server, served) = counted(tls).await;
        let result = fetch(&client, &server.url("https", "localhost")).await;
        assert_unsent(result, &format!("ConnectError: {message}"));
        assert_eq!((served.load(Ordering::SeqCst), server.accepted()), (0, 1), "{name}");
    }
    // The same client accepts the right certificate, also by address and with TLS 1.2.
    for (tls, host) in [
        (ca.server(&["localhost"]), "localhost"),
        (ca.server(&["127.0.0.1"]), "127.0.0.1"),
        (ca.tls12(&["localhost"]), "localhost"),
    ] {
        let server = Server::fixed(Some(tls), OK).await;
        assert_eq!(fetch(&client, &server.url("https", host)).await.unwrap(), "{\"a\":1}");
    }
    let server = Server::fixed(Some(ca.server(&["localhost"])), OK).await;
    let result = fetch(&client, &server.url("https", "127.0.0.1")).await;
    assert_unsent(result, "ConnectError: Certificate is for another host");
}

/// Sessions outlive certificates. This server can resume a session that began with a good
/// certificate. It must still show a good one on each new connection, in both TLS versions.
#[tokio::test]
async fn every_connection_checks_the_certificate() {
    use tokio_rustls::rustls::HandshakeKind;
    let ca = Ca::new("known");
    for old in [false, true] {
        let make = |ca: &Ca, names: &[&str]| if old { ca.tls12(names) } else { ca.server(names) };
        let good = make(&ca, &["localhost"]);
        // The same sessions behind another certificate, as after an expiry or a takeover.
        let swap = |other: &ServerConfig| {
            let mut config = other.clone();
            config.session_storage = good.session_storage.clone();
            config.ticketer = good.ticketer.clone();
            Arc::new(config)
        };
        let expired = if old {
            swap(&make(&ca, &["example.com"]))
        } else {
            swap(&ca.dated(&["localhost"], 2020, 2021))
        };
        let unknown = swap(&make(&Ca::new("other"), &["localhost"]));
        let configs = [good.clone(), good.clone(), expired, unknown, good.clone()];
        let kinds = Arc::new(Mutex::new(vec![]));
        let seen = kinds.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://localhost:{}/", listener.local_addr().unwrap().port());
        tokio::spawn(async move {
            for config in configs {
                let (tcp, _) = listener.accept().await.unwrap();
                let Ok(mut s) = tokio_rustls::TlsAcceptor::from(config).accept(tcp).await else {
                    continue;
                };
                seen.lock().unwrap().push(s.get_ref().1.handshake_kind());
                if read_request(&mut s).await.is_some() {
                    let reply =
                        "HTTP/1.1 200 X\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}";
                    s.write_all(reply.as_bytes()).await.unwrap();
                    s.shutdown().await.unwrap();
                }
            }
        });
        let client = client(&ca.pem);
        let mut results = vec![];
        for _ in 0..5 {
            results.push(fetch(&client, &url).await.map_err(|e| (e.proof, e.message)));
        }
        let ok: Vec<_> = results.iter().map(Result::is_ok).collect();
        assert_eq!(ok, [true, true, false, false, true], "TLS 1.2 {old}: {results:?}");
        for refused in &results[2..4] {
            assert_eq!(refused.as_ref().unwrap_err().0, Proof::Unsent);
        }
        let kinds = kinds.lock().unwrap();
        let full = |k: &Option<HandshakeKind>| {
            matches!(k, Some(HandshakeKind::Full | HandshakeKind::FullWithHelloRetryRequest))
        };
        assert!(kinds.iter().all(full), "{kinds:?}");
    }
}

#[tokio::test]
async fn a_server_without_tls_gets_no_request() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let all = seen.clone();
    let server = Server::start(None, move |mut s, _| {
        let all = all.clone();
        async move {
            let mut buf = [0; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            all.lock().unwrap().extend_from_slice(&buf[..n]);
            let _ = s.write_all(b"HTTP/1.1 400 Bad\r\ncontent-length: 0\r\n\r\n").await;
        }
    })
    .await;
    let ca = Ca::new("known");
    let result = fetch(&client(&ca.pem), &server.url("https", "localhost")).await;
    assert_unsent(result, "ConnectError: TLS handshake failed");
    let seen = seen.lock().unwrap();
    assert!(!seen.is_empty() && !seen.windows(KEY.len()).any(|w| w == KEY.as_bytes()));
}

#[tokio::test]
async fn trust_settings() {
    let ca = Ca::new("configured");
    let server = Server::fixed(Some(ca.server(&["localhost"])), OK).await;
    let url = server.url("https", "localhost");
    let dir = std::env::temp_dir().join(format!("gw-trust-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (good, bad) = (dir.join("ca.pem"), dir.join("bad.pem"));
    std::fs::write(&good, &ca.pem).unwrap();
    std::fs::write(&bad, "nothing here").unwrap();
    let with = |name: &str, path: &std::path::Path| {
        Options::from_env([(name.to_owned(), path.to_str().unwrap().to_owned())])
    };
    let client = Client::new(with("SSL_CERT_FILE", &good).unwrap()).unwrap();
    assert!(fetch(&client, &url).await.is_ok());
    for (name, path) in [
        ("SSL_CERT_FILE", &bad),
        ("SSL_CERT_FILE", &dir.join("missing")),
        ("SSL_CERT_DIR", &dir.join("missing")),
    ] {
        let error = with(name, path).unwrap_err().0;
        assert!(error.starts_with(name) && !error.contains("gw-trust"), "{error}");
    }

    // The system list alone doesn't trust this server. Adding the CA does.
    let mut options = Options::from_env([]).unwrap();
    let mut trust: Trust = options.trust.clone();
    let result = fetch(&Client::new(options).unwrap(), &url).await;
    assert_unsent(result, "ConnectError: Certificate is from an unknown authority");
    assert!(trust.add_pem(b"").is_err());
    let damaged = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    assert!(trust.add_pem(format!("{}{damaged}", ca.pem).as_bytes()).is_err());
    trust.add_pem(ca.pem.as_bytes()).unwrap();
    options = Options::new(trust);
    assert!(fetch(&Client::new(options).unwrap(), &url).await.is_ok());
    std::fs::remove_dir_all(&dir).unwrap();

    // A private server whose own certificate is in the CA file.
    let (tls, pem) = self_signed(&["localhost"], false);
    let server = Server::fixed(Some(tls), OK).await;
    assert!(fetch(&common::client(&pem), &server.url("https", "localhost")).await.is_ok());
    // Not if that certificate says it is a CA. OpenSSL is more lenient here.
    let (tls, pem) = self_signed(&["localhost"], true);
    let server = Server::fixed(Some(tls), OK).await;
    let result = fetch(&common::client(&pem), &server.url("https", "localhost")).await;
    assert_unsent(result, "ConnectError: Certificate is invalid");
}

#[tokio::test]
async fn a_stream_without_a_tls_close_is_not_complete() {
    let ca = Ca::new("cut");
    for (reply, proper, whole) in [
        ("HTTP/1.1 200 OK\r\n\r\n{\"a\":1}", true, true),
        ("HTTP/1.1 200 OK\r\n\r\n{\"a\":1}", false, false),
        ("HTTP/1.1 200 OK\r\ncontent-length: 7\r\n\r\n{\"a\":1}", false, true),
        ("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n7\r\n{\"a\":1}\r\n", false, false),
        ("HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n7\r\n{\"a\":1}\r\n", true, false),
    ] {
        let server = Server::start(Some(ca.server(&["localhost"])), move |mut s, _| async move {
            read_request(&mut s).await;
            s.write_all(reply.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
            if proper {
                s.shutdown().await.unwrap();
            }
        })
        .await;
        let result = fetch(&client(&ca.pem), &server.url("https", "localhost")).await;
        assert_eq!(result.is_ok(), whole, "{reply:?} {proper} {result:?}");
        if let Err(e) = result {
            let expected = (ErrorKind::ReplyRejected, Some(502), Sent::Maybe, Proof::Unknown);
            assert_eq!((e.kind, e.status, e.sent, e.proof), expected);
        }
    }
}

/// A CONNECT proxy that records what it was asked.
async fn connect_proxy(
    tls: Option<Arc<ServerConfig>>,
    answer: &'static str,
) -> (Server, Arc<Mutex<Vec<String>>>) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let server = Server::start(tls, move |mut s, _| {
        let seen = seen.clone();
        async move {
            let Some((head, _)) = read_request(&mut s).await else { return };
            let port =
                head.split(' ').nth(1).and_then(|t| t.rsplit(':').next()).unwrap().to_owned();
            seen.lock().unwrap().push(head);
            s.write_all(answer.as_bytes()).await.unwrap();
            s.flush().await.unwrap();
            if answer.contains(" 200 ") {
                let mut up = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();
                let _ = copy_bidirectional(&mut s, &mut up).await;
            }
        }
    })
    .await;
    (server, log)
}

fn through(proxy: &str, pem: &str) -> Client {
    let vars = [("ALL_PROXY".to_owned(), proxy.to_owned())];
    client_with(pem, |o| o.proxies = Proxies::from_env(vars).unwrap())
}

#[tokio::test]
async fn tunnels() {
    let ca = Ca::new("tunnel");
    let provider = Server::fixed(Some(ca.server(&["provider.test"])), OK).await;
    let url = provider.url("https", "provider.test");
    const YES: &str = "HTTP/1.1 200 Connection established\r\n\r\n";
    for tls in [None, Some(ca.server(&["localhost"]))] {
        let scheme = if tls.is_some() { "https" } else { "http" };
        let (proxy, log) = connect_proxy(tls, YES).await;
        let address = format!("{scheme}://user:p%40ss@localhost:{}", proxy.address.port());
        let client = through(&address, &ca.pem);
        for _ in 0..3 {
            assert_eq!(fetch(&client, &url).await.unwrap(), "{\"a\":1}");
        }
        let log = log.lock().unwrap();
        assert_eq!(log.len(), 1, "the tunnel is kept");
        let port = provider.address.port();
        assert_eq!(
            log[0],
            format!(
                "CONNECT provider.test:{port} HTTP/1.1\r\nHost: provider.test:{port}\r\nAccept: */*\r\n\
                 Proxy-Authorization: Basic dXNlcjpwQHNz\r\n\r\n"
            )
        );
    }

    let before = provider.accepted();
    for (answer, message) in [
        (
            "HTTP/1.1 407 Proxy Authentication Required\r\n\r\n",
            "ProxyError: 407 Proxy Authentication Required",
        ),
        ("HTTP/1.1 502 Bad\r\n\r\n", "ProxyError: 502 Bad"),
        ("nonsense\r\n\r\n", "ProxyError: Invalid response head"),
        ("HTTP/1.1 201 ", "ConnectError: Proxy closed the connection"),
        ("HTTP/1.1 201 X\r\n\r\nextra", "ProxyError: Unexpected data from the proxy"),
    ] {
        let (proxy, _) = connect_proxy(None, answer).await;
        let client =
            through(&format!("http://user:secret@127.0.0.1:{}", proxy.address.port()), &ca.pem);
        assert_unsent(fetch(&client, &url).await, message);
    }
    // The proxy's own certificate is verified too.
    let (proxy, log) = connect_proxy(Some(Ca::new("evil").server(&["localhost"])), YES).await;
    let client = through(&format!("https://localhost:{}", proxy.address.port()), &ca.pem);
    assert_unsent(
        fetch(&client, &url).await,
        "ConnectError: Certificate is from an unknown authority",
    );
    assert!(log.lock().unwrap().is_empty() && provider.accepted() == before);
}

#[tokio::test]
async fn plain_http_through_a_proxy() {
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    let proxy = Server::start(None, move |mut s, _| {
        let seen = seen.clone();
        async move {
            while let Some((head, _)) = read_request(&mut s).await {
                seen.lock().unwrap().push(head);
                s.write_all(OK).await.unwrap();
            }
        }
    })
    .await;
    let client = through(&format!("http://u:p@127.0.0.1:{}", proxy.address.port()), "");
    assert!(fetch(&client, "http://provider.test/v1/x?a=b").await.is_ok());
    let head = log.lock().unwrap()[0].clone();
    assert!(
        head.starts_with("POST http://provider.test/v1/x?a=b HTTP/1.1\r\nhost: provider.test\r\n"),
        "{head}"
    );
    assert!(head.contains("\r\nproxy-authorization: Basic dTpw\r\n"), "{head}");
}

#[tokio::test]
async fn pinned_addresses() {
    let ca = Ca::new("pin");
    let server = Server::fixed(Some(ca.server(&["customer.test"])), OK).await;
    // The proxy would fail, so success shows that it isn't used.
    let client = through("http://127.0.0.1:1", &ca.pem);
    let (target, cx) = (target(KEY), cx(5.0));
    let ip = "127.0.0.1".parse().unwrap();
    let send = |url: String| {
        let (client, target, cx) = (&client, &target, &cx);
        async move {
            client.send_pinned(&outbound(&url, "{}"), target, cx, ip).await.map(|r| r.head.status)
        }
    };
    for wrong in [server.url("https", "other.test"), server.url("http", "customer.test")] {
        assert_eq!(send(wrong).await.unwrap_err().sent, Sent::No);
    }
    assert_eq!(send(server.url("https", "customer.test")).await.unwrap(), 200);
}

/// There must be no way to accept a certificate without checking it.
#[test]
fn verification_has_no_switch() {
    for file in std::fs::read_dir("src").unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        for word in
            ["dangerous", "ServerCertVerifier", "SSLKEYLOGFILE", "KeyLog", "enable_early_data"]
        {
            assert!(!text.contains(word), "{word}");
        }
    }
}
