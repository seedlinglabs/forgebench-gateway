//! An answer other than "fresh" admits nothing: not a repeated attempt, not a full minute.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use gw_attempts::*;
use gw_store_local::RateHeaders;
use gw_types::*;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use support::ledger::caps;
use support::{Hooks, Provider};

type Calls = Arc<Mutex<Vec<&'static str>>>;

/// A ledger and a minute store that give one fixed answer and note what was asked.
struct Fixed {
    fresh: bool,
    room: bool,
    calls: Calls,
}

impl Fixed {
    fn note(&self, call: &'static str) {
        self.calls.lock().unwrap().push(call);
    }
    fn minute(&self, call: &'static str) -> BoxFuture<'_, Result<MinuteAnswer, StoreError>> {
        self.note(call);
        let bounds = Bounds { rpm: Some(5), tpm: None };
        let windows = vec![Window { bounds, requests: 5, tokens: 0 }];
        let answer = if self.room {
            MinuteAnswer::Held { receipt: Some(MinuteReceipt("m".into())), windows }
        } else {
            MinuteAnswer::Refused { retry_after: Some(7), windows }
        };
        Box::pin(std::future::ready(Ok(answer)))
    }
    fn done(&self, call: &'static str) -> BoxFuture<'_, Result<(), StoreError>> {
        self.note(call);
        Box::pin(std::future::ready(Ok(())))
    }
}

impl BudgetStore for Fixed {
    fn new_attempt(&self) -> AttemptId {
        AttemptId("an attempt".into())
    }
    fn reserve<'a>(&'a self, _: &'a Hold) -> BoxFuture<'a, Result<bool, StoreError>> {
        self.note("reserve");
        Box::pin(std::future::ready(Ok(self.fresh)))
    }
    fn settle<'a>(&'a self, _: &'a Hold, _: Units) -> BoxFuture<'a, Result<(), StoreError>> {
        self.done("settle")
    }
    fn note_request<'a>(&'a self, _: &'a Hold, _: &'a str, _: &'a str) -> BoxFuture<'a, ()> {
        Box::pin(std::future::ready(()))
    }
    fn balances<'a>(
        &'a self,
        _: &'a [Cap],
    ) -> BoxFuture<'a, Result<Vec<(&'static str, Balance)>, StoreError>> {
        Box::pin(std::future::ready(Ok(Vec::new())))
    }
    fn close(&self, _: Duration) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
}

impl MinuteStore for Fixed {
    fn hold<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        self.minute("minute")
    }
    fn commit<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.done("commit")
    }
    fn release<'a>(&'a self, _: &'a MinuteReceipt) -> BoxFuture<'a, Result<(), StoreError>> {
        self.done("release")
    }
    fn settle<'a>(&'a self, _: &'a MinuteReceipt, _: u64) -> BoxFuture<'a, Result<(), StoreError>> {
        self.done("minute settle")
    }
    fn charge<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: u64,
    ) -> BoxFuture<'a, Result<MinuteAnswer, StoreError>> {
        self.minute("charge")
    }
}

/// The status of a refusal, if any, and what the stores were asked before the hold ended.
async fn admit(fresh: bool, room: bool, priced: bool) -> (Option<u16>, Vec<&'static str>) {
    let calls = Calls::default();
    let store = Arc::new(Fixed { fresh, room, calls: calls.clone() });
    let mut parts = support::parts(&Provider::new(Vec::new(), Hooks::default()));
    parts.minutes = Some(store.clone());
    parts.budget = priced.then(|| Budget {
        store,
        buffered: None,
        caps: [("a".to_owned(), caps("a", 1000))].into(),
        price: support::prices(&[("openai", "gpt-4o-mini")]),
        unsettled: Unsettled::default(),
        early_notes: false,
    });
    let attempts = Attempts::new(support::settings(), parts);
    let call = Call {
        op: Operation::Chat,
        alias: "m".into(),
        family: Family("openai"),
        upstream_model: "gpt-4o-mini".into(),
        stream: false,
        prompt_tokens: 5,
        completion_tokens: 5,
        bound: PromptBound::default(),
        requested_output: None,
        full_input: None,
        units: None,
    };
    let caller = support::caller("a");
    let mut rates = RateHeaders::default();
    let held = attempts.admitter().admit(&caller, &call, &mut rates).await;
    let asked = calls.lock().unwrap().clone();
    (held.err().map(|error| error.http_status()), asked)
}

#[tokio::test]
async fn only_a_fresh_hold_in_a_minute_with_room_admits() {
    let all = vec!["minute", "reserve", "commit"];
    assert_eq!(admit(true, true, true).await, (None, all));
    // Somebody else may have sent this attempt. The hold isn't ours to use or to give back.
    let repeated = vec!["minute", "reserve", "release"];
    assert_eq!(admit(false, true, true).await, (Some(409), repeated));
    // A full minute holds no money.
    assert_eq!(admit(true, false, true).await, (Some(429), vec!["minute"]));
    assert_eq!(admit(true, true, false).await, (None, vec!["charge"]));
    assert_eq!(admit(true, false, false).await, (Some(429), vec!["charge"]));
}
