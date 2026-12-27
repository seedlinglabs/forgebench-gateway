//! Puts gw-http-client under the prototype gateway, in place of its own `upstream.rs`.
//! `run.sh` copies this file. It goes through the public `ProviderClient` trait only.
use gw_http_client::{Client, Options, Proxies, Trust};
use gw_types::*;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout};

pub struct Upstream {
    pub host: String,
    scheme: &'static str,
    client: Client,
}

pub struct Failed(pub u16);

enum Body {
    Live(Box<dyn ProviderBody>),
    Fixed(Vec<u8>),
}

pub struct Response {
    pub status: u16,
    pub content_type: Vec<u8>,
    pub retry_after: Option<Vec<u8>>,
    body: Body,
}

/// Copies the client's answer when the send ends or is dropped.
struct Report<'a>(&'a AttemptCx, &'a AtomicBool);
impl Drop for Report<'_> {
    fn drop(&mut self) {
        self.1.store(self.0.sent() == Sent::Maybe, SeqCst);
    }
}

impl Upstream {
    pub fn new(host: String) -> Arc<Self> {
        let ca = std::env::var("CONFORM_CA").ok();
        let mut trust = Trust::empty();
        if let Some(path) = &ca {
            trust.add_pem(&std::fs::read(path).unwrap()).unwrap();
        }
        let mut options = Options::new(trust);
        options.proxies = Proxies::from_env(std::env::vars()).unwrap();
        if std::env::var_os("CONFORM_SPEC_HEADERS").is_some() {
            // SPEC.md allows neither header. The ruling in PORT_MAP.md asks for the first.
            (options.user_agent, options.accept_compressed) = (None, false);
        }
        let scheme = if ca.is_some() { "https" } else { "http" };
        Arc::new(Self { host, scheme, client: Client::new(options).unwrap() })
    }

    pub async fn send(&self, parts: &[&[u8]], sent: &AtomicBool) -> Result<Response, Failed> {
        let head = std::str::from_utf8(parts[0]).unwrap();
        let mut lines = head.split("\r\n");
        let path = lines.next().unwrap().split(' ').nth(1).unwrap();
        let (mut headers, mut key, mut auth, mut stream) = (vec![], "", AuthStyle::Bearer, false);
        for (name, value) in lines.filter_map(|l| l.split_once(": ")) {
            match name {
                "authorization" => key = value.strip_prefix("Bearer ").unwrap(),
                "x-api-key" => (key, auth) = (value, AuthStyle::XApiKey),
                "content-type" => headers.push(("content-type", value.to_owned())),
                "anthropic-version" => headers.push(("anthropic-version", value.to_owned())),
                "accept" => {
                    stream = value == "text/event-stream";
                    headers.push(("accept", value.to_owned()));
                }
                _ => {}
            }
        }
        let url = format!("{}://{}{path}", self.scheme, self.host);
        let out = Outbound { url, headers, auth, body: gw_types::Body::Owned(parts[1..].concat().into()) };
        let target = Target {
            family: Family("openai"),
            model: String::new(),
            key: Secret::new(key),
            destination: Destination::Fixed,
            timeout: Duration::from_secs(300),
            replicas: vec![],
        };
        let mut cx = AttemptCx::new(Instant::now() + target.timeout);
        cx.stream_idle = stream.then_some(target.timeout);
        let report = Report(&cx, sent);
        let result = self.client.send(out, &target, &cx).await;
        drop(report);
        match result {
            Ok(reply) => Ok(Response {
                status: reply.head.status,
                content_type: reply.head.header("content-type").unwrap_or("application/json").into(),
                retry_after: None,
                body: Body::Live(reply.body),
            }),
            Err(e) if e.kind == ErrorKind::Provider => Ok(Response {
                status: e.http_status(),
                content_type: b"application/json".to_vec(),
                retry_after: e.retry_after.clone().map(String::into_bytes),
                body: Body::Fixed(serde_json::to_vec(&serde_json::json!({"error": {"message": e.message}})).unwrap()),
            }),
            Err(e) => {
                eprintln!("{e}");
                Err(Failed(e.http_status()))
            }
        }
    }

    pub fn recycle(self: &Arc<Self>, mut response: Response) {
        // The prototype stops at the last event. The end of the body can follow a moment later.
        tokio::spawn(async move {
            let _ = timeout(Duration::from_secs(1), async {
                while response.next(&mut vec![]).await == Ok(false) {}
            })
            .await;
        });
    }
}

impl Response {
    pub fn buffered(&self) -> bool {
        false
    }

    pub async fn next(&mut self, out: &mut Vec<u8>) -> Result<bool, ()> {
        match &mut self.body {
            Body::Fixed(body) => {
                out.append(body);
                Ok(true)
            }
            Body::Live(body) => match body.next().await {
                Ok(Some(chunk)) => {
                    out.extend_from_slice(&chunk);
                    Ok(false)
                }
                Ok(None) => Ok(true),
                Err(_) => Err(()),
            },
        }
    }
}
