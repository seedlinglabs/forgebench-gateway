//! Stored responses built from JSON, with a provider that plays a script. Nothing leaves the
//! process.
#![allow(dead_code)]

use bytes::Bytes;
use gw_policy_config::{AccessPolicy, StoredConfig, StoredRoute};
use gw_store_local::{MemoryMinutes, MinuteLimits};
use gw_store_sqlite::{SqliteBudget, SqliteKeys, digest};
use gw_stored_responses::{Log, Parts, StoredClient, StoredResponses, Verb, parse_body};
use gw_types::{
    AttemptCx, BoxFuture, Cap, Destination, Family, GatewayError, HttpRequest, KeyStore, Outbound,
    ProviderBody, ProviderReply, ReplyHead, Secret, SystemClock, Target, Units,
};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub struct Script {
    pub reply: Json,
    pub sent: Vec<Json>,
    pub keys: PathBuf,
    pub ledger: PathBuf,
    /// Every send is also appended here and synced, as evidence that survives a kill.
    pub log: Option<PathBuf>,
}
#[derive(Clone, Default)]
pub struct Fake(pub Arc<Mutex<Script>>);

struct Chunks(Vec<Bytes>, bool);
impl ProviderBody for Chunks {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Bytes>, GatewayError>> {
        let next = match self.0.pop() {
            Some(chunk) => Ok(Some(chunk)),
            None if self.1 => Err(GatewayError::reply_rejected("cut")),
            None => Ok(None),
        };
        Box::pin(std::future::ready(next))
    }
    fn close(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

fn lines(value: &Json) -> Vec<String> {
    value.as_array().into_iter().flatten().map(|v| v.as_str().unwrap().to_owned()).collect()
}
fn pairs(value: &Json) -> Vec<(String, String)> {
    let text = |v: &Json| v.as_str().unwrap().to_owned();
    value.as_array().into_iter().flatten().map(|p| (text(&p[0]), text(&p[1]))).collect()
}
pub fn sql(path: &PathBuf, statements: &[String]) {
    if !statements.is_empty() {
        let db = rusqlite::Connection::open(path).unwrap();
        db.busy_timeout(Duration::from_secs(5)).unwrap();
        statements.iter().for_each(|text| db.execute_batch(text).unwrap());
    }
}

impl StoredClient for Fake {
    fn send<'a>(
        &'a self,
        verb: Verb,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(async move {
            let mut script = self.0.lock().unwrap();
            let method = match verb {
                Verb::Post => "POST",
                Verb::Get => "GET",
                Verb::Delete => "DELETE",
            };
            let mut headers: Vec<_> = out.headers.iter().map(|(n, v)| json!([n, v])).collect();
            headers.push(json!(["authorization", format!("Bearer {}", target.key.expose())]));
            headers.sort_by_key(|h| h[0].as_str().unwrap().to_owned());
            let body = String::from_utf8(out.body.to_bytes().to_vec()).unwrap();
            let line = json!([method, out.url, headers, body]);
            if script.reply["fail"] == "connect" {
                return Err(GatewayError::transport("ConnectError"))
                    .map_err(|e| GatewayError { sent: gw_types::Sent::No, ..e });
            }
            if let Some(path) = &script.log {
                let mut log =
                    std::fs::OpenOptions::new().append(true).create(true).open(path).unwrap();
                writeln!(log, "{line}").unwrap();
                log.sync_all().unwrap();
            }
            script.sent.push(line);
            cx.mark_sent();
            let during = &script.reply["during"];
            sql(&script.keys, &lines(&during["keys"]));
            sql(&script.ledger, &lines(&during["ledger"]));
            if script.reply["fail"] == "read" {
                return Err(GatewayError::transport("ReadError"));
            }
            let status = u16::try_from(script.reply["status"].as_u64().unwrap()).unwrap();
            let headers = pairs(&script.reply["headers"]);
            let head = ReplyHead { status, headers };
            // The real client does this: see `request_id` in gw-http-client.
            let id = head.header("x-request-id").filter(|id| {
                id.len() == 36
                    && id.strip_prefix("req_").is_some_and(|rest| {
                        rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                    })
            });
            cx.evidence.observe("openai", id);
            if !(200..300).contains(&status) {
                return Err(GatewayError::provider(status, "no"));
            }
            let text = script.reply["body"].as_str().unwrap().to_owned();
            let half = text.len() / 2;
            let raw = Bytes::from(text);
            let chunks = vec![raw.slice(half..), raw.slice(..half)];
            let cut = script.reply["fail"] == "cut";
            Ok(ProviderReply { head, body: Box::new(Chunks(chunks, cut)) })
        })
    }
}

pub struct Served {
    pub service: StoredResponses,
    pub keys: Arc<SqliteKeys>,
    pub fake: Fake,
}

fn units(value: &Json) -> Units {
    Units(value.as_u64().unwrap().into())
}
fn set(value: &Json) -> BTreeSet<String> {
    lines(value).into_iter().collect()
}
fn grants(value: &Json) -> Option<BTreeMap<String, BTreeSet<String>>> {
    Some(value.as_object()?.iter().map(|(k, v)| (k.clone(), set(v))).collect())
}
fn names(value: &Json) -> BTreeMap<String, String> {
    let pair = |(k, v): (&String, &Json)| (k.clone(), v.as_str().unwrap().to_owned());
    value.as_object().into_iter().flatten().map(pair).collect()
}

pub fn open(command: &Json) -> Result<Served, String> {
    open_with(command, |_| (), Arc::new(|line| eprintln!("{line}")))
}

/// `change` can replace parts.
pub fn open_with(
    command: &Json,
    change: impl FnOnce(&mut Parts),
    log: Log,
) -> Result<Served, String> {
    let path = |name: &str| PathBuf::from(command[name].as_str().unwrap());
    let ledger_id = command["ledger_id"].as_str().unwrap();
    let fake = Fake::default();
    {
        let mut script = fake.0.lock().unwrap();
        (script.keys, script.ledger) = (path("keys_db"), path("path"));
        script.log = command["log"].as_str().map(PathBuf::from);
    }
    let (mut routes, mut targets) = (BTreeMap::new(), HashMap::new());
    for (alias, route) in command["routes"].as_object().unwrap() {
        let model = route["model"].as_str().unwrap().to_owned();
        targets.insert(
            alias.clone(),
            Target {
                family: Family("openai"),
                model: model.clone(),
                key: Secret::new(route["key"].as_str().unwrap()),
                destination: Destination::Fixed,
                timeout: Duration::from_secs(30),
                replicas: Vec::new(),
            },
        );
        let route = StoredRoute {
            model,
            input: units(&route["input"]),
            cached_input: units(&route["cached"]),
            output: units(&route["output"]),
            snapshots: lines(&route["snapshots"]),
            retain_text: route["retain"].as_bool().unwrap(),
        };
        routes.insert(alias.clone(), route);
    }
    let membership = names(&command["membership"]);
    let cap = |scope: String, caps: &Json| Cap {
        scope,
        daily: caps.get("daily").map(units),
        monthly: caps.get("monthly").map(units),
    };
    let (clients, teams) = (&command["clients"], &command["teams"]);
    let mut caps: HashMap<String, Arc<[Cap]>> = HashMap::new();
    let teamed = teams.as_object().is_some_and(|t| !t.is_empty());
    let accounts: Vec<&String> = if teamed {
        membership.keys().collect()
    } else {
        clients.as_object().unwrap().keys().collect()
    };
    for client in accounts {
        let own = clients.get(client).map(|caps| cap(format!("client:{client}"), caps));
        let team = membership.get(client).filter(|_| teamed);
        let team = team.map(|team| cap(format!("team:{team}"), &teams[team]));
        caps.insert(client.clone(), own.into_iter().chain(team).collect());
    }
    let team_models = grants(&command["team_models"]);
    let team_operations = grants(&command["team_operations"]);
    let restricted = team_models.is_some() || team_operations.is_some();
    let access = AccessPolicy {
        membership: restricted.then(|| membership.clone()),
        models: team_models,
        operations: team_operations,
        ..AccessPolicy::default()
    };
    let minutes = command["limits"].as_object().map(|limits| {
        let bounds = |v: &Json| gw_types::Bounds { rpm: v["rpm"].as_u64(), tpm: v["tpm"].as_u64() };
        let clients = limits.iter().map(|(k, v)| (k.clone(), bounds(v))).collect();
        let limits = MinuteLimits { clients: Some(clients), ..MinuteLimits::default() };
        let store = MemoryMinutes::clients(&limits, Arc::new(SystemClock::new())).unwrap();
        Arc::new(store) as Arc<dyn gw_types::MinuteStore>
    });
    let keys = Arc::new(SqliteKeys::open(&path("keys_db"), false).map_err(|e| e.to_string())?);
    let mut parts = Parts {
        config: StoredConfig { key: Secret::new(command["key"].as_str().unwrap()), routes },
        targets,
        budget: Arc::new(SqliteBudget::new(&path("path"), ledger_id).unwrap()),
        caps,
        membership,
        keys: keys.clone(),
        access: Arc::new(access),
        tool_aliases: set(&command["tool_aliases"]),
        minutes,
        slots: None,
        client: Arc::new(fake.clone()),
        log,
    };
    change(&mut parts);
    let service = StoredResponses::open(&path("path"), ledger_id, parts);
    Ok(Served { service: service.map_err(|e| e.to_string())?, keys, fake })
}

pub fn request(command: &Json) -> HttpRequest {
    let text = |name: &str| command[name].as_str().unwrap().to_owned();
    let mut headers: Vec<(String, Bytes)> =
        pairs(&command["headers"]).into_iter().map(|(n, v)| (n, v.into())).collect();
    headers.insert(0, ("Authorization".into(), format!("Bearer {}", text("bearer")).into()));
    HttpRequest {
        method: text("method"),
        path: String::new(),
        query: command["query"].as_str().map(str::to_owned),
        headers,
        body: text("body").into(),
        peer: ([127, 0, 0, 1], 1).into(),
    }
}

pub async fn call(served: &Served, command: &Json) -> Json {
    let text = |name: &str| command[name].as_str().unwrap().to_owned();
    let request = request(command);
    {
        let mut script = served.fake.0.lock().unwrap();
        script.reply = command["reply"].clone();
        script.sent.clear();
    }
    let digest = digest(&text("bearer"));
    let caller = served.keys.lookup(&digest).await.unwrap();
    let Some(caller) = caller else { return json!({"status": 401, "sent": []}) };
    let reply = if request.method == "POST" {
        let Some(body) = parse_body(&request.body) else {
            return json!({"status": 400, "sent": []});
        };
        served.service.create(request, caller, body).await
    } else {
        served.service.resource(request, caller, text("handle")).await
    };
    let sent = std::mem::take(&mut served.fake.0.lock().unwrap().sent);
    let mut headers = reply.headers;
    headers.sort();
    let body = String::from_utf8(reply.body.to_vec()).unwrap();
    json!({"status": reply.status, "headers": headers, "body": body, "sent": sent})
}

/// A private folder that is removed at the end.
pub struct Temp(PathBuf);
impl Temp {
    pub fn new() -> Self {
        use std::os::unix::fs::DirBuilderExt;
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let name = format!("p26-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst));
        let path = std::env::temp_dir().join(name);
        std::fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
