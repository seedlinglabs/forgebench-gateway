//! `BudgetStore` over a tiny fake primary. The scripts themselves are tested elsewhere.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gw_store_valkey_money::{Lost, MAX, Options, Reply, Transport, ValkeyBudgets};
use gw_types::{Balance, BoxFuture, BudgetStore, Cap, Hold, Shortage, StoreError, Units};

#[derive(Default)]
struct Fake {
    replies: Mutex<Vec<Result<Reply, Lost>>>,
    sent: Mutex<Vec<String>>,
}

impl Transport for Fake {
    fn send<'a>(&'a self, payload: &'a [u8], _: usize) -> BoxFuture<'a, Result<Reply, Lost>> {
        self.sent.lock().unwrap().push(String::from_utf8_lossy(payload).into_owned());
        let reply = self.replies.lock().unwrap().remove(0);
        Box::pin(async move { reply })
    }
}

impl Fake {
    fn next(&self, reply: &str) {
        self.replies.lock().unwrap().push(Ok(Reply::Text(reply.into())));
    }
}

fn caps(client: &str) -> Arc<[Cap]> {
    let cap = |scope: String, daily, monthly| Cap { scope, daily, monthly };
    [
        cap(format!("client:{client}"), Some(Units(5)), None),
        cap("team:t".into(), Some(Units(7)), Some(Units(9))),
        cap("client:none".into(), None, None),
    ]
    .into()
}

fn store() -> (Arc<Fake>, ValkeyBudgets) {
    let fake = Arc::new(Fake::default());
    let options = Options { clock: Arc::new(|| 1_778_760_000.0), ..Options::default() };
    (fake.clone(), ValkeyBudgets::new(fake, "test", options))
}

#[tokio::test]
async fn every_answer_is_certain_or_unavailable() {
    let (fake, store) = store();
    let hold = Hold { attempt: store.new_attempt(), estimate: Units(3), caps: caps("a") };
    assert!(
        hold.attempt.0.starts_with("2026-05:14:") && hold.attempt.0.len() == 43,
        "{}",
        hold.attempt.0
    );
    for (reply, expected) in [
        ("fresh", Ok(true)),
        ("replay", Ok(false)),
        ("exceeded", Err(StoreError::Exceeded(Shortage::Spent))),
        ("busy", Err(StoreError::Exceeded(Shortage::Busy { own: false }))),
        ("busy:own", Err(StoreError::Exceeded(Shortage::Busy { own: true }))),
        ("large:5", Err(StoreError::Exceeded(Shortage::TooLarge { budget: Units(5) }))),
        ("large:x", Err(StoreError::Unavailable)),
        ("day:1778803200", Err(StoreError::WrongDay(1_778_803_200))),
        ("day:", Err(StoreError::Unavailable)),
        ("day:-1", Err(StoreError::Unavailable)),
        ("conflict", Err(StoreError::Conflict)),
        ("unavailable", Err(StoreError::Unavailable)),
        ("settled", Err(StoreError::Unavailable)),
        ("", Err(StoreError::Unavailable)),
    ] {
        fake.next(reply);
        assert_eq!(store.reserve(&hold).await, expected, "{reply}");
    }
    for (reply, expected) in [
        ("settled", Ok(())),
        ("missing", Err(StoreError::Missing)),
        ("overflow", Err(StoreError::Overflow)),
        ("fresh", Err(StoreError::Unavailable)),
    ] {
        fake.next(reply);
        assert_eq!(store.settle(&hold, Units(2)).await, expected, "{reply}");
    }
    for reply in
        [Err(Lost), Ok(Reply::Nil), Ok(Reply::Int(1)), Ok(Reply::Error(b"LOADING".to_vec()))]
    {
        fake.replies.lock().unwrap().push(reply);
        assert_eq!(store.reserve(&hold).await, Err(StoreError::Unavailable));
    }
    let sent = fake.sent.lock().unwrap().len();
    assert_eq!(sent, 22); // One command per call, with no retry.
    // The store's clock names the next ID, not this gateway's.
    for (now, label) in [
        (1_778_803_199, "2026-05:14:"),
        (1_778_803_200, "2026-05:15:"),
        (1_780_272_000, "2026-06:01:"),
    ] {
        assert!(store.new_attempt_at(now).0.starts_with(label));
    }
}

#[tokio::test]
async fn bad_amounts_and_caps_send_nothing() {
    let (fake, store) = store();
    let hold =
        |estimate, caps| Hold { attempt: store.new_attempt(), estimate: Units(estimate), caps };
    let large = u128::from(MAX) + 1;
    assert_eq!(store.reserve(&hold(large, caps("a"))).await, Err(StoreError::Overflow));
    assert_eq!(
        store.settle(&hold(1, caps("a")), Units(u128::MAX)).await,
        Err(StoreError::Overflow)
    );
    let twice: Vec<Cap> = [caps("a"), caps("a")].iter().flat_map(|caps| caps.to_vec()).collect();
    let huge = Cap { scope: "x".into(), daily: Some(Units(u128::MAX)), monthly: None };
    let blank = Cap { scope: " ".into(), daily: Some(Units(1)), monthly: None };
    for bad in [vec![], twice, vec![huge], vec![blank]] {
        assert!(store.prepare(&bad).is_err());
        assert_eq!(store.reserve(&hold(1, bad.into())).await, Err(StoreError::Unavailable));
    }
    store.note_request(&hold(1, caps("a")), "openai", "req_bad").await;
    assert!(store.leave_pending(&hold(1, caps("a"))).await.is_ok());
    assert!(fake.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn balances_name_their_period() {
    let (fake, store) = store();
    let totals = [1, 2, 3, 4, 10, 0].map(Reply::Int).to_vec();
    fake.replies.lock().unwrap().push(Ok(Reply::List(totals)));
    let balance = |cap, committed, pending, remaining| Balance {
        cap: Units(cap),
        committed: Units(committed),
        pending: Units(pending),
        remaining,
    };
    let expected = [
        ("daily", balance(5, 1, 2, 2)),
        ("daily", balance(7, 3, 4, 0)),
        ("monthly", balance(9, 10, 0, -1)),
    ];
    assert_eq!(store.balances(&caps("a")).await.unwrap(), expected);
    for bad in [vec![1, 2], vec![-1, 0, 0, 0, 0, 0], vec![0, 6, 0, 0, 0, 0]] {
        fake.replies
            .lock()
            .unwrap()
            .push(Ok(Reply::List(bad.into_iter().map(Reply::Int).collect())));
        assert_eq!(store.balances(&caps("a")).await, Err(StoreError::Unavailable));
    }
}

#[tokio::test]
async fn closing_without_allowances_is_immediate() {
    let (_, store) = store();
    store.prepare(&caps("a")).unwrap();
    tokio::time::timeout(
        Duration::from_millis(100),
        store.buffered().close(Duration::from_secs(5)),
    )
    .await
    .unwrap();
}

/// Agrees to everything, and notes each operation.
#[derive(Default)]
struct Agreeable(Mutex<Vec<&'static str>>);

impl Transport for Agreeable {
    fn send<'a>(&'a self, payload: &'a [u8], _: usize) -> BoxFuture<'a, Result<Reply, Lost>> {
        let text = String::from_utf8_lossy(payload);
        let op = ["reserve", "settle", "snapshots", "correlate", "watch"]
            .into_iter()
            .find(|op| text.contains(op));
        let op = op.unwrap_or("split");
        self.0.lock().unwrap().push(op);
        let reply = match op {
            "reserve" => Reply::Text(b"fresh".to_vec()),
            "correlate" => Reply::Text(b"pending".to_vec()),
            "snapshots" => Reply::List(vec![Reply::Int(0); 2]),
            _ => Reply::Text(b"settled".to_vec()),
        };
        Box::pin(async move { Ok(reply) })
    }
}

#[tokio::test(start_paused = true)]
async fn only_the_buffered_view_uses_allowances() {
    let primary = Arc::new(Agreeable::default());
    let options =
        Options { allowances: true, clock: Arc::new(|| 1_778_760_000.0), ..Options::default() };
    let exact = ValkeyBudgets::new(primary.clone(), "test", options);
    let buffered = exact.buffered();
    let caps: Arc<[Cap]> =
        [Cap { scope: "client:a".into(), daily: Some(Units(1_000_000)), monthly: None }].into();
    let hold = || Hold { attempt: exact.new_attempt(), estimate: Units(10), caps: caps.clone() };
    let take = || std::mem::take(&mut *primary.0.lock().unwrap());
    for _ in 0..4 {
        let first = hold();
        assert_eq!(buffered.reserve(&first).await, Ok(true));
        buffered.settle(&first, Units(10)).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(10)).await;
    take();
    let (known, unknown, noted, streamed) = (hold(), hold(), hold(), hold());
    for hold in [&known, &unknown, &noted] {
        assert_eq!(buffered.reserve(hold).await, Ok(true));
    }
    buffered.settle(&known, Units(4)).await.unwrap();
    assert!(take().is_empty());
    exact.reserve(&streamed).await.unwrap();
    exact.settle(&streamed, Units(4)).await.unwrap();
    assert_eq!(take(), ["reserve", "settle"]);
    buffered.leave_pending(&unknown).await.unwrap();
    buffered.note_request(&noted, "openai", &format!("req_{}", "a".repeat(32))).await;
    assert_eq!(take(), ["split", "watch", "correlate"]);
    exact.close(Duration::from_secs(5)).await;
    assert!(take().is_empty()); // The split was the settlement.
}
