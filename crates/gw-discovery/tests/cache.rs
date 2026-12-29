//! Compares both caches with Python: which requests and replies they accept, and what they do over
//! random schedules in virtual time.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use bytes::Bytes;
use common::{number, python_lines};
use gw_discovery::{
    CACHE_WAIT_ABANDONED, ChatCache, ChatReuse, EmbeddingCache, EmbeddingReuse, Filled, Query,
    Reused,
};
use gw_policy_config::CacheBounds;
use gw_types::{Caller, GatewayError, Proof, ReplyHead};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::time::Instant;

fn caller(client: &str, credential: u8) -> Caller {
    Caller {
        client: Some(client.into()),
        team: None,
        models: Arc::default(),
        operations: None,
        expires_at: None,
        digest: [credential; 32],
    }
}

fn bounds(coalesce: bool) -> CacheBounds {
    CacheBounds { ttl_seconds: 60, max_entries: 256, max_bytes: 8 << 20, coalesce }
}

enum Cache {
    Chat(ChatCache),
    Embedding(EmbeddingCache),
}

enum Reuse {
    Chat(ChatReuse),
    Embedding(EmbeddingReuse),
}

impl Cache {
    fn new(kind: &str, bounds: &CacheBounds) -> Self {
        match kind {
            "chat" => Self::Chat(ChatCache::new(bounds).unwrap()),
            _ => Self::Embedding(EmbeddingCache::new(bounds).unwrap()),
        }
    }

    fn request(
        &self,
        caller: &Caller,
        headers: &[(String, Bytes)],
        query: &str,
        raw: &Bytes,
    ) -> Option<Reuse> {
        let query = Query::parse(Some(query));
        match self {
            Self::Chat(cache) => {
                cache.request(caller, headers, &query, raw, false).map(Reuse::Chat)
            }
            Self::Embedding(cache) => {
                cache.request(caller, headers, &query, raw).map(Reuse::Embedding)
            }
        }
    }
}

fn upstream() -> Bytes {
    json!({"model": "m", "messages": [{"role": "user", "content": "x"}], "temperature": 0})
        .to_string()
        .into()
}

impl Reuse {
    async fn acquire(&self, deadline: Instant) -> Result<Reused, GatewayError> {
        match self {
            Self::Chat(reuse) => reuse.acquire(&upstream(), "m", "enforce", deadline).await,
            Self::Embedding(reuse) => reuse.acquire(deadline).await,
        }
    }

    /// `shown` is the client's body. The provider's differs in the model.
    fn done(&self, headers: Vec<(String, String)>, raw: &str, shown: &str) {
        let head = ReplyHead { status: 200, headers };
        let (raw, body) = (raw.to_owned().into(), shown.to_owned().into());
        let filled = Some(Filled { head: &head, raw: &raw, body: &body });
        match self {
            Self::Chat(reuse) => reuse.done(filled),
            Self::Embedding(reuse) => reuse.done(filled, "upstream"),
        }
    }
}

fn soon() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn chat_reply(text: &str) -> String {
    json!({
        "id": "chatcmpl-1", "object": "chat.completion", "created": 1700000000, "model": "alias",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text, "refusal": null, "annotations": []},
            "logprobs": null, "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 12,
            "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 0, "audio_tokens": 0},
        },
        "service_tier": "default", "system_fingerprint": "fp",
    })
    .to_string()
}

fn embedding_reply(rows: usize, row: Value, model: &str) -> String {
    let data: Vec<Value> =
        (0..rows).map(|i| json!({"object": "embedding", "index": i, "embedding": row})).collect();
    json!({
        "object": "list", "data": data, "model": model,
        "usage": {"prompt_tokens": 5, "total_tokens": 5},
    })
    .to_string()
}

async fn check_rules(case: &Value, seen: &mut BTreeMap<String, u32>) {
    let text = |name: &str| case[name].as_str().unwrap();
    let pairs = |name: &str| -> Vec<(String, String)> {
        serde_json::from_value(case[name].clone()).unwrap()
    };
    let bounds = bounds(case["coalesce"].as_bool().unwrap());
    let latin = |v: String| Bytes::from(v.chars().map(|c| c as u8).collect::<Vec<u8>>());
    let mut headers: Vec<(String, Bytes)> =
        pairs("headers").into_iter().map(|(name, value)| (name, latin(value))).collect();
    // The credential never counts.
    headers.push(("Authorization".into(), Bytes::from_static(b"Bearer k")));
    let raw = Bytes::from(text("raw").to_owned());
    let who = caller("c", 1);
    let cache = Cache::new(text("kind"), &bounds);
    let mode = text("mode");

    let request = cache.request(&who, &headers, text("query"), &raw);
    assert_eq!(request.is_some(), mode != "bypass", "{case}");
    *seen.entry(format!("{} {mode}", text("kind"))).or_default() += 1;
    let Some(request) = request else { return };

    // Store the reply, then read it back with plain headers.
    assert_eq!(request.acquire(soon()).await.unwrap(), Reused::Miss);
    let provider = if text("kind") == "chat" {
        text("reply").to_owned()
    } else {
        let model = if case["verified"] == true { "upstream" } else { "another" };
        embedding_reply(1, json!([1]), model)
    };
    request.done(pairs("reply_headers"), &provider, text("shown"));
    let again = cache.request(&who, &[], "", &raw).unwrap();
    let got = again.acquire(soon()).await.unwrap();
    match case["stored"].as_str() {
        None => assert_eq!(got, Reused::Miss, "{case}"),
        Some(stored) => {
            *seen.entry(format!("{} stored", text("kind"))).or_default() += 1;
            let Reused::Hit { body, delivered } = got else { panic!("not stored: {case}") };
            let mut body = std::str::from_utf8(&body).unwrap().to_owned();
            if text("kind") == "chat" {
                let tail = body.split_off(body.rfind(",\"id\":\"chatcmpl-local-").unwrap());
                let tail: Value = serde_json::from_str(&format!("{{{}", &tail[1..])).unwrap();
                assert_eq!(tail["id"].as_str().unwrap().len(), "chatcmpl-local-".len() + 32);
                assert!(tail["created"].as_u64().unwrap() > 1_700_000_000);
                body.push('}');
            }
            assert_eq!(body, stored);
            let tokens = case["tokens"].as_u64().unwrap();
            let free = text("kind") == "embedding" && !bounds.coalesce;
            assert_eq!(delivered, if free { 0 } else { tokens }, "{case}");
            // A refresh doesn't read it.
            let request = cache.request(&who, &headers, text("query"), &raw).unwrap();
            let hit = request.acquire(soon()).await.unwrap() != Reused::Miss;
            assert_eq!(hit, mode == "use", "{case}");
        }
    }
}

#[tokio::test]
#[ignore = "needs the Python gateway"]
async fn rules_match_python() {
    let (count, seed) = (number("GW_CASES", 300) * 20, number("GW_SEED", 1));
    let mut cases = Vec::new();
    python_lines("oracle_cache.py", &["rules", &count.to_string(), &seed.to_string()], |row| {
        cases.push(row);
    });
    let mut seen = BTreeMap::new();
    for case in &cases {
        check_rules(case, &mut seen).await;
    }
    println!("{} cases: {seen:?}", cases.len());
}

type Log = Arc<Mutex<Vec<Value>>>;

struct Live {
    task: tokio::task::JoinHandle<()>,
    end: Option<oneshot::Sender<Option<String>>>,
}

fn start(cache: &Cache, event: &Value, began: Instant, log: &Log) -> Live {
    let chat = matches!(cache, Cache::Chat(_));
    let at = |i: usize| event[i].as_u64().unwrap();
    let (id, content) = (at(2), format!("body-{}", at(3)));
    let raw: Bytes = if chat {
        json!({"model": "alias", "messages": [{"role": "user", "content": content}],
               "temperature": 0})
    } else {
        json!({"model": "alias", "input": content})
    }
    .to_string()
    .into();
    let refresh = [("cache-control".to_owned(), Bytes::from_static(b"no-cache"))];
    let headers = if event[6] == "refresh" { &refresh[..] } else { &[] };
    let who = caller(&format!("client-{}", at(4)), at(5) as u8);
    let request = cache.request(&who, headers, "", &raw).unwrap();
    let deadline = Instant::now() + Duration::from_millis(at(7));
    let (end, ended) = oneshot::channel::<Option<String>>();
    let log = log.clone();
    let task = tokio::spawn(async move {
        let result = request.acquire(deadline).await;
        let now = began.elapsed().as_millis() as u64;
        let mut row = vec![json!(id), json!(now)];
        match &result {
            Ok(Reused::Hit { body, delivered }) => {
                let body: Value = serde_json::from_slice(body).unwrap();
                let shown = if chat {
                    body["choices"][0]["message"]["content"].clone()
                } else {
                    let vector = body["data"][0]["embedding"].as_array().unwrap();
                    json!(format!("{}/{}", vector[0], vector.len()))
                };
                row.extend([json!("hit"), shown, json!(delivered)]);
            }
            Ok(Reused::Miss) => row.push(json!("miss")),
            other => panic!("{other:?}"),
        }
        log.lock().unwrap().push(Value::Array(row));
        if result.unwrap() != Reused::Miss {
            return;
        }
        // Dropping the request is all that happens after a failure.
        let Ok(Some(text)) = ended.await else { return };
        if chat {
            let reply = chat_reply(&text);
            request.done(Vec::new(), &reply, &reply);
        } else {
            let (value, length) = text.split_once('/').unwrap_or(("0", "0"));
            let row = vec![value.parse::<u64>().unwrap(); length.parse().unwrap()];
            let reply = |model| embedding_reply(1, json!(row), model);
            request.done(Vec::new(), &reply("upstream"), &reply("alias"));
        }
    });
    Live { task, end: Some(end) }
}

async fn check_schedule(case: &Value) {
    let limit = |name: &str| case["bounds"][name].as_u64().unwrap();
    let bounds = CacheBounds {
        ttl_seconds: limit("ttl_seconds") as u32,
        max_entries: limit("max_entries"),
        max_bytes: limit("max_bytes"),
        coalesce: case["bounds"]["coalesce"].as_bool().unwrap(),
    };
    let cache = Cache::new(case["kind"].as_str().unwrap(), &bounds);
    let (began, log) = (Instant::now(), Log::default());
    let mut live: Vec<Live> = Vec::new();
    for event in case["events"].as_array().unwrap() {
        let at = Duration::from_millis(event[1].as_u64().unwrap());
        tokio::time::sleep_until(began + at).await;
        let id = event[2].as_u64().unwrap() as usize;
        match event[0].as_str().unwrap() {
            "start" => live.push(start(&cache, event, began, &log)),
            "cancel" => live[id].task.abort(),
            _ => {
                if let Some(end) = live[id].end.take() {
                    let _ = end.send(event[3].as_str().map(str::to_owned));
                }
            }
        }
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }
    tokio::time::sleep_until(began + Duration::from_millis(case["end"].as_u64().unwrap())).await;
    live.iter().for_each(|request| request.task.abort());
    // Waits that end in the same millisecond have no fixed order.
    let sorted = |rows: &[Value]| {
        let mut rows = rows.to_vec();
        rows.sort_by_key(|row| (row[1].as_u64(), row[0].as_u64()));
        rows
    };
    let (ours, theirs) = (sorted(&log.lock().unwrap()), sorted(case["log"].as_array().unwrap()));
    let first = ours.iter().zip(&theirs).find(|(ours, theirs)| ours != theirs);
    assert!(ours == theirs, "first difference {first:?}\nevents {}", case["events"]);
}

#[tokio::test(start_paused = true)]
#[ignore = "needs the Python gateway"]
async fn schedules_match_python() {
    let (count, seed) = (number("GW_CASES", 300) * 4, number("GW_SEED", 1));
    let mut cases = Vec::new();
    python_lines("oracle_cache.py", &["schedules", &count.to_string(), &seed.to_string()], |row| {
        cases.push(row);
    });
    let (mut events, mut hits, mut misses) = (0, 0, 0);
    for case in &cases {
        check_schedule(case).await;
        events += case["events"].as_array().unwrap().len();
        for row in case["log"].as_array().unwrap() {
            if row[2] == "hit" { hits += 1 } else { misses += 1 }
        }
    }
    println!("{} schedules, {events} events, {hits} hits, {misses} misses", cases.len());
}

fn plain_chat() -> Bytes {
    json!({"model": "alias", "messages": [{"role": "user", "content": "x"}], "temperature": 0})
        .to_string()
        .into()
}

#[tokio::test]
async fn nobody_sees_an_entry_of_another_key_client_or_app() {
    for coalesce in [false, true] {
        let cache = ChatCache::new(&bounds(coalesce)).unwrap();
        let other = cache.for_another_app().unwrap();
        let raw = plain_chat();
        let ask = |cache: &ChatCache, who: &Caller, contract: &'static str, model: &'static str| {
            let request = cache.request(who, &[], &Query::default(), &raw, false).unwrap();
            async move {
                let got = request.acquire(&upstream(), model, contract, soon()).await.unwrap();
                (request, got)
            }
        };
        let owner = caller("a", 1);
        let (request, got) = ask(&cache, &owner, "enforce", "m").await;
        assert_eq!(got, Reused::Miss);
        let head = ReplyHead { status: 200, headers: Vec::new() };
        let reply = Bytes::from(chat_reply("secret"));
        request.done(Some(Filled { head: &head, raw: &reply, body: &reply }));

        let got = ask(&cache, &owner, "enforce", "m").await.1;
        assert!(!format!("{got:?} {request:?} {cache:?}").contains("secret"));
        assert_eq!(got.proof(), Some(Proof::LocalReplay { delivered: 12 }));
        for (cache, who, contract, model) in [
            (&cache, caller("a", 2), "enforce", "m"),
            (&cache, caller("b", 1), "enforce", "m"),
            (&other, caller("a", 1), "enforce", "m"),
            (&cache, caller("a", 1), "observe", "m"),
            (&cache, caller("a", 1), "enforce", "m2"),
        ] {
            assert_eq!(ask(cache, &who, contract, model).await.1, Reused::Miss);
        }
        let shared = Caller { client: None, ..caller("", 0) };
        assert!(cache.request(&shared, &[], &Query::default(), &raw, false).is_none());
        assert!(cache.request(&owner, &[], &Query::default(), &raw, true).is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn waiting_past_the_deadline_is_a_504_that_spends_nothing() {
    let cache = ChatCache::new(&bounds(true)).unwrap();
    let raw = plain_chat();
    let request = || cache.request(&caller("a", 1), &[], &Query::default(), &raw, false).unwrap();
    let (first, second) = (request(), request());
    assert_eq!(first.acquire(&upstream(), "m", "enforce", soon()).await.unwrap(), Reused::Miss);
    let error = second.acquire(&upstream(), "m", "enforce", Instant::now()).await.unwrap_err();
    assert_eq!((error.status, error.proof), (Some(504), CACHE_WAIT_ABANDONED));
    assert_eq!(error.message, "Chat cache wait exceeded the request timeout");
    // A request the provider would see in another form has no cache headers.
    let streamed = Bytes::from_static(b"{\"stream\":true}");
    let got = request().acquire(&streamed, "m", "enforce", soon()).await.unwrap();
    assert_eq!(got, Reused::Bypass);
}

/// Real threads. Every reply names its own key, so a mix-up would show.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn threads_never_mix_or_hang() {
    let small = CacheBounds { ttl_seconds: 60, max_entries: 7, max_bytes: 4000, coalesce: true };
    let cache = Arc::new(ChatCache::new(&small).unwrap());
    let tasks: Vec<_> = (0..4000u32)
        .map(|n| {
            let cache = cache.clone();
            tokio::spawn(async move {
                let client = format!("c{}", n % 11);
                let request = cache
                    .request(&caller(&client, 1), &[], &Query::default(), &plain_chat(), false)
                    .unwrap();
                let up = upstream();
                let acquire = request.acquire(&up, "m", "enforce", soon());
                let got = if n % 5 == 0 {
                    // Cancelled while it waits.
                    let limit = Duration::from_micros(u64::from(n % 300));
                    let Ok(got) = tokio::time::timeout(limit, acquire).await else { return 0 };
                    got
                } else {
                    acquire.await
                };
                match got.unwrap() {
                    Reused::Hit { body, .. } => {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(body["choices"][0]["message"]["content"], *client);
                        1
                    }
                    _ => {
                        tokio::time::sleep(Duration::from_micros(u64::from(n % 700))).await;
                        if n % 7 != 0 {
                            let head = ReplyHead { status: 200, headers: Vec::new() };
                            let reply = Bytes::from(chat_reply(&client));
                            request.done(Some(Filled { head: &head, raw: &reply, body: &reply }));
                        }
                        0
                    }
                }
            })
        })
        .collect();
    let mut hits = 0;
    for task in tasks {
        let limit = Duration::from_secs(20);
        hits += tokio::time::timeout(limit, task).await.expect("no hang").unwrap();
    }
    assert!(hits > 0);
    // Every fill ended, so the next request may start one.
    let request =
        cache.request(&caller("new", 1), &[], &Query::default(), &plain_chat(), false).unwrap();
    let got = request.acquire(&upstream(), "m", "enforce", soon()).await.unwrap();
    assert_eq!(got, Reused::Miss);
}
