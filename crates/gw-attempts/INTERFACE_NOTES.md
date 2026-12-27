# Notes for the coordinator from P13

## Status, for P14

**Ready to build on:** the whole basic path works and is tested against Python: Chat and Messages, buffered and streaming, with Valkey or SQLite budgets, minutes, slots, idempotency, pools and Azure replicas.

| API | State |
| --- | --- |
| `Attempts::new(Settings, Parts)`, `serve(Job, &mut dyn ResponseWriter)`, `shutdown`, `counts` | Stable |
| `Budget`, `Unsettled`, `Route`, `Idempotency`, `ClientHints::read`, `fingerprint` | Stable |
| `Shape`, `Plain` | Stable. For the benchmark, a `Shape` whose `stream` applies `HideUsage` is enough for Chat, and `Plain` for Messages |
| `Admitter::admit`, `Held` | Stable |
| `LocalReplies`, `LocalAnswer`, `Job::cache` | **Will change** for P25. Leave `cache: None` |
| `Ledger`, `MinuteLimits` | Temporary. They are implemented for the SQLite, Valkey and in-memory stores, and move into the traits of `gw-types` |

Pass P04's client as `Arc<dyn ProviderClient>` and `gw_http_client::retry_delay` as `Settings::retry_delay`. For allowances, give `Budget::buffered` the view from `ValkeyBudgets::buffered()`. `tests/flow.rs` has a complete `Job` in a few lines.

## Changes to gw-types, ready to apply

After them, `src/stores.rs` and `src/shims.rs` can go, and nothing else in this crate changes.

```rust
// store.rs
pub trait MinuteStore {
    /// Hold and commit in one write, for a call that no budget has to accept.
    /// `StoreError::Missing` is a 403 here and from `hold`, and a 503 from `commit`.
    fn charge<'a>(&'a self, client: &'a str, alias: &'a str, tokens: u64)
        -> BoxFuture<'a, Result<MinuteAnswer, StoreError>>;
    // as before
}
pub trait BudgetStore {
    /// The usage is unknown and this gateway won't settle the hold. Never changes a balance.
    /// `note_request` includes it: callers use one or the other.
    fn leave_pending<'a>(&'a self, _hold: &'a Hold) -> BoxFuture<'a, Result<(), StoreError>> {
        Box::pin(std::future::ready(Ok(())))
    }
    // as before
}
pub enum StoreError {
    /// Certainly not written. The same call can be repeated.
    Busy,
    // as before
}

/// Something that has to be given back. Dropping it calls `lost` once.
#[must_use]
pub struct Owned<T: Send + 'static> { inner: Option<(T, Box<dyn FnOnce(T) + Send>)> }
impl<T: Send> Owned<T> {
    pub fn new(value: T, lost: impl FnOnce(T) + Send + 'static) -> Self;
    pub fn get(&self) -> Option<&T>;
    pub fn take(self) -> Option<T>;   // the only way to keep it from being lost
}
pub type SlotTicket = Owned<String>;
pub type Claim = Owned<ClaimParts>;   // key, owner, fingerprint

// translate.rs
pub trait Translator {
    /// Clean an error of the provider client before anyone sees it. `sent` is the refused body.
    fn withhold(&self, error: GatewayError, _sent: &[u8]) -> GatewayError { error }
    // as before
}
pub struct Prepared {
    /// Everything to mask in errors, the key included.
    pub secrets: Vec<Secret>,
    // as before
}
```

- **`Owned`:** the store gives `lost` a closure that releases a slot, or ends a claim as `Uncertain`. Until then `src/guards.rs` wraps both as soon as they arrive.
- **`Reservation`:** already safe for the caller. It can't see the send, so dropping it can only leave money pending. `Held` can do better. Stored responses and batches (P26, P28) should use `Attempts::admitter().admit(..)` and `Held`.
- **`StoreError::Busy`:** when it exists, add it beside `Unavailable` in `Money::settle` and `Shared::retry` (`admission.rs`).

## Corrections to INTERFACES.md

1. Section 6, stream order: translator, **reply contract, usage observer**, tool check, hiding, conversion. `Watched` in `src/watch.rs` does this.
2. Section 6, disconnect: usage that was verified before is charged.
3. A lost body arrives from P04 as `ReplyRejected`, but translators write their error event only for `Transport`. This crate converts it in `live.rs`. The trait should say which one `failure` gets.

## For P14

- Build `Shape` in this order: tool check, `HideUsage`, conversion. For Messages through Chat, `page` is `gw_bridges::messages_error`, and hide nothing, because the converter needs the usage event.
- `Shape::refine` turns the code `upstream_contract_violation` into the blocked tool reply if the request had a tool policy.
- Still yours: removing `source` and `trace_id`, signed history, search models under a budget, provider session state in pools, `require_customer_messages`, the exact-key and grant checks.
- `Job::full_input`: set it from `deployment_input_tokens` for Messages in a pool with `max_input_tokens`. Without it the pool answers 500 "Expected a token estimate".
- `ClientHints::read` needs all client headers.
- `Settings::on_settled` is the place for P25's metrics.

## Gaps

1. **`plan`, `grant` and `conclude`** of the hybrid front aren't here. P03 leaves them to P13. They matter only if the bridge has to finish a call that native reserved.
2. Tool calls that appear after a stream was released aren't counted. Python has a metric for them.
3. `MinuteStore::rollback` is never used. A minute that was committed for a call which then wasn't sent stays charged until it ends.
4. The real HTTP client wasn't used in these tests. The fake one copies its proofs and texts.
5. `Shape` with the tool checks and the bridges of P16 and P22 was compiled against nothing here. The 53 `checked-stream` cases of the corpus are skipped.
