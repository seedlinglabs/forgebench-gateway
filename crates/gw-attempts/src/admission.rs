//! Minutes, then the budget, then the minute charge. And the one object that holds all three.

use crate::late;
use crate::proof::{outcome_of_abandoned, settled_outcome, turned_away};
use crate::tasks::{Log, Tasks};
use gw_store_local::{RateHeaders, actual_tokens, rate_tokens};
use gw_types::{
    Admission, AttemptCx, BoxFuture, BudgetStore, Call, Caller, Cap, Charge, ErrorKind,
    GatewayError, Hold, MinuteAnswer, MinuteReceipt, MinuteStore, Operation, Outcome, Price, Proof,
    Receipt, Reservation, Searched, Settlement, State, StoreError, TokenUsage, UnitKind, Units,
    Waits,
};
use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::time::Duration;

/// Longest wait for the early note of a stream's request ID. A slow store must not delay the
/// client's first byte. The note is repeated at settlement if it is missing.
const NOTE_LIMIT: Duration = Duration::from_millis(100);

/// **The policy for a store that doesn't settle after the provider has answered.**
///
/// The hold stays whole in both cases, so no limit can be passed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Unsettled {
    /// The approved rule. The client gets its reply, without a cost header, and the settlement
    /// goes on in the background. See `late.rs`.
    #[default]
    DeliverAndRetry,
    /// The rule before 28 December: 503 instead of the reply, or a cut stream.
    Withhold,
}

/// The money side of admission.
#[derive(Clone)]
pub struct Budget {
    /// The exact store.
    pub store: Arc<dyn BudgetStore>,
    /// Another view of the same ledger for buffered text and embeddings, for
    /// `ValkeyBudgets::buffered`. A hold is settled in the view that reserved it.
    pub buffered: Option<Arc<dyn BudgetStore>>,
    /// Caps by client ID. A client without an entry is refused.
    pub caps: HashMap<String, Arc<[Cap]>>,
    /// Prices of the policy.
    pub price: Arc<dyn Price>,
    /// What happens if a settlement fails.
    pub unsettled: Unsettled,
    /// Save the provider's request ID before a stream starts (`valkey_stream_request_ids`).
    pub early_notes: bool,
}

/// How many holds were made and how each ended. The four ways to end add up to `held`.
#[derive(Default, Debug)]
pub struct Counters {
    held: AtomicU64,
    exact: AtomicU64,
    pending: AtomicU64,
    failed: AtomicU64,
    late: AtomicU64,
    abandoned: AtomicU64,
    estimated: AtomicU64,
    unseen: AtomicU64,
    unseen_tokens: AtomicU64,
}

/// One reading of the [`Counters`].
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Counts {
    /// Admitted sends.
    pub held: u64,
    /// Settled with a known amount, zero included. All sends count here if there is no budget.
    pub exact: u64,
    /// Left pending, because the usage is unknown.
    pub pending: u64,
    /// The store refused the end. Pending until reconciled.
    pub failed: u64,
    /// Still settling when the reply went out. The background settlement isn't counted again.
    pub late: u64,
    /// Of `held`: ended by a disconnect, a panic or a shutdown, not by the request itself.
    pub abandoned: u64,
    /// Of `held`: the client left a stream, and what had arrived was charged.
    pub estimated: u64,
    /// Of `estimated`: the model may have reasoned without any sign of how much.
    pub unseen: u64,
    /// The most output tokens that these may have cost beyond their charge.
    pub unseen_tokens: u64,
}

impl Counters {
    /// A consistent reading only while nothing runs.
    pub fn read(&self) -> Counts {
        Counts {
            held: self.held.load(SeqCst),
            exact: self.exact.load(SeqCst),
            pending: self.pending.load(SeqCst),
            failed: self.failed.load(SeqCst),
            late: self.late.load(SeqCst),
            abandoned: self.abandoned.load(SeqCst),
            estimated: self.estimated.load(SeqCst),
            unseen: self.unseen.load(SeqCst),
            unseen_tokens: self.unseen_tokens.load(SeqCst),
        }
    }
}

/// Called once for each hold when it ends, with what was settled and charged. For metrics.
pub type OnSettled = Arc<dyn Fn(&Call, &Outcome, Option<Units>) + Send + Sync>;

pub(crate) struct Shared {
    pub on_settled: Option<OnSettled>,
    pub minutes: Option<Arc<dyn MinuteStore>>,
    pub budget: Option<Budget>,
    pub counters: Counters,
    pub waits: Waits,
    pub tasks: Tasks,
    pub log: Log,
}

/// Decides whether a send may happen, and holds what it may cost.
#[derive(Clone)]
pub struct Admitter(pub(crate) Arc<Shared>);

fn limit_unavailable() -> GatewayError {
    GatewayError::local(ErrorKind::Unavailable, 503, "Gateway rate limit unavailable")
}

fn budget_unavailable() -> GatewayError {
    GatewayError::local(ErrorKind::Unavailable, 503, "Gateway budget unavailable")
}

/// From `hold` and `charge`, a missing record means that this client has no limit at all.
fn minutes_failed(error: StoreError) -> GatewayError {
    match error {
        StoreError::Missing => denied("Gateway rate limit unavailable"),
        _ => limit_unavailable(),
    }
}

fn too_fast(retry_after: Option<u64>) -> GatewayError {
    GatewayError {
        retry_after: retry_after.map(|seconds| seconds.to_string()),
        ..GatewayError::limit("rate_limit_exceeded", "Gateway rate limit exceeded")
    }
}

fn denied(what: &str) -> GatewayError {
    // A grant that lacks a limit has the shape of a limit, without `detail`.
    GatewayError::local(ErrorKind::Limit, 403, what)
}

/// The field with which a client limits what this call may cost.
fn output_limit(call: &Call) -> Option<&'static str> {
    match call.op {
        Operation::Chat | Operation::Messages => Some("max_tokens"),
        Operation::Responses => Some("max_output_tokens"),
        _ => None,
    }
}

/// A settlement error came after the send. Nothing about it is certain.
fn settlement_failed(message: &str) -> GatewayError {
    GatewayError::unavailable(message)
}

impl Admitter {
    pub(crate) fn new(
        minutes: Option<Arc<dyn MinuteStore>>,
        budget: Option<Budget>,
        tasks: Tasks,
        log: Log,
        on_settled: Option<OnSettled>,
    ) -> Self {
        Self(Arc::new(Shared {
            on_settled,
            minutes,
            budget,
            counters: Counters::default(),
            waits: Waits::default(),
            tasks,
            log,
        }))
    }

    /// Hold minutes and money for one send. `rates` records what was checked, for the headers.
    ///
    /// The work runs to its end even if this future is dropped, and what nobody received is
    /// given back: a caller that went away can't have sent anything.
    pub async fn admit(
        &self,
        caller: &Caller,
        call: &Call,
        rates: &mut RateHeaders,
    ) -> Result<Held, GatewayError> {
        let (shared, call) = (self.0.clone(), Arc::new(call.clone()));
        let client = caller.client.clone();
        let asked = rate_tokens(&call);
        let work = async move { shared.admit(client.as_deref(), call).await };
        let Some((answer, held)) = self.0.tasks.run(work).await else {
            return Err(budget_unavailable());
        };
        if let Some(answer) = answer {
            rates.record(&answer, asked);
        }
        held
    }

    /// Holds so far and how they ended.
    pub fn counts(&self) -> Counts {
        self.0.counters.read()
    }

    pub(crate) fn counts_minutes(&self) -> bool {
        self.0.minutes.is_some()
    }

    pub(crate) fn priced(&self) -> bool {
        self.0.budget.is_some()
    }
}

type Admitted = (Option<MinuteAnswer>, Result<Held, GatewayError>);

impl Shared {
    async fn admit(self: Arc<Self>, client: Option<&str>, call: Arc<Call>) -> Admitted {
        let Some(minutes) = &self.minutes else {
            let money = self.reserve(client, &call).await;
            return (None, money.map(|money| self.held(call, money, None)));
        };
        let (name, asked) = (client.unwrap_or_default(), rate_tokens(&call));
        if self.budget.is_none() {
            // Nobody else has to agree, so one write is enough.
            let answer = match minutes.charge(name, &call.alias, asked).await {
                Ok(answer) => answer,
                Err(error) => return (None, Err(minutes_failed(error))),
            };
            let receipt = match &answer {
                MinuteAnswer::Refused { retry_after, .. } => {
                    let error = too_fast(*retry_after);
                    return (Some(answer), Err(error));
                }
                MinuteAnswer::Held { receipt, .. } => receipt.clone(),
            };
            return (Some(answer), Ok(self.held(call, None, receipt)));
        }
        let held = minutes.hold(name, &call.alias, asked).await;
        let (receipt, windows) = match held {
            Ok(MinuteAnswer::Held { receipt, windows }) => (receipt, windows),
            Ok(MinuteAnswer::Refused { retry_after, windows }) => {
                let refused = MinuteAnswer::Refused { retry_after, windows };
                return (Some(refused), Err(too_fast(retry_after)));
            }
            Err(error) => return (None, Err(minutes_failed(error))),
        };
        let bounded = |w: &gw_types::Window| w.bounds.rpm.is_some() || w.bounds.tpm.is_some();
        let missing = receipt.is_none() && (windows.is_empty() || windows.iter().any(bounded));
        let answer = Some(MinuteAnswer::Held { receipt: None, windows });
        if missing {
            return (answer, Err(limit_unavailable()));
        }
        let money = match self.reserve(client, &call).await {
            Ok(money) => money,
            Err(error) => {
                if let Some(receipt) = &receipt
                    && minutes.release(receipt).await.is_err()
                {
                    (self.log)("A minute hold could not be returned. It ends within a minute.");
                }
                return (answer, Err(error));
            }
        };
        let mut money = Reserved { shared: self.clone(), call: call.clone(), money };
        if let Some(receipt) = &receipt
            && minutes.commit(receipt).await.is_err()
        {
            // Nothing can have been sent, so the money goes back whatever happened to the
            // minute. The store drops a minute whose commit failed.
            if let Some(money) = money.money.take() {
                let _ = money.settle(&self, &call, outcome_of_abandoned(None), None).await;
            }
            return (answer, Err(limit_unavailable()));
        }
        let money = money.money.take();
        (answer, Ok(self.held(call, money, receipt)))
    }

    fn held(
        self: &Arc<Self>,
        call: Arc<Call>,
        money: Option<Money>,
        receipt: Option<MinuteReceipt>,
    ) -> Held {
        self.counters.held.fetch_add(1, SeqCst);
        let open = Open {
            shared: self.clone(),
            call,
            money,
            receipt,
            noted: false,
            settling: false,
            searched: Searched::default(),
        };
        Held { open: Some(open), cx: None }
    }

    async fn reserve(
        &self,
        client: Option<&str>,
        call: &Call,
    ) -> Result<Option<Money>, GatewayError> {
        let Some(budget) = &self.budget else { return Ok(None) };
        if budget.price.is_free(call) {
            return Ok(None);
        }
        let caps = client.and_then(|client| budget.caps.get(client));
        let caps = caps.ok_or_else(|| denied("Gateway budget unavailable"))?.clone();
        let estimate = budget.price.estimate(call)?;
        let text = matches!(call.units, None | Some((UnitKind::Tokens, _)));
        let store = match &budget.buffered {
            Some(view) if text && !call.stream => view,
            _ => &budget.store,
        };
        let mut hold = Hold { attempt: store.new_attempt(), estimate, caps };
        let mut answer = heard(&self.log, &**store, &hold).await;
        if let Err(StoreError::WrongDay(now)) = answer {
            // Midnight passed on the way, or the two clocks differ. Nothing is held under that ID
            // and nothing was sent, so ask once more with the store's own date.
            hold.attempt = store.new_attempt_at(now);
            answer = heard(&self.log, &**store, &hold).await;
        }
        match answer {
            Ok(true) => Ok(Some(Money { store: store.clone(), hold })),
            Ok(false) | Err(StoreError::Conflict) => Err(GatewayError::local(
                ErrorKind::Unsupported,
                409,
                "Budget attempt already reserved",
            )),
            Err(StoreError::Exceeded(shortage)) => Err(shortage.refusal(
                estimate,
                |amount| budget.price.show(amount),
                output_limit(call),
                self.waits.next(&hold.caps),
            )),
            Err(StoreError::WrongDay(_)) => Err(budget_unavailable()),
            // The hold may exist, now or later. This request is refused, so it can't have cost
            // anything. The exact store, because an allowance never holds what it doesn't know.
            Err(_) => {
                uncertain(&self.log, &hold);
                late::release(&self.tasks, &self.log, budget.store.clone(), hold);
                Err(budget_unavailable())
            }
        }
    }
}

/// Money whose minute isn't committed yet. If the commit panics or the runtime ends, it goes the
/// way of every [`Held`] that nobody received: back, or into the log.
struct Reserved {
    shared: Arc<Shared>,
    call: Arc<Call>,
    money: Option<Money>,
}
impl Drop for Reserved {
    fn drop(&mut self) {
        if let Some(money) = self.money.take() {
            drop(self.shared.held(self.call.clone(), Some(money), None));
        }
    }
}

async fn heard(log: &Log, store: &dyn BudgetStore, hold: &Hold) -> Result<bool, StoreError> {
    let mut unheard = Unheard(Some((log, hold)));
    let answer = store.reserve(hold).await;
    unheard.0 = None;
    answer
}

/// A reservation without an answer. If nobody waits for it any more, only the log can say so.
struct Unheard<'a>(Option<(&'a Log, &'a Hold)>);
impl Drop for Unheard<'_> {
    fn drop(&mut self) {
        if let Some((log, hold)) = self.0.take() {
            uncertain(log, hold);
        }
    }
}

fn uncertain(log: &Log, hold: &Hold) {
    log(&format!(
        "Budget reservation of {} is uncertain. Nothing was sent. Attempt {}",
        hold.estimate, hold.attempt.0
    ));
}

/// One hold in one ledger. It can only be settled by giving it up.
struct Money {
    store: Arc<dyn BudgetStore>,
    hold: Hold,
}

impl Money {
    async fn settle(
        self,
        shared: &Arc<Shared>,
        call: &Call,
        outcome: Outcome,
        note: Option<(&'static str, String)>,
    ) -> Result<Ended, StoreError> {
        let charge = match (outcome.proof, &shared.budget) {
            (Proof::Unsent, _) => Charge::Exact(Units::ZERO),
            (Proof::Unknown, _) | (_, None) => Charge::Pending,
            (_, Some(budget)) => budget.price.charge(call, &outcome),
        };
        let Self { store, hold } = self;
        let remark = shared
            .budget
            .as_ref()
            .and_then(|budget| budget.price.remark(call, hold.estimate, &outcome, charge));
        if let Some(remark) = remark {
            (shared.log)(&format!("Budget hold {} {remark}", hold.attempt.0));
        }
        match charge {
            Charge::Exact(actual) => {
                let policy = shared.budget.as_ref().map(|budget| budget.unsettled);
                if policy == Some(Unsettled::Withhold) {
                    store.settle(&hold, actual).await.inspect_err(|_| {
                        late::reconcile(&shared.log, &hold, actual, "refused");
                    })?;
                    return Ok(Ended::Exact(actual));
                }
                let settled = late::settle(&shared.tasks, &shared.log, store, hold, actual).await?;
                Ok(if settled { Ended::Exact(actual) } else { Ended::Late })
            }
            Charge::Pending => {
                let log = shared.log.clone();
                let work = async move {
                    if let Some((provider, id)) = note {
                        store.note_request(&hold, provider, &id).await;
                    }
                    if store.leave_pending(&hold).await.is_err() {
                        log(&format!(
                            "Attempt {} of {} may be missing from the ledger until its allowance closes.",
                            hold.attempt.0, hold.estimate
                        ));
                    }
                };
                // No money moves, so the client doesn't wait for long.
                shared.tasks.run_for(late::PATIENCE, work).await;
                Ok(Ended::Pending)
            }
        }
    }
}

/// A reply broke off after web searches, and its cost stays unknown. What they found can be more
/// than the hold has, so hold the rest too, in a second attempt, as far as the budget has room.
/// The next calls then see it. No ledger lets a hold grow, and none lets holds pass a cap.
async fn raise(store: Arc<dyn BudgetStore>, hold: Hold, most: Units, searches: u64, log: Log) {
    let Some(more) = most.checked_sub(hold.estimate).filter(|more| more.0 > 0) else { return };
    // Another call can take the room between the two steps.
    for _ in 0..3 {
        let Ok(balances) = store.balances(&hold.caps).await else { break };
        let room = balances.iter().map(|(_, balance)| balance.remaining).min().unwrap_or(0);
        let Some(room) = u128::try_from(room).ok().filter(|room| *room > 0) else { break };
        let extra = Units(room.min(more.0));
        let next = Hold { attempt: store.new_attempt(), estimate: extra, caps: hold.caps.clone() };
        match store.reserve(&next).await {
            Ok(true) => {
                log(&format!(
                    "Attempt {} broke off after {searches} web searches and can have cost up to {most}. Attempt {} holds {extra} more for the same call. Settle or release both together",
                    hold.attempt.0, next.attempt.0
                ));
                return;
            }
            Err(StoreError::Exceeded(_)) => {}
            _ => break,
        }
    }
    log(&format!(
        "Attempt {} broke off after {searches} web searches and can have cost up to {most}. The budget has no room to hold more than {}",
        hold.attempt.0, hold.estimate
    ));
}

/// How the ledger's part of a settlement went.
enum Ended {
    Exact(Units),
    Pending,
    Late,
}

/// Everything one admitted send holds.
struct Open {
    shared: Arc<Shared>,
    call: Arc<Call>,
    money: Option<Money>,
    receipt: Option<MinuteReceipt>,
    /// The request ID is already beside the hold.
    noted: bool,
    settling: bool,
    /// Paid web searches that began. See [`Held::searched`].
    searched: Searched,
}

impl Open {
    /// The only way out. Minutes and money don't wait for each other, and neither fails the other.
    async fn settle(
        mut self,
        cx: Option<Arc<AttemptCx>>,
        outcome: Outcome,
        counted: Option<u64>,
    ) -> Result<Settled, GatewayError> {
        let busy = turned_away(cx.as_deref(), &outcome);
        let outcome = settled_outcome(cx.as_deref(), outcome);
        // Counts that can't be true move no minute. The price decides what they mean for money.
        let believed = !matches!(&outcome.proof, Proof::Final(usage) if !self.call.allows(usage));
        let (shared, call) = (self.shared.clone(), self.call.clone());
        let attempt = self.money.as_ref().map(|money| money.hold.attempt.0.clone());
        self.settling = true;
        let mut watch = Unfinished(Some((shared.clone(), attempt.unwrap_or_default())));
        // The minute gets its tokens back. The request itself still counts, which is what keeps a
        // client from hammering a busy provider for nothing.
        let returned = (busy && rate_tokens(&call) > 0).then_some(0);
        let reported = actual_tokens(&call, &outcome.proof).filter(|_| believed);
        let actual = returned.or(reported).or(counted);
        let correction = shared.minutes.clone().zip(self.receipt.take()).zip(actual);
        let minutes = async {
            let Some(((store, receipt), actual)) = correction else { return };
            let log = shared.log.clone();
            let work = async move {
                if store.settle(&receipt, actual).await.is_err() {
                    // The provider has answered. Its minute keeps the estimate, the client its
                    // reply.
                    log("Cannot correct a token charge. Its estimate counts until the minute ends");
                }
            };
            shared.tasks.run_for(late::PATIENCE, work).await;
        };
        let theirs = cx.as_ref().and_then(|cx| cx.upstream_id());
        let ours = cx.as_ref().and_then(|cx| cx.request.clone());
        let note = cx.filter(|_| !self.noted).and_then(|cx| {
            cx.evidence.request_id().map(|(provider, id)| (provider, id.to_owned()))
        });
        let money = self.money.take();
        if busy && let Some(money) = &money {
            // The ledger keeps no request ID of an attempt that cost nothing. If the provider
            // bills it all the same, this line is the only way to match the bill.
            let show = |text: Option<String>| text.unwrap_or_else(|| "unknown".to_owned());
            (shared.log)(&format!(
                "Released {} of attempt {}: {} was too busy. Status {}, its request {}, our request {}",
                money.hold.estimate,
                money.hold.attempt.0,
                call.family,
                show(outcome.status.map(|status| status.to_string())),
                show(theirs),
                show(ours),
            ));
        }
        let money = async {
            match money {
                Some(money) => {
                    let most = shared
                        .budget
                        .as_ref()
                        .and_then(|budget| budget.price.most_after(&call, self.searched));
                    let (store, hold) = (money.store.clone(), money.hold.clone());
                    let ended = money.settle(&shared, &call, outcome, note).await;
                    if let (Ok(Ended::Pending), Some(most)) = (&ended, most) {
                        let log = shared.log.clone();
                        let work = raise(store, hold, most, self.searched.searches, log);
                        shared.tasks.run_for(late::PATIENCE, work).await;
                    }
                    ended.map(Some)
                }
                None => Ok(None),
            }
        };
        let ((), ended) = tokio::join!(minutes, money);
        watch.0 = None;
        let (counter, charged) = match &ended {
            Err(_) => (&shared.counters.failed, None),
            Ok(Some(Ended::Pending)) => (&shared.counters.pending, None),
            Ok(Some(Ended::Late)) => (&shared.counters.late, None),
            Ok(Some(Ended::Exact(actual))) => (&shared.counters.exact, Some(*actual)),
            Ok(None) => (&shared.counters.exact, None),
        };
        counter.fetch_add(1, SeqCst);
        let outcome = if believed { outcome } else { Outcome { proof: Proof::Unknown, ..outcome } };
        if let Some(report) = &shared.on_settled {
            report(&call, &outcome, charged);
        }
        match ended {
            Err(_) => Err(settlement_failed("Gateway budget unavailable")),
            Ok(_) => Ok(Settled { charged, outcome }),
        }
    }
}

impl Drop for Open {
    /// Reached with money still inside only if the runtime ended before the settlement ran.
    fn drop(&mut self) {
        if self.settling {
            return; // `Unfinished` reports it.
        }
        if let Some(money) = self.money.take() {
            self.shared.counters.failed.fetch_add(1, SeqCst);
            (self.shared.log)(&format!(
                "The gateway ended before attempt {} of {} was settled. Reconcile it.",
                money.hold.attempt.0, money.hold.estimate
            ));
        }
    }
}

/// Watches a settlement, so that even a store that panics leaves a line and a count.
struct Unfinished(Option<(Arc<Shared>, String)>);
impl Drop for Unfinished {
    fn drop(&mut self) {
        if let Some((shared, attempt)) = self.0.take() {
            shared.counters.failed.fetch_add(1, SeqCst);
            (shared.log)(&format!("Budget settlement did not finish. Reconcile attempt {attempt}"));
        }
    }
}

/// The end of one hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Settled {
    /// `None` if the hold stays pending, if it settles late, or if there is no budget.
    pub charged: Option<Units>,
    /// What was settled, after the last checks.
    pub outcome: Outcome,
}

/// Money and minutes held for one send.
///
/// It ends exactly once. [`finish`](Self::finish) takes it by value, and a value that is dropped
/// anywhere, by a disconnect, an early return or a panic, settles itself in the background: at
/// zero if the attached [`AttemptCx`] proves that nothing was sent, else it stays pending with
/// the provider's request ID beside it. No code path can forget it, and none can settle it twice.
#[must_use]
pub struct Held {
    open: Option<Open>,
    cx: Option<Arc<AttemptCx>>,
}

impl Held {
    /// Attach the send. From here on, only `cx` can prove that nothing was sent.
    pub fn attach(&mut self, cx: Arc<AttemptCx>) {
        self.cx = Some(cx);
    }

    /// The provider's name for this send, fit for a log.
    pub(crate) fn upstream_id(&self) -> Option<String> {
        self.cx.as_ref()?.upstream_id()
    }

    /// Paid web searches that a stream has shown so far. If its cost stays unknown, more is held.
    pub(crate) fn searched(&mut self, seen: Searched) {
        if let Some(open) = &mut self.open {
            open.searched = seen;
        }
    }

    /// The call as it was admitted.
    pub(crate) fn call(&self) -> Option<Arc<Call>> {
        self.open.as_ref().map(|open| open.call.clone())
    }

    /// End a stream whose client left with what `usage` says, and tell the operator. `unseen` is
    /// how many output tokens of hidden reasoning it may lack at most, if it may lack any.
    /// `unread`: it lacks what web searches found.
    pub(crate) async fn finish_interrupted(
        self,
        usage: TokenUsage,
        unseen: Option<u64>,
        unread: bool,
    ) -> Result<Settled, GatewayError> {
        let Some(open) = &self.open else { return self.finish(outcome_of_abandoned(None)).await };
        let shared = open.shared.clone();
        let attempt = open.money.as_ref().map(|money| money.hold.attempt.0.clone());
        let request = self.cx.as_ref().and_then(|cx| cx.evidence.request_id());
        let request = request.map(|(provider, id)| format!("{provider} request {id}"));
        let proof = Proof::Estimated(usage);
        let settled =
            self.finish(Outcome { state: State::Interrupted, status: Some(200), proof }).await;
        shared.counters.estimated.fetch_add(1, SeqCst);
        if let Some(most) = unseen {
            shared.counters.unseen.fetch_add(1, SeqCst);
            shared.counters.unseen_tokens.fetch_add(most, SeqCst);
        }
        if let Some(attempt) = attempt {
            let request = request.unwrap_or_else(|| "no provider request ID".to_owned());
            let found =
                if unread { ". The text that web searches found is not counted" } else { "" };
            let reasoning = unseen.map_or_else(String::new, |most| {
                format!(". Reasoning not counted, at most {most} output tokens")
            });
            let charge = match &settled {
                Ok(Settled { charged: Some(charge), .. }) => format!("charge {charge}"),
                _ => "not settled yet".to_owned(),
            };
            (shared.log)(&format!(
                "Attempt {attempt}: estimated after interruption, {} input and {} output tokens, {charge}, {request}{reasoning}{found}",
                usage.prompt, usage.completion
            ));
        }
        settled
    }

    /// Save the provider's request ID now, if the policy asks for it. Best effort.
    pub async fn note_early(&mut self) {
        let Some(open) = &mut self.open else { return };
        if !open.shared.budget.as_ref().is_some_and(|budget| budget.early_notes) {
            return;
        }
        let id = self.cx.as_ref().and_then(|cx| cx.evidence.request_id());
        if let (Some(money), Some((provider, id))) = (&open.money, id) {
            let note = money.store.note_request(&money.hold, provider, id);
            open.noted = tokio::time::timeout(NOTE_LIMIT, note).await.is_ok();
        }
    }

    /// Settle. Once polled, this runs to its end even if the caller is cancelled. Before that,
    /// dropping the future is the same as dropping the value.
    pub async fn finish(self, outcome: Outcome) -> Result<Settled, GatewayError> {
        self.finish_counted(outcome, None).await
    }

    /// The same, with the tokens that a reply reported although they prove no price. Only the
    /// minute limit follows them.
    pub async fn finish_counted(
        mut self,
        outcome: Outcome,
        counted: Option<u64>,
    ) -> Result<Settled, GatewayError> {
        let Some(open) = self.open.take() else {
            return Err(settlement_failed("Gateway budget unavailable"));
        };
        let tasks = open.shared.tasks.clone();
        let result = tasks.run(open.settle(self.cx.take(), outcome, counted)).await;
        result.unwrap_or_else(|| Err(settlement_failed("Gateway budget unavailable")))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        let Some(open) = self.open.take() else { return };
        open.shared.counters.abandoned.fetch_add(1, SeqCst);
        let (cx, tasks) = (self.cx.take(), open.shared.tasks.clone());
        let outcome = outcome_of_abandoned(cx.as_deref());
        tasks.spawn(async move {
            // A failure was already logged with its attempt ID.
            let _ = open.settle(cx, outcome, None).await;
        });
    }
}

impl fmt::Debug for Held {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Held").field("open", &self.open.is_some()).finish_non_exhaustive()
    }
}

/// The shared trait, for callers such as stored responses that do their own sending.
///
/// It can't see the send afterwards, so it knows neither request IDs nor whether an abandoned
/// send began. A dropped reservation therefore always stays pending.
impl Admission for Admitter {
    fn admit<'a>(
        &'a self,
        caller: &'a Caller,
        call: &'a Call,
        _cx: &'a AttemptCx,
    ) -> BoxFuture<'a, Result<Reservation, GatewayError>> {
        Box::pin(async move {
            let held = Admitter::admit(self, caller, call, &mut RateHeaders::default()).await?;
            Ok(Reservation::new(Box::new(Plain(Some(held)))))
        })
    }
}

struct Plain(Option<Held>);

impl Settlement for Plain {
    fn finish(
        mut self: Box<Self>,
        outcome: Outcome,
    ) -> BoxFuture<'static, Result<Receipt, GatewayError>> {
        Box::pin(async move {
            let Some(held) = self.0.take() else {
                return Err(settlement_failed("Gateway budget unavailable"));
            };
            let settled = held.finish(outcome).await?;
            Ok(Receipt { charged: settled.charged, sends: 1 })
        })
    }

    fn lost(&mut self) {
        if let Some(mut held) = self.0.take()
            && let Some(open) = held.open.take()
        {
            open.shared.counters.abandoned.fetch_add(1, SeqCst);
            let outcome = Outcome { proof: Proof::Unknown, ..outcome_of_abandoned(None) };
            let tasks = open.shared.tasks.clone();
            tasks.spawn(async move {
                let _ = open.settle(None, outcome, None).await;
            });
        }
    }
}
