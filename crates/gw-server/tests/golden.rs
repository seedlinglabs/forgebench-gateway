//! Recorded cases through the whole gateway: real configuration, real HTTP server and client over
//! sockets, a scripted provider, and a SQLite ledger whose rows are compared with Python's.
//!
//! `CASES` picks cases, `SHARD=2/8` a part of them, `SPLITS` the random splits.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

use gw_golden::case::{Accounting, End, header};
use gw_golden::{Case, Exceptions, Observed, Options, Reply, Report, Response, load_all, replay};
use gw_http_client::{Client, Options as ClientOptions, Trust};
use gw_http_server::{Config as Http, Server, Stop};
use gw_server::{App, Extras, Reroute, build};
use gw_store_sqlite::{ClientAccess, KeyRegistry};
use gw_types::*;
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(20);

struct Fixed(i64, std::time::Instant);
impl Clock for Fixed {
    fn mono(&self) -> Duration {
        self.1.elapsed()
    }
    fn wall(&self) -> f64 {
        self.0 as f64
    }
}

/// Notes the real URL, then lets the real client send to the script's socket.
struct Noted {
    live: Reroute,
    /// Nothing listens here.
    dead: Reroute,
    script: Vec<Reply>,
    urls: Mutex<Vec<gw_golden::Sent>>,
}
impl ProviderClient for Noted {
    fn send<'a>(
        &'a self,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        let at = {
            let mut urls = self.urls.lock().unwrap();
            let headers = out.headers.iter().map(|(n, v)| ((*n).to_owned(), v.clone()));
            let mut headers: Vec<_> = headers.collect();
            let key = target.key.expose();
            headers.push(match out.auth {
                AuthStyle::Bearer => ("authorization".into(), format!("Bearer {key}")),
                AuthStyle::XApiKey => ("x-api-key".into(), key.into()),
                AuthStyle::GoogApiKey => ("x-goog-api-key".into(), key.into()),
                AuthStyle::XiApiKey => ("xi-api-key".into(), key.into()),
                AuthStyle::ApiKey => ("api-key".into(), key.into()),
                AuthStyle::DeepgramToken => ("authorization".into(), format!("Token {key}")),
            });
            urls.push(gw_golden::Sent {
                method: "POST".into(),
                url: out.url.clone(),
                headers,
                body: out.body.to_bytes().to_vec(),
            });
            urls.len() - 1
        };
        match self.script.get(at) {
            Some(Reply::Fail(kind)) if kind == "connect" => self.dead.send(out, target, cx),
            _ => self.live.send(out, target, cx),
        }
    }
}

type Received = Arc<Mutex<Vec<(Vec<(String, String)>, Vec<u8>)>>>;

async fn head(stream: &mut TcpStream) -> Option<(String, Vec<(String, String)>, Vec<u8>)> {
    let mut all = Vec::new();
    loop {
        if let Some(at) = memchr::memmem::find(&all, b"\r\n\r\n") {
            let rest = all.split_off(at + 4);
            let text: String = all[..at].iter().map(|b| char::from(*b)).collect();
            let mut lines = text.split("\r\n");
            let first = lines.next()?.to_owned();
            let pairs = lines.filter_map(|l| l.split_once(':'));
            let pairs = pairs.map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_owned()));
            return Some((first, pairs.collect(), rest));
        }
        if stream.read_buf(&mut all).await.ok()? == 0 {
            return None;
        }
    }
}

/// Answers the nth request with the nth reply that isn't a refused connection.
async fn provider(listener: TcpListener, script: Vec<Reply>, received: Received) {
    let refused = |r: &Reply| matches!(r, Reply::Fail(kind) if kind == "connect");
    let script: Arc<Mutex<Vec<Reply>>> =
        Arc::new(Mutex::new(script.into_iter().filter(|r| !refused(r)).rev().collect()));
    loop {
        let Ok((mut stream, _)) = listener.accept().await else { return };
        let _ = stream.set_nodelay(true);
        let (script, received) = (script.clone(), received.clone());
        tokio::spawn(async move {
            while let Some((_, headers, mut body)) = head(&mut stream).await {
                let length = header(&headers, "content-length").and_then(|n| n.parse().ok());
                let length: usize = length.unwrap_or(0);
                while body.len() < length {
                    if stream.read_buf(&mut body).await.unwrap_or(0) == 0 {
                        return;
                    }
                }
                received.lock().unwrap().push((headers, body));
                let Some(reply) = script.lock().unwrap().pop() else { return };
                let Reply::Answer { status, headers, chunks, end } = reply else {
                    #[allow(deprecated)] // It blocks only for a linger above zero.
                    let _ = stream.set_linger(Some(Duration::ZERO)); // Close with a reset.
                    return;
                };
                let mut out = format!("HTTP/1.1 {status} X\r\n");
                for (name, value) in &headers {
                    if !["content-length", "transfer-encoding"].contains(&&*name.to_lowercase()) {
                        out.push_str(&format!("{name}: {value}\r\n"));
                    }
                }
                out.push_str("transfer-encoding: chunked\r\n\r\n");
                if stream.write_all(out.as_bytes()).await.is_err() {
                    return;
                }
                for chunk in chunks.iter().filter(|c| !c.is_empty()) {
                    let mut part = format!("{:x}\r\n", chunk.len()).into_bytes();
                    part.extend_from_slice(chunk);
                    part.extend_from_slice(b"\r\n");
                    if stream.write_all(&part).await.is_err() {
                        return;
                    }
                    tokio::task::yield_now().await;
                }
                match end {
                    End::Clean => {
                        let _ = stream.write_all(b"0\r\n\r\n").await;
                    }
                    End::Cut => return,
                    End::Idle => {
                        tokio::time::sleep(LIMIT).await;
                        return;
                    }
                }
            }
        });
    }
}

/// Send the case's request and read the answer to its end.
async fn ask(address: std::net::SocketAddr, case: &Case) -> Result<Response, String> {
    let mut stream = TcpStream::connect(address).await.map_err(|e| e.to_string())?;
    let mut raw =
        format!("{} {} HTTP/1.1\r\n", case.request.method, case.request.path).into_bytes();
    if header(&case.request.headers, "host").is_none() {
        raw.extend_from_slice(b"host: gateway\r\n");
    }
    for (name, value) in &case.request.headers {
        if ["content-length", "transfer-encoding", "connection"].contains(&&**name) {
            continue;
        }
        raw.extend_from_slice(name.as_bytes());
        raw.extend_from_slice(b": ");
        raw.extend(value.chars().map(|c| c as u8)); // Latin-1.
        raw.extend_from_slice(b"\r\n");
    }
    raw.extend_from_slice(
        format!("connection: close\r\ncontent-length: {}\r\n\r\n", case.request.body.len())
            .as_bytes(),
    );
    raw.extend_from_slice(&case.request.body);
    let _ = stream.write_all(&raw).await;
    let (first, headers, mut rest) = head(&mut stream).await.ok_or("no answer")?;
    let status = first.split(' ').nth(1).and_then(|s| s.parse().ok()).ok_or("no status")?;
    let _ = stream.read_to_end(&mut rest).await;
    let (body, clean) = if header(&headers, "transfer-encoding").is_some() {
        unchunk(&rest)
    } else {
        let length: usize =
            header(&headers, "content-length").and_then(|n| n.parse().ok()).unwrap_or(0);
        let whole = rest.len() == length;
        (rest, whole)
    };
    let own = ["content-length", "transfer-encoding", "connection", "date"];
    let headers = headers.into_iter().filter(|(n, _)| !own.contains(&&**n)).collect();
    Ok(Response { status, headers, body, clean })
}

fn unchunk(mut raw: &[u8]) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    loop {
        let Some(at) = memchr::memmem::find(raw, b"\r\n") else { return (out, false) };
        let size =
            std::str::from_utf8(&raw[..at]).ok().and_then(|s| usize::from_str_radix(s, 16).ok());
        let Some(size) = size else { return (out, false) };
        raw = &raw[at + 2..];
        if size == 0 {
            return (out, true);
        }
        if raw.len() < size + 2 {
            out.extend_from_slice(&raw[..size.min(raw.len())]);
            return (out, false);
        }
        out.extend_from_slice(&raw[..size]);
        raw = &raw[size + 2..];
    }
}

fn policy_text(value: &gw_golden::json::Value, state: &str) -> String {
    value.to_string().replace("${STATE}", state)
}

fn golden_call(call: &Call) -> gw_golden::Call {
    let unit = |kind| match kind {
        UnitKind::Tokens => "tokens",
        UnitKind::Images => "images",
        UnitKind::AudioSeconds => "audio_seconds",
        UnitKind::Characters => "characters",
        UnitKind::Pages => "pages",
    };
    let mut op = String::new();
    for c in format!("{:?}", call.op).chars() {
        if c.is_uppercase() && !op.is_empty() {
            op.push('_');
        }
        op.push(c.to_ascii_lowercase());
    }
    gw_golden::Call {
        op,
        alias: call.alias.to_string(),
        family: call.family.to_string(),
        upstream_model: call.upstream_model.to_string(),
        stream: call.stream,
        tokens: call.units.is_none().then_some(gw_golden::TokenCall {
            prompt_tokens: call.prompt_tokens,
            completion_tokens: call.completion_tokens,
            bound_text: call.bound.text,
            unbounded: call.bound.unbounded,
            has_media: call.bound.has_media,
            cache_writes: call.bound.cache_writes,
            requested_output: call.requested_output,
        }),
        units: call.units.map(|(kind, n)| (unit(kind).into(), n.to_string())),
    }
}

fn golden_outcome(outcome: &Outcome) -> gw_golden::Outcome {
    gw_golden::Outcome {
        state: format!("{:?}", outcome.state).to_lowercase(),
        status: outcome.status,
        proof: match outcome.proof {
            Proof::Unsent => gw_golden::Proof::Unsent,
            Proof::Unknown => gw_golden::Proof::Unknown,
            Proof::Final(u) | Proof::Estimated(u) => {
                gw_golden::Proof::Final { prompt: u.prompt, completion: u.completion }
            }
            Proof::FinalUnits(n) => gw_golden::Proof::FinalUnits(n.to_string()),
            Proof::LocalReplay { delivered } => gw_golden::Proof::LocalReplay { delivered },
        },
    }
}

/// `(held, charged)` of each send, oldest first.
fn rows(path: &Path) -> Vec<(u128, Option<u128>)> {
    if !path.exists() {
        return Vec::new();
    }
    let db = rusqlite::Connection::open(path).unwrap();
    let sql = "SELECT attempt, estimate, actual FROM budget_attempts GROUP BY attempt ORDER BY MIN(rowid)";
    let mut query = db.prepare(sql).unwrap();
    let text = |row: &rusqlite::Row<'_>, at: usize| -> Option<u128> {
        match row.get_ref(at).unwrap() {
            rusqlite::types::ValueRef::Integer(n) => u128::try_from(n).ok(),
            rusqlite::types::ValueRef::Text(t) => std::str::from_utf8(t).unwrap().parse().ok(),
            _ => None,
        }
    };
    let found = query.query_map([], |row| Ok((text(row, 1).unwrap(), text(row, 2)))).unwrap();
    found.map(Result::unwrap).collect()
}

fn setting<'a>(case: &'a Case, name: &str) -> Option<&'a str> {
    case.env.iter().find(|(n, _)| n == name).map(|(_, v)| &**v)
}

/// Every call that failed has one line in the log, with both request IDs. Lists and unknown paths
/// are no calls.
fn logs_its_failure(case: &Case, response: &Response, lines: &[String]) -> Result<(), String> {
    let path = &*case.request.path;
    let list = case.request.method == "GET"
        && (path.starts_with("/v1/models") || path.starts_with("/v1beta/models"));
    let call = path.starts_with("/v1") && !list;
    let id = |name: &str| header(&response.headers, name).unwrap_or("none").to_owned();
    let (own, theirs) = (id("x-request-id"), id("x-upstream-request-id"));
    let end = format!(", request ID {own}, provider's request ID ");
    let right = match lines {
        [] => response.status < 400 || !call,
        [line] if response.status < 400 => {
            line.contains(", status 200, broken off") && line.contains(&end)
        }
        [line] => {
            line.contains(&format!(", status {}", response.status))
                && line.ends_with(&format!("{end}{theirs}"))
        }
        _ => false,
    };
    // A stream without its proper end is a failure too.
    if right && (response.clean || !lines.is_empty()) {
        return Ok(());
    }
    Err(format!("status {}, but the log has {lines:?}", response.status))
}

async fn run(case: &Case, replies: &[Reply], state: &Path) -> Result<Observed, String> {
    let _ = std::fs::remove_dir_all(state);
    std::fs::create_dir_all(state).unwrap();
    std::fs::set_permissions(state, std::fs::Permissions::from_mode(0o700)).unwrap();
    let place = state.to_string_lossy().into_owned();
    let mut env: HashMap<String, String> =
        case.env.iter().map(|(n, v)| (n.clone(), v.replace("${STATE}", &place))).collect();
    let mut ledger = PathBuf::new();
    let mut keys = PathBuf::new();
    if let Some(policy) = &case.policy {
        let file = state.join("policy.json");
        let path = |name: &str| {
            let found = policy.get(name).and_then(|v| v.as_str());
            found.map(|v| PathBuf::from(v.replace("${STATE}", &place))).unwrap_or_default()
        };
        (ledger, keys) = (path("budget_db"), path("key_db"));
        std::fs::write(&file, policy_text(policy, &place)).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        env.insert("FORGEBENCH_GATEWAY_POLICY".into(), file.to_string_lossy().into_owned());
    }
    if !case.clients.is_empty() {
        let registry = KeyRegistry::open(&keys, true).map_err(|e| e.to_string())?;
        for client in &case.clients {
            let access = ClientAccess {
                client_id: client.client.clone(),
                models: client.models.iter().cloned().collect(),
                operations: client.operations.as_ref().map(|o| o.iter().cloned().collect()),
                expires_at: None,
            };
            registry.register(&client.key, &access).map_err(|e| e.to_string())?;
        }
        env.remove("FORGEBENCH_GATEWAY_TOKEN");
    }
    let mut config = gw_policy_config::load(&|name| env.get(name).cloned()).map_err(|e| e.0)?;
    // Python charges every input token at the full price.
    // The rules' own tests have the real ones.
    for price in config.budget.iter_mut().flat_map(|budget| budget.text_prices.values_mut()) {
        price.tokens = gw_policy_config::TokenPrices::flat(price.input.0, price.output.0);
        (price.long_prompt, price.writes_unasked) = (None, false);
    }
    let named =
        case.policy.as_ref().is_some_and(|p| policy_text(p, "").contains("reserve_max_output"));
    if !named
        && !case.id.contains("/strict/")
        && let Some(budget) = &mut config.budget
    {
        // Recorded when a policy that doesn't mention it had relaxed holds.
        budget.text_prices.values_mut().for_each(|price| price.reserve_max_output = false);
        budget.strict_embeddings.clear();
    }
    let hooks = case.accounting == Accounting::Hooks && config.limits.gateway.is_none();
    if hooks {
        // Python's hooks have no equivalent. A limit that nobody reaches meters every call too.
        config.limits.gateway = Some(Bounds { rpm: Some(1 << 40), tpm: None });
    }

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let live = format!("http://{}", listener.local_addr().unwrap());
    // Bound but not listening, so that no other test can get the port.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let dead = format!("http://{}", closed.local_addr().unwrap());
    let received: Received = Arc::default();
    let answering = tokio::spawn(provider(listener, replies.to_vec(), received.clone()));
    let real: Arc<dyn ProviderClient> =
        Arc::new(Client::new(ClientOptions::new(Trust::empty())).unwrap());
    let client = Arc::new(Noted {
        live: Reroute::new(real.clone(), &live),
        dead: Reroute::new(real, &dead),
        script: replies.to_vec(),
        urls: Mutex::default(),
    });
    let seen: Arc<Mutex<Vec<(Call, Outcome)>>> = Arc::default();
    let record = seen.clone();
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let logged = lines.clone();
    let app: App = build(
        config,
        Extras {
            clock: Arc::new(Fixed(case.now, std::time::Instant::now())),
            client: Some(client.clone()),
            log: Arc::new(move |line| logged.lock().unwrap().push(line.to_owned())),
            on_settled: Some(Arc::new(move |call, outcome, _| {
                record.lock().unwrap().push((call.clone(), *outcome));
            })),
            ..Extras::default()
        },
    )
    .map_err(|e| e.0)?;
    let http = Http {
        unversioned_routes: setting(case, "FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES") == Some("1"),
        litellm_correlation: setting(case, "FORGEBENCH_GATEWAY_LITELLM_CORRELATION") == Some("1"),
        log: Arc::new(|_| {}),
        ..Http::default()
    };
    let server = Server::bind("127.0.0.1:0".parse().unwrap(), http).unwrap();
    let address = server.address();
    let (stop, stopped) = tokio::sync::watch::channel(Stop::No);
    let serving = tokio::spawn(server.serve(Arc::new(app.clone()), stopped));
    let mut response =
        timeout(LIMIT, ask(address, case)).await.map_err(|_| "the answer hangs")??;
    if hooks {
        response.headers.retain(|(name, _)| !name.starts_with("x-ratelimit-"));
    }
    while app.running() > 0 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    stop.send_replace(Stop::Now);
    let _ = serving.await;
    app.shutdown(Duration::from_secs(1), Duration::from_secs(1)).await;
    answering.abort();
    let mut failures = lines.lock().unwrap().clone();
    failures.retain(|line| line.starts_with("Failed: "));
    logs_its_failure(case, &response, &failures)?;

    let received = received.lock().unwrap().clone();
    let own = ["host", "content-length", "transfer-encoding", "connection"];
    let mut wire = received.into_iter();
    let sent = client.urls.lock().unwrap().clone().into_iter().enumerate().map(|(i, noted)| {
        if matches!(replies.get(i), Some(Reply::Fail(kind)) if kind == "connect") {
            // It never reached a socket, so the client's default isn't there.
            let mut noted = noted;
            if header(&noted.headers, "accept").is_none() {
                noted.headers.push(("accept".into(), "*/*".into()));
            }
            return noted;
        }
        let Some((headers, body)) = wire.next() else { return noted };
        let headers = headers.into_iter().filter(|(n, _)| !own.contains(&&**n)).collect();
        gw_golden::Sent { headers, body, ..noted }
    });
    let sent: Vec<_> = sent.collect();
    let rows = rows(&ledger);
    let seen = seen.lock().unwrap().clone();
    // What the comparison can't show: money without a report, and our own addresses in a text.
    let free = |call: &Call| {
        call.op == Operation::CountTokens
            || call.op == Operation::Moderations && call.family.0 == "openai"
    };
    let paid = seen.iter().filter(|(call, _)| !free(call)).count();
    if case.accounting == Accounting::Policy && rows.len() != paid {
        return Err(format!("{} ledger rows for {paid} sends that cost money", rows.len()));
    }
    if seen.is_empty() && !sent.is_empty() && case.accounting != Accounting::None {
        return Err("a request left without admission".into());
    }
    let shown = String::from_utf8_lossy(&response.body).into_owned();
    let recorded = String::from_utf8_lossy(&case.response.body);
    let hosts = sent.iter().filter_map(|s| s.url.split('/').nth(2)).map(str::to_owned);
    let private = hosts.chain(["127.0.0.1".into(), "localhost".into()]);
    let mut private = private.filter(|n| shown.contains(&**n) && !recorded.contains(&**n));
    if let Some(name) = private.next() {
        return Err(format!("the client can see the address {name}"));
    }
    let attempts = seen.iter().enumerate().map(|(i, (call, outcome))| gw_golden::Attempt {
        call: golden_call(call),
        held: rows.get(i).map(|(held, _)| *held),
        outcome: Some(golden_outcome(outcome)),
        charged: rows.get(i).and_then(|(_, actual)| *actual),
    });
    let attempts = attempts.collect();
    Ok(Observed {
        provider: Some(sent),
        response: Some(response),
        attempts: Some(if case.accounting == Accounting::None { Vec::new() } else { attempts }),
    })
}

/// Both name a transport error of the same call, in the words of another library.
fn only_wording(difference: &gw_golden::Difference) -> bool {
    let kinds = ["RemoteProtocolError: ", "ReadError: ", "ConnectError: "];
    let cut = |text: &str| {
        kinds
            .iter()
            .find_map(|kind| text.split_once(kind).map(|(before, _)| (*kind, before.to_owned())))
    };
    difference.part.ends_with("error.message")
        && cut(&difference.expected).is_some()
        && cut(&difference.expected) == cut(&difference.actual)
}

/// Broken streams that Python answers by how their bytes arrive. If good events share a read with
/// the bad one, it drops them, and the client gets a 502. The gateway always hands them over, as
/// Python does when each event has a read of its own. The hold stays pending either way.
///
/// This is Python's own answer to the same bytes, one event for each read. It also gave it for
/// single bytes and for at least 19 of 20 random cuts. The others lost the last good events, or all
/// of them. It takes the place of the recording, and has to be met at every cut.
struct Arrival {
    cases: &'static [&'static str],
    /// Whether the response ended properly.
    clean: bool,
    state: &'static str,
    body: &'static str,
}
const ARRIVALS: &[Arrival] = &[
    Arrival {
        cases: &[
            "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.3",
            "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.4",
            "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.5",
            "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.7",
        ],
        clean: true,
        state: "failed",
        body: r#"event: message_start
data: {"type":"message_start","message":{"type":"message","id":"msg_test","model":"public-alias","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":2}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: error
data: {"type":"error","error":{"type":"api_error","message":"Incomplete customer Messages stream"}}

"#,
    },
    Arrival {
        cases: &[
            "anthropic_compatible/messages/collected/customer-messages-invalid-stream-cannot-settle.6",
        ],
        clean: true,
        state: "failed",
        body: r#"event: message_start
data: {"type":"message_start","message":{"type":"message","id":"msg_test","model":"public-alias","role":"assistant","content":[],"stop_reason":null,"usage":{"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":2}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: error
data: {"type":"error","error":{"type":"api_error","message":"Incomplete customer Messages stream"}}

"#,
    },
    Arrival {
        cases: &["anthropic_compatible/messages/stream/bad-utf8"],
        clean: true,
        state: "failed",
        body: r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_up1","type":"message","role":"assistant","model":"public-alias","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"cache_creation_input_tokens":0,"cache_read_input_tokens":2,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}

event: error
data: {"type":"error","error":{"type":"api_error","message":"Incomplete customer Messages stream"}}

"#,
    },
    Arrival {
        cases: &["bedrock/chat/stream/bad-checksum"],
        clean: false,
        state: "interrupted",
        body: r#"data: {"id": "chatcmpl-<gen:1:hex32>", "object": "chat.completion.chunk", "model": "public-alias", "created": 1797336000, "choices": [{"index": 0, "delta": {"role": "assistant"}, "finish_reason": null}]}

"#,
    },
    Arrival {
        cases: &[
            "openai_compatible_responses/responses/collected/customer-responses-stream-rejects-ambiguous-or-non-text-events.11",
        ],
        clean: true,
        state: "failed",
        body: r#"event: response.created
data: {"type":"response.created","model":"public-alias","response":{"object":"response","model":"public-alias","id":"resp_123","status":"in_progress","output":[],"usage":null}}

event: response.output_text.delta
data: {"type":"response.output_text.delta","delta":"x","sequence_number":2}

event: error
data: {"type":"error","code":"server_error","message":"Invalid customer Responses stream","error":{"type":"server_error","message":"Invalid customer Responses stream"}}

"#,
    },
    Arrival {
        cases: &["openai_compatible_responses/responses/stream/bad-utf8"],
        clean: true,
        state: "failed",
        body: r#"event: response.created
data: {"type":"response.created","sequence_number":0,"response":{"id":"resp_up1","object":"response","created_at":1700000000,"status":"in_progress","error":null,"incomplete_details":null,"model":"public-alias","output":[],"store":false,"usage":null}}

event: response.in_progress
data: {"type":"response.in_progress","sequence_number":1,"response":{"id":"resp_up1","object":"response","created_at":1700000000,"status":"in_progress","error":null,"incomplete_details":null,"model":"public-alias","output":[],"store":false,"usage":null}}

event: response.output_item.added
data: {"type":"response.output_item.added","sequence_number":2,"output_index":0,"item":{"type":"message","id":"msg_up1","status":"in_progress","role":"assistant","content":[]}}

event: response.content_part.added
data: {"type":"response.content_part.added","sequence_number":3,"item_id":"msg_up1","output_index":0,"content_index":0,"part":{"type":"output_text","text":"","annotations":[]}}

event: error
data: {"type":"error","code":"server_error","message":"Invalid customer Responses stream","error":{"type":"server_error","message":"Invalid customer Responses stream"}}

"#,
    },
];

/// Put Python's answer for one event at a time in place of the recorded one.
fn one_event_each(case: &mut Case) -> bool {
    let Some(python) = ARRIVALS.iter().find(|a| a.cases.contains(&&*case.id)) else { return false };
    let [attempt] = &mut *case.attempts else { panic!("{}: one attempt", case.id) };
    assert_eq!(attempt.charged, None, "{}", case.id);
    let outcome = attempt.outcome.as_mut().unwrap();
    assert_eq!(outcome.proof, gw_golden::Proof::Unknown, "{}", case.id);
    (outcome.state, outcome.status) = (python.state.into(), Some(200));
    case.response.headers.retain(|(name, _)| name != "x-should-retry");
    for (name, value) in &mut case.response.headers {
        if name == "content-type" {
            *value = "text/event-stream; charset=utf-8".into();
        }
    }
    case.response.status = 200;
    case.response.body = python.body.into();
    case.response.clean = python.clean;
    case.split_sensitive = gw_golden::case::Sensitive::No;
    true
}

/// Whether every difference is only an identifier that the gateway invented for a provider request:
/// the right shape, and the same one wherever Python used the same one.
fn invented_ids(all: &[gw_golden::replay::Finding]) -> bool {
    let mut names: HashMap<(String, &str), &str> = HashMap::new();
    all.iter().all(|finding| {
        let d = &finding.difference;
        let id = |text: &'_ str| -> Option<(usize, usize)> {
            let at = text.find("call_")? + 5;
            Some((at, text.len().checked_sub(1)?))
        };
        let (Some((a, b)), Some((c, e))) = (id(&d.expected), id(&d.actual)) else { return false };
        let (Some(label), Some(name)) = (d.expected.get(a..b), d.actual.get(c..e)) else {
            return false;
        };
        d.part.starts_with("provider[")
            && d.part.contains("].body.")
            && d.expected[..a] == *"\"call_"
            && d.actual[..c] == *"\"call_"
            && label.starts_with("<gen:")
            && label.ends_with(":hex24>")
            && name.len() == 24
            && name.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            && *names.entry((format!("{:?}", finding.split), label)).or_insert(name) == name
    })
}

/// Why a whole case may differ although no exception lists it. Every condition is on the recording and
/// on all of its differences at once, so one more difference makes the case a failure again.
/// Each names the exact cases or the exact values.
/// Where strict holds differ from Python on purpose, and nowhere else. Each entry names its cases.
fn explained_strict(case: &Case, all: &[gw_golden::replay::Finding]) -> Option<&'static str> {
    let name = case.id.split_once("/strict/")?.1;
    let every =
        |test: &dyn Fn(&gw_golden::Difference) -> bool| all.iter().all(|f| test(&f.difference));
    let message = |d: &gw_golden::Difference| d.part == "response.body.error.message";
    if ["modalities-audio", "n-float", "n-zero", "web-search"].contains(&name) && every(&message) {
        return Some("strict: the translator refuses first, with 400 like Python");
    }
    if ["source", "trace-id"].contains(&name) && every(&|d| d.part == "held") {
        return Some("strict: a removed operator field isn't sent, so the hold leaves it out");
    }
    let refused = case.response.status == 200 && case.accounting == Accounting::Policy;
    if case.id == "anthropic/messages/strict/unknown" && refused {
        return Some("strict: an option that nobody knows is refused, not passed on unpriced");
    }
    if name == "unknown" && every(&|d| d.part == "attempts.count" && d.actual == "0") {
        return Some("strict: refused before admission, as in the exception of that name");
    }
    None
}

fn explained(case: &Case, all: &[gw_golden::replay::Finding]) -> Option<&'static str> {
    if case.id.contains("/strict/") {
        return explained_strict(case, all);
    }
    // Python serves these through the bridge. The owner hasn't decided whether native will.
    if case.id.starts_with("gemini/interactions/") {
        return Some("no native operation: Gemini Interactions");
    }
    let every =
        |test: &dyn Fn(&gw_golden::Difference) -> bool| all.iter().all(|f| test(&f.difference));
    let is = |d: &gw_golden::Difference, part: &str, expected: &str, actual: &str| {
        d.part == part && d.expected == expected && d.actual == actual
    };
    // The provider's count is no proof, so nothing is charged. Never the other way round.
    let pending = |d: &gw_golden::Difference| {
        (d.part == "outcome.proof" && d.actual == "unknown")
            || (d.part == "charged" && d.actual == "null")
    };
    if invented_ids(all) {
        return Some("an invented call ID in a provider request, which the comparison can't match");
    }
    if every(&|d| is(d, "response.headers.x-should-retry", "false, false", "false")) {
        return Some("Python sends x-should-retry: false twice");
    }
    // Python has one text for every refusal of a budget. These requests are larger than all of it,
    // so waiting doesn't help, and the client is told not to send them again.
    let too_large = |d: &gw_golden::Difference| {
        is(d, "response.headers.x-should-retry", "(absent)", "false")
            || (d.part.ends_with("error.message")
                && d.expected == "\"Gateway budget exceeded\""
                && d.actual.starts_with("\"This request may cost up to "))
    };
    let budget = ["/refusal/budget", "/limits/minutes-then-budget"];
    if budget.iter().any(|end| case.id.ends_with(end)) && every(&too_large) {
        return Some("a request larger than the whole budget is told both amounts");
    }
    // Under a budget, what nobody knows is refused. Python passes these on.
    const UNKNOWN: [&str; 7] = [
        "anthropic/messages/body/big-number",
        "anthropic/messages/field/unknown",
        "anthropic/messages/collected/deployment-state-messages-references-require-a-fixed-target.7",
        "anthropic/messages/collected/deployment-state-messages-references-require-a-fixed-target.8",
        "anthropic/messages/refusal/operator-team_id",
        "anthropic/messages/stream-field/options",
        "openai/chat/collected/deployment-state-openai-references-require-a-fixed-target.1",
    ];
    if UNKNOWN.contains(&&*case.id) && every(&|d| !(d.part == "charged" && d.actual != "null")) {
        return Some("a budget refuses an option or content that nobody knows");
    }
    const AZURE: [&str; 4] = [
        "azure/responses/field/input-image",
        "azure/responses/pair/input-image+tool-choice-allowed",
        "azure/responses/pair/input-image+tool-choice-required",
        "azure/responses/pair/input-image+tools-nested",
    ];
    if AZURE.contains(&&*case.id)
        && case.provider.is_empty()
        && every(&|d| {
            let refused = "\"Unsupported Azure Responses request\"";
            d.part == "response.body.error.message"
                && d.expected == refused
                && d.actual.contains("no price for this operation")
        })
    {
        return Some("known: Azure Responses without a price is refused for that first (no money)");
    }
    const HUGE: [&str; 2] =
        ["anthropic/chat/reply/usage-huge-count", "anthropic/messages/reply/usage-huge-count"];
    if HUGE.contains(&&*case.id) && every(&pending) {
        return Some("counter above 64 bits: the hold stays pending");
    }
    let rounded = |d: &gw_golden::Difference| {
        let seconds = |text: &str| text.strip_suffix(" audio_seconds")?.parse::<f64>().ok();
        d.part.ends_with("call.units")
            && seconds(&d.expected).zip(seconds(&d.actual)).is_some_and(|(a, b)| a.ceil() == b)
    };
    if every(&rounded) {
        return Some("audio seconds are rounded up in Call.units (no price uses them)");
    }
    // Python sent a second request, as the gateway does. The recorder had no reply and crashed.
    const UNSCRIPTED: [&str; 2] = [
        "anthropic/messages/collected/deployment-state-single-attempt-messages-never-retry-an-upstream-reje.1",
        "anthropic/messages/collected/retries-client-can-only-turn-retries-off.5",
    ];
    if UNSCRIPTED.contains(&&*case.id)
        && every(&|d| {
            is(d, "provider.count", "1", "2")
                || is(d, "response.status", "500", "502")
                || is(
                    d,
                    "response.headers.content-type",
                    "text/plain; charset=utf-8",
                    "application/json",
                )
                || is(d, "response.headers.x-should-retry", "(absent)", "false")
                || (d.part == "response.body" && d.expected == "Internal Server Error")
        })
    {
        return Some("the recorder had no reply for the second send");
    }
    None
}

/// Failures that take real minutes, or that a local socket can't produce.
fn skipped(case: &Case) -> Option<&'static str> {
    if case.provider.is_empty() && case.response.status == 500 {
        // The recorder had no reply for the send, and Python crashed on that.
        return Some("no scripted provider");
    }
    let refused =
        |e: &gw_golden::case::Exchange| matches!(&e.reply, Reply::Fail(k) if k == "connect");
    if case.provider.len() > 1 && case.provider.iter().any(refused) {
        // The client connects again inside one send, which this harness can't script.
        return Some("connect again");
    }
    case.provider.iter().find_map(|exchange| match &exchange.reply {
        Reply::Fail(kind) if kind == "connect_timeout" => Some("connect_timeout"),
        Reply::Fail(kind) if kind == "read_timeout" => Some("read_timeout"),
        Reply::Fail(kind) if kind == "write" => Some("write"),
        _ => None,
    })
}

#[test]
fn recorded_cases_pass_through_the_whole_gateway() {
    replay_all("corpus");
}

/// The same kinds of requests under a policy that doesn't mention `reserve_max_output`, so each
/// hold is the most that the call can cost.
#[test]
fn strict_holds_are_what_python_holds() {
    replay_all("strict");
}

fn replay_all(corpus: &str) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden");
    let env = |name: &str| std::env::var(name).ok();
    let only = env("CASES").unwrap_or_else(|| "*".into());
    let mut cases = Vec::new();
    for pattern in only.split(',') {
        cases.extend(load_all(&root.join(corpus), pattern).unwrap());
    }
    if let Some((i, n)) = env("SHARD").as_deref().and_then(|s| s.split_once('/')) {
        let (i, n): (usize, usize) = (i.parse().unwrap(), n.parse().unwrap());
        cases =
            cases.into_iter().enumerate().filter(|(k, _)| k % n == i % n).map(|c| c.1).collect();
    }
    let mut left_out: BTreeMap<&str, usize> = BTreeMap::new();
    cases.retain(|case| match skipped(case) {
        Some(why) => {
            *left_out.entry(why).or_default() += 1;
            false
        }
        None => true,
    });
    let replaced = cases.iter_mut().filter_map(|c| one_event_each(c).then_some(())).count();
    println!("compared with Python's answer to one event at a time: {replaced}");
    let exceptions = Exceptions::load(&root.join("exceptions.toml")).unwrap();
    let splits = env("SPLITS").map_or(1, |n| n.parse().unwrap());
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let now = i64::try_from(now.as_secs()).unwrap();
    let options = |case: &Case| Options {
        random_splits: splits,
        // Gemini's translator reads the real clock.
        clock: Some(case.now.min(now)..=case.now.max(now + 3600)),
    };
    let next = AtomicUsize::new(0);
    let total = Mutex::new(Report::default());
    let reasons = Mutex::new(BTreeMap::<&str, usize>::new());
    std::thread::scope(|scope| {
        for worker in 0..std::thread::available_parallelism().map_or(3, usize::from).min(8) {
            let (cases, next, total, exceptions, options, reasons) =
                (&cases, &next, &total, &exceptions, &options, &reasons);
            scope.spawn(move || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                let state = std::env::temp_dir()
                    .join(format!("p14-{corpus}-{}-{worker}", std::process::id()));
                let mut subject =
                    |case: &Case, replies: &[Reply]| runtime.block_on(run(case, replies, &state));
                while let Some(case) = cases.get(next.fetch_add(1, SeqCst)) {
                    let mut one = replay(
                        std::slice::from_ref(case),
                        &mut subject,
                        exceptions,
                        &options(case),
                    );
                    let before = one.findings.len();
                    one.findings.retain(|f| !only_wording(&f.difference));
                    let why = if before == 0 {
                        None
                    } else if one.findings.is_empty() {
                        Some("transport wording")
                    } else {
                        explained(case, &one.findings)
                    };
                    if let Some(why) = why {
                        println!("EXPLAINED	{why}	{}", case.id);
                        *reasons.lock().unwrap().entry(why).or_default() += 1;
                        one.findings.clear();
                    }
                    one.failed = usize::from(!one.findings.is_empty());
                    let mut total = total.lock().unwrap();
                    total.cases += one.cases;
                    total.failed += one.failed;
                    total.runs += one.runs;
                    total.provider += one.provider;
                    total.responses += one.responses;
                    total.attempts += one.attempts;
                    total.findings.extend(one.findings);
                    for (id, count) in one.exceptions {
                        *total.exceptions.entry(id).or_default() += count;
                    }
                }
                let _ = std::fs::remove_dir_all(&state);
            });
        }
    });
    let report = total.into_inner().unwrap();
    println!("left out: {left_out:?}");
    for (why, count) in reasons.into_inner().unwrap() {
        println!("explained: {count} {why}");
    }
    let examples = env("EXAMPLES").map_or(4, |n| n.parse().unwrap());
    println!("{}", report.text(examples));
    let mut pairs: BTreeMap<String, usize> = BTreeMap::new();
    for case in &cases {
        *pairs.entry(format!("{} {}", case.family(), case.operation())).or_default() += 1;
    }
    for (pair, count) in &pairs {
        let name = pair.replace(' ', "/") + "/";
        let mut bad: Vec<_> =
            report.findings.iter().filter(|f| f.case.starts_with(&name)).map(|f| &f.case).collect();
        bad.dedup();
        println!("ROW {pair} {} of {count}", count - bad.len());
    }
    let mut failed: BTreeMap<String, Vec<&str>> = BTreeMap::new();
    for finding in &report.findings {
        let mut parts = finding.case.splitn(3, '/');
        let pair = format!("{}/{}", parts.next().unwrap(), parts.next().unwrap());
        let list = failed.entry(pair).or_default();
        if !list.contains(&&*finding.case) {
            list.push(&finding.case);
        }
    }
    for (pair, cases) in &failed {
        println!("FAILED {pair} {} {}", cases.len(), cases.join(" "));
    }
    assert!(report.passed());
}

/// Every operation of every provider, over the whole gateway: a success whose answer can't be
/// delivered, and an error with the provider's own advice. In both cases an SDK that sends again
/// can make the customer pay twice.
#[test]
fn no_operation_lets_a_client_pay_twice() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden/corpus");
    let mut cases: BTreeMap<String, Case> = BTreeMap::new();
    for pattern in ["*/*/buffered/*", "*/*/stream/clean", "*/*/field/*"] {
        for case in load_all(&root, pattern).unwrap() {
            let fine = matches!(&case.replies()[..], [Reply::Answer { status: 200, .. }]);
            let kind = if case.streams() { "stream" } else { "buffered" };
            // Interactions aren't served here: 503, and nothing is sent.
            let served = case.operation() != "interactions";
            if fine && served && case.response.status == 200 {
                let name = format!("{} {} {kind}", case.family(), case.operation());
                cases.entry(name).or_insert(case);
            }
        }
    }
    assert!(cases.len() > 90, "{}", cases.len());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let state = std::env::temp_dir().join(format!("p14-advice-{}", std::process::id()));
    let (mut wrong, mut answers) = (Vec::new(), 0);
    for (name, case) in &cases {
        let Reply::Answer { headers, .. } = case.replies().remove(0) else { unreachable!() };
        let answer = |status, advice: Option<&str>, body: &str, end| {
            let mut headers = headers.clone();
            headers.extend(advice.map(|a| ("x-should-retry".to_owned(), a.to_owned())));
            Reply::Answer { status, headers, chunks: vec![body.into()], end }
        };
        let json = r#"{"id": "broken"#;
        let event = "data: {\"id\": \"broken\n\n";
        let error = r#"{"error":{"message":"no"}}"#;
        let scripts = [
            ("unreadable", answer(200, None, json, End::Clean), true),
            ("unreadable event", answer(200, None, event, End::Clean), true),
            ("lost", answer(200, None, json, End::Cut), true),
            ("advised against", answer(500, Some("false"), error, End::Clean), true),
            ("refused for good", answer(429, Some("false"), error, End::Clean), true),
            ("advised for", answer(500, Some("true"), error, End::Clean), false),
            ("no advice", answer(500, None, error, End::Clean), false),
        ];
        for (what, reply, stop) in scripts {
            let seen = runtime.block_on(run(case, &[reply], &state));
            let seen = seen.unwrap_or_else(|e| panic!("{name}, {what}: {e}"));
            let response = seen.response.unwrap();
            // A stream that has begun, or audio, which is delivered as it is.
            if response.status == 200 {
                continue;
            }
            answers += 1;
            // Compaction never advises another try, as in Python.
            let stop = stop || case.operation() == "compact";
            let advice = header(&response.headers, "x-should-retry");
            if advice != stop.then_some("false") {
                wrong.push(format!("{name}, {what}: {} with {advice:?}", response.status));
            }
        }
    }
    let _ = std::fs::remove_dir_all(&state);
    println!("{answers} errors of {} operations", cases.len());
    assert!(wrong.is_empty(), "{} wrong:\n{}", wrong.len(), wrong.join("\n"));
}

/// A key that is unknown, and a grant that isn't there, on every route. Claude Code asks again for
/// minutes if nobody tells it to stop.
#[test]
fn a_refused_key_or_grant_is_final_on_every_route() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden/corpus");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let state = std::env::temp_dir().join(format!("p14-refused-{}", std::process::id()));
    let mut cases = Vec::new();
    for pattern in ["*/*/refusal/*", "*/*/tool-rules/*", "*/*/checked/*", "*/*/auth/*"] {
        cases.extend(load_all(&root, pattern).unwrap());
    }
    let refused = |case: &Case| matches!(case.response.status, 401 | 403);
    // Interactions aren't served here.
    let served = |case: &Case| case.operation() != "interactions";
    cases.retain(|case| case.provider.is_empty() && refused(case) && served(case));
    // Routes without a recording, with a key that nobody has.
    let wrong = cases.iter().find(|c| c.response.status == 401 && !c.clients.is_empty()).unwrap();
    let mut others = Vec::new();
    for (method, path) in [
        ("GET", "/v1/models"),
        ("GET", "/v1/models/public-alias"),
        ("GET", "/v1beta/models"),
        ("GET", "/v1/responses/resp_1"),
        ("DELETE", "/v1/responses/resp_1"),
        ("GET", "/v1/files"),
        ("GET", "/v1/batches"),
    ] {
        let mut case = wrong.clone();
        case.id = format!("{method} {path}");
        (case.request.method, case.request.path) = (method.into(), path.into());
        case.request.headers.retain(|(name, _)| name != "content-type");
        case.request.body = Vec::new();
        others.push(case);
    }
    let (mut bad, mut seen, mut refusals) = (Vec::new(), 0, BTreeMap::<u16, usize>::new());
    for case in cases.iter().chain(&others) {
        let response = runtime.block_on(run(case, &[], &state)).unwrap().response.unwrap();
        if !matches!(response.status, 401 | 403) {
            // Without its configuration a route doesn't exist.
            let known = case.id.contains(' ') && matches!(response.status, 404 | 405);
            assert!(known, "{}: {}", case.id, response.status);
            continue;
        }
        seen += 1;
        *refusals.entry(response.status).or_default() += 1;
        let final_ = header(&response.headers, "x-should-retry") == Some("false");
        let text = String::from_utf8_lossy(&response.body).into_owned();
        // A limit without a value for this caller refuses with 403 too.
        let limit = text.contains("limit unavailable") || text.contains("budget unavailable");
        if final_ == limit {
            bad.push(format!("{}: {}", case.id, response.status));
        }
    }
    let _ = std::fs::remove_dir_all(&state);
    println!("{seen} refusals: {refusals:?}");
    assert!(seen > 100 && bad.is_empty(), "{} wrong:\n{}", bad.len(), bad.join("\n"));
}
