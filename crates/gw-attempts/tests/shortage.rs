//! What a client hears if its budget has no room, and what makes a hold count as spent.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_store_local::RateHeaders;
use gw_types::*;
use std::sync::Arc;
use support::ledger::{Model, caps};
use support::{Hooks, Provider};

fn call(output: u64) -> Call {
    Call {
        op: Operation::Chat,
        alias: "m".into(),
        family: Family("openai"),
        upstream_model: "gpt-4o-mini".into(),
        stream: false,
        prompt_tokens: 5,
        completion_tokens: output,
        bound: PromptBound::default(),
        requested_output: Some(output),
        full_input: None,
        units: None,
    }
}

fn gateway(ledger: &Model, daily: u64) -> Attempts {
    let mut parts = support::parts(&Provider::new(Vec::new(), Hooks::default()));
    parts.budget = Some(Budget {
        store: Arc::new(ledger.clone()),
        buffered: None,
        caps: [("a".to_owned(), caps("a", daily))].into(),
        price: support::prices(&[("openai", "gpt-4o-mini")]),
        unsettled: Unsettled::default(),
        early_notes: false,
    });
    Attempts::new(support::settings(), parts)
}

async fn ask(attempts: &Attempts, output: u64) -> Result<Held, Rendered> {
    let caller = support::caller("a");
    let held = attempts.admitter().admit(&caller, &call(output), &mut RateHeaders::default()).await;
    held.map_err(|error| render(&error, Dialect::OpenAi))
}

fn told(refused: Result<Held, Rendered>) -> (String, Option<String>, Option<String>) {
    let refused = refused.unwrap_err();
    assert_eq!(refused.status, 429);
    let header = |name| {
        let mut all = refused.headers.iter().filter(|(n, _)| *n == name);
        all.next().map(|(_, value)| value.clone())
    };
    let body: serde_json::Value = serde_json::from_slice(&refused.body).unwrap();
    let text = format!("{}: {}", body["error"]["code"].as_str().unwrap(), body["error"]["message"]);
    (text, header("retry-after"), header("x-should-retry"))
}

fn busy(refused: Result<Held, Rendered>) {
    let (text, wait, retry) = told(refused);
    assert!(text.starts_with("budget_busy: \"Budget is in use by"), "{text}");
    assert!((5..=10).contains(&wait.unwrap().parse::<u64>().unwrap()));
    assert_eq!(retry, None);
}

fn spent(refused: Result<Held, Rendered>) {
    let (text, wait, retry) = told(refused);
    assert_eq!(text, "insufficient_quota: \"Gateway budget exceeded\"");
    assert_eq!((wait, retry.as_deref()), (None, Some("false")));
}

/// What one request holds, and a gateway with room for one and a half.
async fn one_and_a_half() -> (Model, Attempts, u128) {
    let probe = Model::new(1_800_000_000, Hooks::default());
    let held = ask(&gateway(&probe, 1_000_000_000), 100).await.unwrap();
    let estimate = probe.rows()[0].0;
    drop(held);
    let ledger = Model::new(1_800_000_000, Hooks::default());
    let attempts = gateway(&ledger, u64::try_from(estimate * 3 / 2).unwrap());
    (ledger, attempts, estimate)
}

fn outcome(proof: Proof) -> Outcome {
    Outcome { state: State::Failed, status: None, proof }
}

#[tokio::test]
async fn a_running_request_is_worth_waiting_for() {
    let (_, attempts, _) = one_and_a_half().await;
    let first = ask(&attempts, 100).await.unwrap();
    busy(ask(&attempts, 100).await);
    first.finish(outcome(Proof::Unsent)).await.unwrap();
    drop(ask(&attempts, 100).await.unwrap());
}

#[tokio::test]
async fn an_unknown_cost_is_not() {
    let (ledger, attempts, estimate) = one_and_a_half().await;
    let mut first = ask(&attempts, 100).await.unwrap();
    let cx = Arc::new(AttemptCx::new(tokio::time::Instant::now()));
    cx.mark_sent();
    first.attach(cx);
    busy(ask(&attempts, 100).await);
    let settled = first.finish(outcome(Proof::Unknown)).await.unwrap();
    assert_eq!(settled.charged, None);
    assert_eq!(ledger.rows(), [(estimate, None)]);
    spent(ask(&attempts, 100).await);
}

#[tokio::test]
async fn a_request_larger_than_the_budget_learns_both_amounts() {
    let (_, attempts, estimate) = one_and_a_half().await;
    let _first = ask(&attempts, 100).await.unwrap();
    let (text, wait, retry) = told(ask(&attempts, 100_000).await);
    let budget = estimate * 3 / 2;
    assert!(text.starts_with("insufficient_quota: \"This request may cost up to "), "{text}");
    let rest = format!("more than the whole budget of {budget} units. Lower max_tokens or raise");
    assert!(text.contains(&rest), "{text}");
    assert_eq!((wait, retry.as_deref()), (None, Some("false")));
}

#[tokio::test]
async fn a_new_day_has_room_again() {
    let (ledger, attempts, _) = one_and_a_half().await;
    let first = ask(&attempts, 100).await.unwrap();
    busy(ask(&attempts, 100).await);
    ledger.base.fetch_add(support::ledger::DAY, std::sync::atomic::Ordering::SeqCst);
    drop(ask(&attempts, 100).await.unwrap());
    drop(first);
}
