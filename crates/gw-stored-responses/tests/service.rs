//! What random sequences don't reach: lost connections, late replies, clients that leave,
//! panics, locked ledgers, and what a stranger can see.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_store_sqlite::{ClientAccess, KeyRegistry, digest, provision_budget_db};
use gw_stored_responses::{
    Duty, Log, OpenError, Parts, PostOnly, StoredClient, StoredResponses, Verb, parse_body,
};
use gw_types::{
    AttemptCx, BoxFuture, GatewayError, KeyStore, MinuteAnswer, MinuteReceipt, MinuteStore,
    Outbound, ProviderClient, ProviderReply, Secret, SlotStore, SlotTicket, StoreError, Target,
};
use serde_json::{Value as Json, json};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::{Fake, Served, Temp, call, open_with, request};

const LEDGER_KEY: &str = "bGVkZ2VyLWtleS1mb3ItdGVzdHMtb25seS0wMTIzNDU=";
const PROVIDER_KEY: &str = "provider-key-1234567890";
const QUESTION: &str = "What is the private question?";
const ANSWER: &str = "The private answer.";

struct Lab {
    temp: Temp,
    served: Served,
    lines: Arc<Mutex<Vec<String>>>,
    config: Json,
}

impl Lab {
    fn new(change: impl FnOnce(&mut Parts)) -> Self {
        let temp = Temp::new();
        let (ledger, keys) = (temp.path("spend.db"), temp.path("keys.db"));
        let ledger_id = provision_budget_db(&ledger).unwrap();
        let registry = KeyRegistry::open(&keys, true).unwrap();
        for (key, client) in [("alice", "client-a"), ("alice-2", "client-a"), ("bob", "client-b")] {
            registry.register(key, &access(client)).unwrap();
        }
        let config = json!({
            "path": ledger, "keys_db": keys, "ledger_id": ledger_id, "key": LEDGER_KEY,
            "routes": {"mini": {"model": "gpt-4.1-mini", "key": PROVIDER_KEY, "input": 2,
                "cached": 1, "output": 10, "snapshots": [], "retain": true}},
            "clients": {"client-a": {"daily": 1_000_000}, "client-b": {"daily": 1_000_000}},
            "teams": {}, "membership": {}, "team_models": null, "team_operations": null,
            "tool_aliases": [], "limits": null,
        });
        let lines = Arc::new(Mutex::new(Vec::new()));
        let log: Log = {
            let lines = lines.clone();
            Arc::new(move |line: &str| lines.lock().unwrap().push(line.to_owned()))
        };
        let served = open_with(&config, change, log).unwrap();
        Self { temp, served, lines, config }
    }

    fn rows(&self) -> Vec<(Option<String>, Option<String>)> {
        let db = rusqlite::Connection::open(self.temp.path("spend.db")).unwrap();
        let mut query = db
            .prepare(
                "SELECT a.actual, o.state FROM budget_attempts AS a \
                 LEFT JOIN response_objects AS o USING (attempt) ORDER BY a.rowid",
            )
            .unwrap();
        let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
        rows.map(Result::unwrap).collect()
    }

    fn row(&self) -> (Option<String>, Option<String>) {
        let rows = self.rows();
        assert_eq!(rows.len(), 1);
        rows[0].clone()
    }

    async fn create(&self) -> Json {
        call(&self.served, &create("alice", json!({}))).await
    }

    async fn with(&self, method: &str, key: &str, handle: &str) -> Json {
        let body = if method == "GET" {
            answer()
        } else {
            json!({"id": "resp_up", "object": "response.deleted", "deleted": true})
        };
        let command = json!({"method": method, "body": "", "headers": [], "query": null,
            "bearer": key, "handle": handle,
            "reply": {"status": 200, "headers": [], "body": body.to_string()}});
        call(&self.served, &command).await
    }
}

fn access(client: &str) -> ClientAccess {
    ClientAccess {
        client_id: client.into(),
        models: ["mini".to_owned()].into(),
        operations: None,
        expires_at: None,
    }
}

fn answer() -> Json {
    json!({"id": "resp_up", "object": "response", "created_at": 1, "status": "completed",
        "model": "gpt-4.1-mini", "store": true,
        "output": [{"type": "message", "id": "msg_1", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": ANSWER, "annotations": []}]}],
        "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 4},
            "output_tokens": 5, "output_tokens_details": {"reasoning_tokens": 0},
            "total_tokens": 15}})
}
/// 6 * 2 + 4 * 1 + 5 * 10
const CHARGE: &str = "66";

fn create(key: &str, reply: Json) -> Json {
    let body = json!({"model": "mini", "input": QUESTION, "store": true, "max_output_tokens": 50});
    let mut all = json!({"status": 200, "headers": [], "body": answer().to_string()});
    for (name, value) in reply.as_object().unwrap() {
        all[name] = value.clone();
    }
    json!({"method": "POST", "body": body.to_string(), "headers": [], "query": null,
        "bearer": key, "reply": all})
}

fn id(answer: &Json) -> String {
    assert_eq!(answer["status"], 200, "{answer}");
    let body: Json = serde_json::from_str(answer["body"].as_str().unwrap()).unwrap();
    body["id"].as_str().unwrap().to_owned()
}

fn text(value: &str) -> Option<String> {
    Some(value.to_owned())
}

/// Runs something around the scripted provider.
struct Around {
    inner: Fake,
    before: Box<dyn Fn() + Send + Sync>,
    after: Box<dyn Fn() + Send + Sync>,
    sends: Arc<AtomicUsize>,
}
impl StoredClient for Around {
    fn send<'a>(
        &'a self,
        verb: Verb,
        out: Outbound,
        target: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        Box::pin(async move {
            self.sends.fetch_add(1, SeqCst);
            (self.before)();
            let reply = self.inner.send(verb, out, target, cx).await;
            (self.after)();
            reply
        })
    }
}

fn around(
    before: impl Fn() + Send + Sync + 'static,
    after: impl Fn() + Send + Sync + 'static,
) -> (Around, Arc<AtomicUsize>) {
    let sends = Arc::new(AtomicUsize::new(0));
    let inner = Fake::default();
    inner.0.lock().unwrap().reply =
        json!({"status": 200, "headers": [], "body": answer().to_string()});
    let (before, after) = (Box::new(before), Box::new(after));
    (Around { inner, before, after, sends: sends.clone() }, sends)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_connection_returns_the_money() {
    let lab = Lab::new(|_| ());
    let reply = call(&lab.served, &create("alice", json!({"fail": "connect"}))).await;
    assert_eq!((&reply["status"], &reply["sent"]), (&json!(502), &json!([])));
    assert_eq!(lab.row(), (text("0"), None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_reply_leaves_a_record_with_its_request_id() {
    let lab = Lab::new(|_| ());
    let headers = json!([["x-request-id", format!("req_{}", "a".repeat(32))]]);
    let reply = json!({"fail": "cut", "headers": headers});
    assert_eq!(call(&lab.served, &create("alice", reply)).await["status"], 502);
    assert_eq!(lab.row(), (None, text("dispatched")));
    let db = rusqlite::Connection::open(lab.temp.path("spend.db")).unwrap();
    let noted: String =
        db.query_row("SELECT request_id FROM budget_requests", [], |row| row.get(0)).unwrap();
    assert_eq!(noted, format!("req_{}", "a".repeat(32)));
    assert!(lab.lines.lock().unwrap()[0].contains("Reconcile"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_after_the_deadline_is_charged_but_not_shown() {
    let (client, _) = around(|| (), || std::thread::sleep(Duration::from_millis(120)));
    let lab = Lab::new(|parts| {
        parts.client = Arc::new(client);
        parts.targets.get_mut("mini").unwrap().timeout = Duration::from_millis(100);
    });
    assert_eq!(lab.create().await["status"], 502);
    assert_eq!(lab.row(), (text(CHARGE), None));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_leaves_stops_nothing() {
    let (started, wait) = std::sync::mpsc::channel();
    let (client, sends) = around(
        move || started.send(()).unwrap(),
        || std::thread::sleep(Duration::from_millis(100)),
    );
    let lab = Lab::new(|parts| parts.client = Arc::new(client));
    let command = create("alice", json!({}));
    let caller = lab.served.keys.lookup(&digest("alice")).await.unwrap().unwrap();
    let body = parse_body(command["body"].as_str().unwrap().as_bytes()).unwrap();
    let service = lab.served.service.clone();
    let task = tokio::spawn(async move { service.create(request(&command), caller, body).await });
    tokio::task::spawn_blocking(move || wait.recv().unwrap()).await.unwrap();
    task.abort();
    lab.served.service.idle().await;
    assert_eq!(lab.row(), (text(CHARGE), text("active")));
    assert_eq!(sends.load(SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_panic_during_the_send_keeps_the_record() {
    let (client, _) = around(|| (), || panic!("test"));
    let slots = Arc::new(Slots::default());
    let used = slots.clone();
    let lab = Lab::new(|parts| {
        parts.client = Arc::new(client);
        parts.slots = Some(used);
    });
    assert_eq!(lab.create().await["status"], 503);
    assert_eq!(lab.row(), (None, text("dispatched")));
    for _ in 0..100 {
        if slots.0.load(SeqCst) == 0 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the slot was not returned");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_locked_ledger_after_the_send_keeps_the_record() {
    let path = Arc::new(Mutex::new(PathBuf::new()));
    let known = path.clone();
    let lock = move || {
        let path = known.lock().unwrap().clone();
        let (ready, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let db = rusqlite::Connection::open(path).unwrap();
            db.execute_batch("BEGIN IMMEDIATE").unwrap();
            ready.send(()).unwrap();
            std::thread::sleep(Duration::from_secs(9));
        });
        wait.recv().unwrap();
    };
    let (client, sends) = around(|| (), lock);
    let lab = Lab::new(|parts| parts.client = Arc::new(client));
    *path.lock().unwrap() = lab.temp.path("spend.db");
    assert_eq!(lab.create().await["status"], 503);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(lab.row(), (None, text("dispatched")));
    assert_eq!(sends.load(SeqCst), 1);
    assert!(lab.lines.lock().unwrap()[0].starts_with(&format!("Settlement of {CHARGE} failed")));
}

#[tokio::test(flavor = "multi_thread")]
async fn nobody_else_can_use_a_handle() {
    let lab = Lab::new(|_| ());
    let handle = id(&lab.create().await);
    let child = |key: &str| {
        let mut command = create(key, json!({}));
        let body = json!({"model": "mini", "input": "And then?", "store": true,
            "max_output_tokens": 50, "previous_response_id": handle});
        command["body"] = body.to_string().into();
        command
    };
    let missing = lab.with("GET", "bob", &format!("resp_fb_{}", "0".repeat(64))).await;
    assert_eq!(missing["status"], 404);
    // Another client, and another key of the same client. The answer never says which.
    for key in ["bob", "alice-2"] {
        for method in ["GET", "DELETE"] {
            assert_eq!(lab.with(method, key, &handle).await, missing, "{method} {key}");
        }
        assert_eq!(call(&lab.served, &child(key)).await, missing, "{key}");
    }
    for guess in ["resp_up", &handle[..71], &handle.to_uppercase(), &format!("{handle} ")] {
        assert_eq!(lab.with("GET", "alice", guess).await, missing, "{guess}");
    }
    assert_eq!(lab.with("GET", "alice", &handle).await["status"], 200);
    let registry = KeyRegistry::open(&lab.temp.path("keys.db"), false).unwrap();
    assert!(registry.rotate("alice", "alice-new").unwrap());
    assert_eq!(lab.with("GET", "alice-new", &handle).await, missing);
    assert_eq!(call(&lab.served, &child("alice-new")).await, missing);
    assert_eq!(lab.with("GET", "alice", &handle).await["status"], 401);
}

#[tokio::test(flavor = "multi_thread")]
async fn one_of_two_deletes_wins() {
    let lab = Lab::new(|_| ());
    for _ in 0..20 {
        let handle = id(&lab.create().await);
        let caller = lab.served.keys.lookup(&digest("alice")).await.unwrap().unwrap();
        lab.served.fake.0.lock().unwrap().reply = json!({"status": 200, "headers": [], "body":
            json!({"id": "resp_up", "object": "response.deleted", "deleted": true}).to_string()});
        lab.served.fake.0.lock().unwrap().sent.clear();
        let delete = || {
            let command = json!({"method": "DELETE", "body": "", "headers": [], "query": null,
                "bearer": "alice"});
            lab.served.service.resource(request(&command), caller.clone(), handle.clone())
        };
        let (a, b) = tokio::join!(delete(), delete());
        let mut both = [a.status, b.status];
        both.sort_unstable();
        assert_eq!(both, [200, 404]);
        assert_eq!(lab.served.fake.0.lock().unwrap().sent.len(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_ledger_key_is_no_credential() {
    let lab = Lab::new(|_| ());
    let registry = KeyRegistry::open(&lab.temp.path("keys.db"), false).unwrap();
    registry.register(LEDGER_KEY, &access("client-a")).unwrap();
    let handle = id(&lab.create().await);
    assert_eq!(call(&lab.served, &create(LEDGER_KEY, json!({}))).await["status"], 403);
    assert_eq!(lab.with("GET", LEDGER_KEY, &handle).await["status"], 404);
    assert_eq!(lab.served.service.credential_digest(), digest(LEDGER_KEY));
    assert_eq!(lab.rows().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn another_key_or_ledger_opens_nothing_and_changes_nothing() {
    let lab = Lab::new(|_| ());
    id(&lab.create().await);
    let path = lab.temp.path("spend.db");
    let before = std::fs::read(&path).unwrap();
    let ledger_id = lab.config["ledger_id"].as_str().unwrap();
    let other = Secret::new(&format!("{}=", "A".repeat(43)));
    let check = |id: &str, key: &Secret| StoredResponses::check(&path, id, key);
    assert_eq!(check(ledger_id, &Secret::new(LEDGER_KEY)), Ok(()));
    assert_eq!(check(ledger_id, &other), Err(OpenError::Ledger));
    assert_eq!(check(&"0".repeat(32), &Secret::new(LEDGER_KEY)), Err(OpenError::Ledger));
    assert_eq!(check(ledger_id, &Secret::new("short")), Err(OpenError::Config));
    let mut config = lab.config.clone();
    config["key"] = other.expose().into();
    assert!(open_with(&config, |_| (), Arc::new(|_| ())).is_err());
    assert_eq!(std::fs::read(&path).unwrap(), before);

    // A ledger without tables passes the check and stays without them.
    let empty = lab.temp.path("empty.db");
    let id = provision_budget_db(&empty).unwrap();
    let before = std::fs::read(&empty).unwrap();
    assert_eq!(StoredResponses::check(&empty, &id, &other), Ok(()));
    assert_eq!(std::fs::read(&empty).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_private_is_written_or_shown() {
    let lab = Lab::new(|_| ());
    let handle = id(&lab.create().await);
    let mut shown = String::new();
    let quote = format!("{QUESTION} {PROVIDER_KEY} resp_up");
    for reply in [
        json!({"status": 500, "body": quote}),
        json!({"status": 200, "body": quote}),
        json!({"fail": "read"}),
        json!({"fail": "cut"}),
        json!({"fail": "connect"}),
    ] {
        shown += &call(&lab.served, &create("alice", reply)).await["body"].to_string();
    }
    shown += &lab.with("GET", "bob", &handle).await.to_string();
    shown += &lab.lines.lock().unwrap().join("\n");
    assert!(lab.lines.lock().unwrap().len() >= 4);
    let mut file = std::fs::read(lab.temp.path("spend.db")).unwrap();
    for secret in [QUESTION, ANSWER, PROVIDER_KEY, "resp_up", &handle, "alice", LEDGER_KEY] {
        assert!(!shown.contains(secret), "{secret} in {shown}");
        let found = file.windows(secret.len()).any(|part| part == secret.as_bytes());
        assert!(!found, "{secret} in the ledger");
    }
    assert!(!shown.contains("client-a"));
    file.clear();
}

#[tokio::test(flavor = "multi_thread")]
async fn todays_client_never_turns_a_read_into_a_create() {
    struct Never;
    impl ProviderClient for Never {
        fn send<'a>(
            &'a self,
            _: Outbound,
            _: &'a Target,
            _: &'a AttemptCx,
        ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
            panic!("sent");
        }
    }
    let lab = Lab::new(|_| ());
    let handle = id(&lab.create().await);
    let log: Log = Arc::new(|_| ());
    let again =
        open_with(&lab.config, |parts| parts.client = Arc::new(PostOnly(Arc::new(Never))), log);
    let lab = Lab { served: again.unwrap(), ..lab };
    assert_eq!(lab.with("GET", "alice", &handle).await["status"], 502);
}

#[derive(Default)]
struct Slots(AtomicUsize);
impl SlotStore for Slots {
    fn acquire<'a>(
        &'a self,
        client: &'a str,
    ) -> BoxFuture<'a, Result<Option<SlotTicket>, StoreError>> {
        let answer = match client {
            "client-a" if self.0.load(SeqCst) == 0 => {
                self.0.fetch_add(1, SeqCst);
                Ok(Some(SlotTicket("t".into())))
            }
            "client-a" => Ok(None),
            _ => Err(StoreError::Missing),
        };
        Box::pin(std::future::ready(answer))
    }
    fn release(&self, _: SlotTicket) -> BoxFuture<'_, ()> {
        self.0.fetch_sub(1, SeqCst);
        Box::pin(std::future::ready(()))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_holds_one_slot() {
    let slots = Arc::new(Slots::default());
    let used = slots.clone();
    let lab = Lab::new(|parts| parts.slots = Some(used));
    let handle = id(&lab.create().await);
    assert_eq!(lab.with("GET", "alice", &handle).await["status"], 200);
    assert_eq!(slots.0.load(SeqCst), 0);
    assert_eq!(call(&lab.served, &create("bob", json!({}))).await["status"], 403);
    slots.0.store(1, SeqCst);
    assert_eq!(lab.create().await["status"], 429);
    assert_eq!(lab.rows().len(), 1);
}

/// Fails at one step.
struct Minutes(&'static str, Mutex<Vec<&'static str>>);
impl Minutes {
    fn step(&self, name: &'static str) -> Result<(), StoreError> {
        self.1.lock().unwrap().push(name);
        if self.0 == name { Err(StoreError::Unavailable) } else { Ok(()) }
    }
}
impl MinuteStore for Minutes {
    fn hold<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        let held = MinuteAnswer::Held { receipt: Some(MinuteReceipt("m".into())), windows: vec![] };
        Box::pin(std::future::ready(self.step("hold").map(|()| held)))
    }
    fn commit<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(self.step("commit")))
    }
    fn release<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(self.step("release")))
    }
    fn settle<'a>(
        &'a self,
        _: &'a MinuteReceipt,
        actual: u64,
    ) -> BoxFuture<'a, Result<(), StoreError>> {
        assert!(actual == 15 || actual == 0);
        Box::pin(std::future::ready(self.step(if actual == 0 { "give back" } else { "settle" })))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn minute_limits_come_before_money_and_never_lose_it() {
    for (fails, steps, rows, sends) in [
        ("hold", vec!["hold"], vec![], 0),
        ("commit", vec!["hold", "commit"], vec![(text("0"), None)], 0),
        // Paid. The reply is withheld as in Python, and its record is removed.
        ("settle", vec!["hold", "commit", "settle"], vec![(text(CHARGE), None)], 1),
    ] {
        let minutes = Arc::new(Minutes(fails, Mutex::default()));
        let used = minutes.clone();
        let lab = Lab::new(|parts| parts.minutes = Some(used));
        let reply = lab.create().await;
        assert_eq!(reply["status"], 503);
        assert_eq!(reply["sent"].as_array().unwrap().len(), sends);
        assert_eq!(*minutes.1.lock().unwrap(), steps);
        assert_eq!(lab.rows(), rows);
    }
    let minutes = Arc::new(Minutes("", Mutex::default()));
    let used = minutes.clone();
    let lab = Lab::new(|parts| {
        parts.minutes = Some(used);
        parts.caps.values_mut().for_each(|caps| {
            *caps = caps
                .iter()
                .cloned()
                .map(|c| gw_types::Cap { daily: Some(gw_types::Units(1)), ..c })
                .collect();
        });
    });
    assert_eq!(lab.create().await["status"], 429);
    assert_eq!(*minutes.1.lock().unwrap(), ["hold", "release"]);
}

/// Answers every request with this status, as the provider client reports it.
struct Refuses(u16, bool);
impl StoredClient for Refuses {
    fn send<'a>(
        &'a self,
        _: Verb,
        _: Outbound,
        _: &'a Target,
        cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<ProviderReply, GatewayError>> {
        cx.mark_sent();
        cx.note_reply(&[("x-request-id".into(), "req-9".into())], []);
        if self.1 {
            cx.mark_busy();
        }
        Box::pin(std::future::ready(Err(GatewayError::provider(self.0, "no"))))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_busy_provider_costs_nothing_and_leaves_a_line() {
    for (status, busy) in [(429, true), (429, false), (500, false)] {
        let minutes = Arc::new(Minutes("", Mutex::default()));
        let used = minutes.clone();
        let lab = Lab::new(|parts| {
            parts.minutes = Some(used);
            parts.client = Arc::new(Refuses(status, busy));
        });
        assert_eq!(lab.create().await["status"], 502);
        let lines = lab.lines.lock().unwrap().join("\n");
        let mut steps = vec!["hold", "commit"];
        if busy {
            steps.push("give back");
            assert_eq!(lab.row(), (text("0"), None));
            assert!(lines.contains("too busy. Status 429, its request req-9"), "{lines}");
        } else {
            assert_eq!(lab.row(), (None, text("dispatched")));
            assert!(lines.contains("Reconcile it"), "{lines}");
        }
        assert_eq!(*minutes.1.lock().unwrap(), steps);
    }
}

#[tokio::test]
async fn knows_its_own_requests() {
    let lab = Lab::new(|_| ());
    let duty =
        |body: Json| lab.served.service.duty(&parse_body(body.to_string().as_bytes()).unwrap());
    assert_eq!(duty(json!({"model": "mini", "store": true})), Duty::Serve);
    assert_eq!(duty(json!({"model": "other", "store": null})), Duty::Serve);
    assert_eq!(duty(json!({"model": "mini", "store": false})), Duty::Pass);
    let child = |alias: &str| duty(json!({"model": alias, "previous_response_id": "x"}));
    assert!(matches!(child("mini"), Duty::Refuse(reply) if reply.status == 400));
    assert_eq!(child("other"), Duty::Pass);
}
