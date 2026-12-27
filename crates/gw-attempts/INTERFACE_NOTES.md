# Notes for the coordinator from P13

## Status, for P14

**Ready to build on:** the whole basic path works and is tested against Python: Chat and Messages, buffered and streaming, with Valkey or SQLite budgets, minutes, slots, idempotency, pools and Azure replicas.

| API | State |
| --- | --- |
| `Attempts::new(Settings, Parts)`, `serve(Job, &mut dyn ResponseWriter)`, `shutdown`, `counts` | Stable |
| `Budget`, `Unsettled`, `Route`, `Idempotency`, `ClientHints::read`, `fingerprint` | Stable |
| `Shape`, `Plain` | Stable. For the benchmark, a `Shape` whose `stream` applies `HideUsage` is enough for Chat, and `Plain` for Messages |
| `Admitter::admit`, `Held` | Stable |
| `LocalReplies`, `LocalAnswer`, `Upstream`, `Filled`, `Job::cache` | Ready for P25: provider headers, raw reply, prepared request and `Bypass` |
| `Ledger`, `MinuteLimits`, `SettleFailure` | Temporary. `gw-types.patch` moves them into `gw-types` |

**One change is needed in P14:** `gw-server/src/build.rs` passes `Unsettled::Withhold`. The owner has decided, so it has to be `Unsettled::default()`. Pass `Attempts::DRAIN` as the second argument of `shutdown`, and give `Settings::log` a place that survives a crash: it carries the spend of late settlements.

Pass P04's client as `Arc<dyn ProviderClient>` and `gw_http_client::retry_delay` as `Settings::retry_delay`. For allowances, give `Budget::buffered` the view from `ValkeyBudgets::buffered()`. `tests/flow.rs` has a complete `Job` in a few lines.

## gw-types.patch

Apply with `patch -p1` in `native/`. It only adds methods with defaults, one enum and comments. Tried on a copy of all crates: `gw-types`, `gw-stored-responses` and this crate without `src/stores.rs` compile.

**Do all three steps together.** While both versions of a method exist, calls to it are ambiguous and don't compile.

1. Move three overrides from `src/stores.rs` into the stores. **Without the first, a SQLite ledger with a changed cap is retried for ever and not refused.**
   - `SqliteBudget`: `try_settle`, with `SettleError::Refused(e)` to `SettleFailure::Refused(e)` and the rest to `Retry`.
   - `ValkeyBudgets`: `leave_pending`.
   - `MemoryMinutes` and `SqliteMinutes`: `charge`. `ValkeyMinutes`: `charge` is its `admit`.
2. Here: delete `src/stores.rs`, and use `dyn BudgetStore` and `dyn MinuteStore`.
3. In `gw-server` (`answers.rs`, `app.rs`, `build.rs`, `valkey.rs`): the same two names, and move the `charge` of its Valkey wrapper into its `impl MinuteStore`.

Not in the patch, because this crate doesn't need them:

- `StoreError::Busy`. `try_settle` says the same and more.
- A flag on `BufferedReply` that forbids the cost header. The header is computed here from the provider's own body, and only if the policy turns it on. A flag would save that second parse.
- Drop guards in `SlotTicket` and `Claim`. They would break every store. `src/guards.rs` wraps both as soon as they arrive.
- `rollback` on `MinuteStore`. A committed minute whose call wasn't sent stays charged until it ends.

## Corrections to INTERFACES.md

1. Section 6, stream order: translator, **reply contract, usage observer**, tool check, hiding, conversion. `Watched` in `src/watch.rs` does this.
2. Section 6, disconnect: usage that was verified before is charged.
3. A lost body arrives from P04 as `ReplyRejected`, but translators write their error event only for `Transport`. This crate converts it in `live.rs`. The patch says so in the trait.
4. A **buffered** reply that breaks the contract is charged if its usage is verified, as in Python. Only streams discard it. P15's reader returns this error without the usage, so `proof.rs` reads it again.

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
3. The real HTTP client wasn't used in these tests. The fake one copies its proofs and texts.
4. `Shape` with the tool checks and the bridges of P16 and P22 was compiled against nothing here. The 53 `checked-stream` cases of the corpus are skipped.
5. A retry after the one refusal that `recover` knows is covered by one hold. If the refused 400 had reported usage, that part would not be charged. Python has the same gap (P16's review).
6. Errors while an open **stream** body is read don't pass `withhold`, because keeping the request for that would hold its memory. The client's texts for these are fixed and never quote the provider.
