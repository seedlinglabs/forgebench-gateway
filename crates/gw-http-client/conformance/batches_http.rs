// Takes the place of `Loopback` in gw-batches/examples/drive.rs. The requests go through the real
// client and adapter, CONNECT and TLS, to the fake provider of the Python tests.

#[path = "/p/native/crates/gw-http-client/tests/common/mod.rs"]
mod common;
#[path = "/p/native/crates/gw-http-client/adapters/managed_http.rs"]
mod managed_http;

struct Loopback {
    address: SocketAddr,
    fault: std::sync::Mutex<Option<(u64, String)>>,
}

type Known = std::sync::Mutex<HashMap<SocketAddr, Arc<managed_http::ManagedHttp>>>;
static KNOWN: std::sync::LazyLock<Known> = std::sync::LazyLock::new(Default::default);

/// A client whose proxy leads to `provider`. With `cut`, the connection breaks when the answer
/// begins.
async fn connected(provider: SocketAddr, cut: bool) -> managed_http::ManagedHttp {
    let ca = common::Ca::new("drive");
    let tls = ca.server(&["api.openai.com"]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut tcp, _)) = listener.accept().await {
            let tls = tls.clone();
            tokio::spawn(async move {
                common::read_request(&mut tcp).await?;
                tcp.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.ok()?;
                let near = tokio_rustls::TlsAcceptor::from(tls).accept(tcp).await.ok()?;
                let mut far = TcpStream::connect(provider).await.ok()?;
                let mut near = near;
                if cut {
                    let (mut nr, _nw) = tokio::io::split(near);
                    let (mut fr, mut fw) = far.split();
                    tokio::select! {
                        _ = tokio::io::copy(&mut nr, &mut fw) => {}
                        _ = fr.read_u8() => {}
                    }
                } else {
                    let _ = tokio::io::copy_bidirectional(&mut near, &mut far).await;
                }
                Some(())
            });
        }
    });
    through(&ca.pem, proxy)
}

fn through(ca: &str, proxy: SocketAddr) -> managed_http::ManagedHttp {
    let vars = [("HTTPS_PROXY".to_owned(), format!("http://{proxy}"))];
    let client = common::client_with(ca, |o| {
        o.proxies = gw_http_client::Proxies::from_env(vars).unwrap();
    });
    managed_http::ManagedHttp::batches(Arc::new(client))
}

impl Http for Loopback {
    fn send<'a>(
        &'a self,
        method: Method,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(async move {
            let fault = {
                let mut fault = self.fault.lock().unwrap();
                match &mut *fault {
                    Some((after, _)) if *after > 0 => {
                        *after -= 1;
                        String::new()
                    }
                    fault => fault.take().map(|(_, kind)| kind).unwrap_or_default(),
                }
            };
            let client = match &*fault {
                "connect" => Arc::new(through("", "127.0.0.1:1".parse().unwrap())),
                "cut" => Arc::new(connected(self.address, true).await),
                _ => {
                    let known = KNOWN.lock().unwrap().get(&self.address).cloned();
                    match known {
                        Some(client) => client,
                        None => {
                            let client = Arc::new(connected(self.address, false).await);
                            KNOWN.lock().unwrap().insert(self.address, client.clone());
                            client
                        }
                    }
                }
            };
            Http::send(&*client, method, out, target, cx).await
        })
    }
}

