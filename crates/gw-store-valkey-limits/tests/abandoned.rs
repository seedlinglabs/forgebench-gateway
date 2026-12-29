//! Callers that leave, replies that are lost, and replies that make no sense.
use gw_store_valkey_limits::*;
use std::{
    collections::BTreeMap,
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::Semaphore, time::timeout};

type Answer = Result<Reply, ScriptError>;
type Server = dyn Fn(&[String]) -> Answer + Send + Sync;

/// Answers with `reply` once `gate` opens. Records the operations and their arguments.
struct Fake {
    calls: Mutex<Vec<Vec<String>>>,
    gate: Semaphore,
    reply: Box<Server>,
}

impl Fake {
    fn new(reply: impl Fn(&[String]) -> Answer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { calls: Mutex::default(), gate: Semaphore::new(0), reply: Box::new(reply) })
    }
    fn operations(&self) -> Vec<String> {
        self.calls.lock().unwrap().iter().map(|args| args[0].clone()).collect()
    }
    fn open(&self) {
        self.gate.add_permits(100);
    }
}

impl Scripts for Fake {
    fn run<'a>(
        &'a self,
        _: &'a Script,
        _: &'a [String],
        args: &'a [String],
    ) -> BoxFuture<'a, Answer> {
        Box::pin(async move {
            self.calls.lock().unwrap().push(args.to_vec());
            self.gate.acquire().await.unwrap().forget();
            (self.reply)(args)
        })
    }
}

fn text(s: &str) -> Reply {
    Reply::Text(s.as_bytes().to_vec())
}

/// A server that grants everything.
fn grant(args: &[String]) -> Answer {
    Ok(match args[0].as_str() {
        "claim" => Reply::List(vec![text("claimed"), text(&args[3])]),
        "hold" | "admit" => Reply::List(vec![Reply::Int(1), Reply::Int(0), text("0"), text("0")]),
        "uncertain" | "complete" => text("settled"),
        "release" if args.len() > 7 && args[2].len() == 64 => text("settled"),
        _ => Reply::Int(1),
    })
}

fn minutes(fake: &Arc<Fake>) -> ValkeyMinutes {
    let bounds = Bounds { rpm: Some(5), tpm: Some(100) };
    let clients = Some(BTreeMap::from([("c".to_owned(), bounds)]));
    ValkeyMinutes::new(fake.clone(), "n", MinuteConfig { clients, ..Default::default() }).unwrap()
}
fn slots(fake: &Arc<Fake>) -> ValkeySlots {
    let clients = Some(BTreeMap::from([("c".to_owned(), 2)]));
    ValkeySlots::new(fake.clone(), "n", SlotConfig { clients, ..Default::default() }).unwrap()
}
fn replay(fake: &Arc<Fake>) -> ValkeyReplay {
    ValkeyReplay::new(fake.clone(), "n", 10, 100).unwrap()
}

/// Start `work`, leave while its command is out, then let the server answer.
async fn leave(fake: &Arc<Fake>, work: impl Future) {
    assert!(timeout(Duration::from_millis(20), work).await.is_err());
    assert_eq!(fake.operations().len(), 1);
    fake.open();
    tokio::time::sleep(Duration::from_millis(50)).await;
}

#[tokio::test]
async fn a_grant_nobody_received_is_returned() {
    let fake = Fake::new(grant);
    leave(&fake, replay(&fake).claim("single", "k", "f")).await;
    assert_eq!(fake.operations(), ["claim", "release"]);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls[0][1..4], calls[1][1..4], "same key, fingerprint and owner");

    let fake = Fake::new(grant);
    leave(&fake, slots(&fake).acquire("c")).await;
    assert_eq!(fake.operations(), ["acquire", "release"]);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls[0][1], calls[1][1], "same ticket");

    let fake = Fake::new(grant);
    leave(&fake, minutes(&fake).hold("c", "m", 5)).await;
    assert_eq!(fake.operations(), ["hold", "release"]);

    let fake = Fake::new(grant);
    leave(&fake, minutes(&fake).admit("c", "m", 5)).await;
    assert_eq!(fake.operations(), ["admit", "rollback"]);
}

#[tokio::test]
async fn a_grant_that_arrived_unread_is_returned() {
    // The reply is already in the channel when the caller goes, without another poll.
    let fake = Fake::new(grant);
    let store = replay(&fake);
    let mut claim = store.claim("single", "k", "f");
    assert!(timeout(Duration::from_millis(20), &mut claim).await.is_err());
    fake.open();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.operations(), ["claim"]);
    drop(claim);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.operations(), ["claim", "release"]);
}

#[tokio::test]
async fn an_end_finishes_without_its_caller() {
    let fake = Fake::new(grant);
    let claim = Claim { key: [1; 64], owner: [2; 32], fingerprint: [3; 32] };
    leave(&fake, replay(&fake).end(claim, ClaimEnd::Uncertain)).await;
    assert_eq!(fake.operations(), ["uncertain"]);
}

#[tokio::test]
async fn nothing_is_undone_or_repeated_after_an_unclear_answer() {
    let odd: [fn(&[String]) -> Answer; 8] = [
        |_| Err(ScriptError::Lost),
        |_| Err(ScriptError::Refused("ERR inconsistent".into())),
        |_| Ok(Reply::Nil),
        |_| Ok(Reply::Int(7)),
        |_| Ok(text("OK")),
        |_| Ok(Reply::List(vec![])),
        |_| Ok(Reply::List(vec![text("claimed"), text("someone else")])),
        // Accepted, although the counters say full.
        |_| Ok(Reply::List(vec![Reply::Int(1), Reply::Int(0), text("5"), text("0")])),
    ];
    for reply in odd {
        for left in [false, true] {
            let fake = Fake::new(reply);
            let (r, s, m) = (replay(&fake), slots(&fake), minutes(&fake));
            if left {
                leave(&fake, r.claim("single", "k", "f")).await;
                assert_eq!(fake.operations(), ["claim"]);
                continue;
            }
            fake.open();
            assert_eq!(r.claim("single", "k", "f").await, Err(StoreError::Unavailable));
            assert_eq!(s.acquire("c").await, Err(StoreError::Unavailable));
            assert_eq!(m.hold("c", "m", 5).await, Err(StoreError::Unavailable));
            assert_eq!(fake.operations(), ["claim", "acquire", "hold"]);
        }
    }
}

#[tokio::test]
async fn no_command_is_sent_for_an_unknown_client_or_a_bad_ticket() {
    let fake = Fake::new(grant);
    assert_eq!(slots(&fake).acquire("x").await, Err(StoreError::Missing));
    assert_eq!(minutes(&fake).hold("x", "m", 5).await, Err(StoreError::Missing));
    assert_eq!(
        slots(&fake).try_release(&SlotTicket("x".into())).await,
        Err(StoreError::Unavailable)
    );
    assert_eq!(
        minutes(&fake).commit(&MinuteReceipt("x".into())).await,
        Err(StoreError::Unavailable)
    );
    assert!(fake.operations().is_empty());
}

#[tokio::test]
async fn an_empty_client_map_denies_everyone_even_with_teams() {
    let fake = Fake::new(grant);
    let store = ValkeyMinutes::new(
        fake.clone(),
        "n",
        MinuteConfig {
            clients: Some(BTreeMap::new()),
            teams: BTreeMap::from([("t".to_owned(), Bounds { rpm: Some(1), tpm: None })]),
            membership: BTreeMap::from([("c".to_owned(), "t".to_owned())]),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(store.hold("c", "m", 0).await, Err(StoreError::Missing));
    assert!(fake.operations().is_empty());
}
