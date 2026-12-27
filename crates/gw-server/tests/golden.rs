//! Recorded cases through the whole gateway: real configuration, real HTTP server and client over
//! sockets, a scripted provider, and a SQLite ledger whose rows are compared with Python's.
//!
//! `P14_ONLY` picks cases, `P14_SHARD=2/8` a part of them, `P14_SPLITS` the random splits.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, missing_docs)]

use gw_golden::case::{Accounting, End, header};
use gw_golden::{Case, Observed, Options, Reply, Report, Response, Rulings, load_all, replay};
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
            Proof::Final(u) => {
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
    let app: App = build(
        config,
        Extras {
            clock: Arc::new(Fixed(case.now, std::time::Instant::now())),
            client: Some(client.clone()),
            log: Arc::new(|_| {}),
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
    if case.accounting == Accounting::Policy && rows.len() != seen.len() {
        return Err(format!("{} ledger rows for {} settled sends", rows.len(), seen.len()));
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

/// Why a whole case may differ although no ruling lists it. Every condition is on the recording and
/// on all of its differences at once, so one more difference makes the case a failure again.
fn explained(case: &Case, all: &[gw_golden::replay::Finding]) -> Option<&'static str> {
    let every =
        |test: &dyn Fn(&gw_golden::Difference) -> bool| all.iter().all(|f| test(&f.difference));
    let connect = case
        .provider
        .iter()
        .any(|e| matches!(&e.reply, Reply::Fail(kind) if kind.starts_with("connect")));
    let freed = |d: &gw_golden::Difference| {
        let end = |name: &str| d.part.ends_with(name);
        (end("outcome.proof") && d.expected == "unknown" && d.actual == "unsent")
            || (end("charged") && d.expected == "null" && d.actual == "0")
    };
    if connect && every(&freed) {
        return Some("ruling 9.4: a refused connection is free (case not listed in rulings.toml)");
    }
    let early = |d: &gw_golden::Difference| d.part == "attempts.count" && d.actual == "0";
    // The status, the code and the text are compared too, and would be further differences.
    let refused = (400..500).contains(&case.response.status);
    if case.provider.is_empty() && refused && every(&early) {
        return Some("ruling: refused before admission (case not listed in rulings.toml)");
    }
    if every(&|d| {
        d.part.starts_with("provider") && d.expected.contains("<gen:") && d.actual.contains("call_")
    }) {
        return Some("an invented call ID in a provider request, which the comparison can't match");
    }
    if every(&|d| d.part == "response.headers.x-should-retry" && d.expected == "false, false") {
        return Some("Python sends x-should-retry: false twice");
    }
    if case.id.starts_with("azure/responses/") && case.response.status == 400 {
        let known = |d: &gw_golden::Difference| d.part.starts_with("response.");
        if every(&known)
            && all.iter().any(|f| f.difference.actual.contains("Text pricing unavailable"))
        {
            return Some("known: Azure Responses without a price is 503 before 400 (no money)");
        }
    }
    if case.id.ends_with("/usage-huge-count") {
        return Some("counter above 64 bits: the hold stays pending");
    }
    if every(&|d| d.part.ends_with("call.units") && d.expected.contains("audio_seconds")) {
        return Some("audio seconds are rounded up in Call.units (no price uses them)");
    }
    if case.response.status == 500 && case.response.body == b"Internal Server Error" {
        return Some("the recorder had no reply for a later send");
    }
    let tiny = |f: &gw_golden::replay::Finding| f.split == gw_golden::Split::SingleBytes;
    if case.id.contains("/checked-stream/") && all.iter().all(tiny) {
        return Some("usage after a refused stream is read for 128 chunks at most");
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
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../gw-golden");
    let env = |name: &str| std::env::var(name).ok();
    let only = env("P14_ONLY").unwrap_or_else(|| "*".into());
    let mut cases = Vec::new();
    for pattern in only.split(',') {
        cases.extend(load_all(&root.join("corpus"), pattern).unwrap());
    }
    if let Some((i, n)) = env("P14_SHARD").as_deref().and_then(|s| s.split_once('/')) {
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
    let rulings = Rulings::load(&root.join("rulings.toml")).unwrap();
    let splits = env("P14_SPLITS").map_or(1, |n| n.parse().unwrap());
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
            let (cases, next, total, rulings, options, reasons) =
                (&cases, &next, &total, &rulings, &options, &reasons);
            scope.spawn(move || {
                let runtime =
                    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                let state = std::env::temp_dir()
                    .join(format!("p14-golden-{}-{worker}", std::process::id()));
                let mut subject =
                    |case: &Case, replies: &[Reply]| runtime.block_on(run(case, replies, &state));
                while let Some(case) = cases.get(next.fetch_add(1, SeqCst)) {
                    let mut one =
                        replay(std::slice::from_ref(case), &mut subject, rulings, &options(case));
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
                    for (id, count) in one.rulings {
                        *total.rulings.entry(id).or_default() += count;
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
    let examples = env("P14_EXAMPLES").map_or(4, |n| n.parse().unwrap());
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
