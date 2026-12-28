# gw-attempts

Takes an authorised request to a settled one: limits, sending, retries, streams, idempotent replay and the reply. Replaces `providers/execution.py`, `unit_execution.py`, `standalone_attempt.py`, `standalone_dispatch.py`, `standalone_response.py`, `standalone_replay.py`, `standalone_admission.py` and the hooks in `gateway_core/budget.py`.

## Order

Claim, slot, translation, replica, minute hold, budget, minute commit, send, settlement, tool checks and conversion, release (replica, slot, claim), answer.

A request runs on its own task until its answer is ready. A client that leaves early doesn't stop a buffered call. It ends a stream at once, except at Bedrock (`ReadOn` in `partial.rs`).

## Why money can't get lost

| Rule | Enforced by |
| --- | --- |
| A hold ends once | `Held::finish` takes it by value |
| A hold can't be forgotten | Dropping `Held` settles it in the background. If even that task can't run, one log line names the attempt |
| Money is released only if nothing was sent, or the provider was too busy | `settled_outcome` in `proof.rs` checks the client's own flag again, whatever the caller claims |
| The end of an answer waits for its settlement | `live.rs` settles, then writes the last bytes. The one exception is a late settlement, below |
| A disconnect during settlement changes nothing | Settlement runs on its own task |

## What each ending does

| Ending | Hold |
| --- | --- |
| Verified usage | Charged |
| Nothing was sent (connection, own refusal) | Released |
| Provider too busy: a complete 429 or 529, or OpenAI's own 503 with the code `server_is_overloaded`, as a JSON object that names no usage | Released, minute tokens given back, request counted, one log line with the provider's request ID, idempotency key free |
| Any other provider error | Pending |
| Buffered reply that broke the reply contract, with usage | Charged |
| Stream that broke the reply contract, with usage | Pending |
| Client left, or the gateway stopped, after verified usage | Charged |
| Client left a stream before it | The provider's counters so far, or else the estimated input and the output that arrived, are charged. The rest is released. One log line |
| The gateway stopped before it | Pending |
| Connection lost after the usage report, OpenAI format | Pending |
| Anything else | Pending, with the provider's request ID beside it |

## Late settlements

The rule of Python's `gateway_core/settlement.py`, for every store, buffered and streaming (`late.rs`):

- The reply waits for its settlement for 2 seconds at most, or until the store says it is unavailable or busy.
- Then a line names the attempt and its exact spend, the reply goes out without a cost header, and the settlement repeats until the store accepts it. The whole hold stays.
- A store that contradicts the hold still fails the call: 503, or a cut stream.
- A failed correction of a minute limit is only logged. Money and minutes don't wait for each other.
- Slow minutes, slots, claims and request ID notes hold the client for 2 seconds at most, then go on in the background. The worst case for a paid reply is 2 seconds for its settlement and 2 for the releases.
- Nothing is sent once a shutdown has stopped waiting for providers.
- `shutdown` gives late settlements `Attempts::DRAIN` (5 seconds). What is left is named with its spend.
- Nothing is kept on disk. After a crash, settle by hand with the amount from the log.
- Creating a stored response is the exception. It settles through `SqliteBudget::settle_operation`.

`Unsettled::Withhold` restores the rule before 28 December.

## Implausible usage

`accept_reported_usage` in `proof.rs` is the one place for a check. It accepts everything, as Python does.

## Use

```rust,ignore
let attempts = Attempts::new(settings, parts);           // once, inside the runtime
let served = attempts.serve(job, exchange).await;        // per request
attempts.shutdown(grace, Attempts::DRAIN).await;         // then close the budget store
```

`Job::shape` holds what lies between the provider's reply and the client: tool checks, hiding the usage event, conversion. It must not be used to decide money.

## Tests

`./run.sh cargo test` needs the `fb-rust` image, because Python and `valkey-server` take part.

| File | Shows |
| --- | --- |
| `points.rs` | 332 scenarios at 14 points through Python (`wt-rc5`) and this crate, on SQLite and Valkey: same rows when the client is answered and after the store recovers, same request IDs, sends and fate of the client. Stores fail, lose replies, contradict and take 4 seconds |
| `late.rs` | Python's tests of late settlements for whole requests, and a real locked SQLite file |
| `golden.rs` | 4,806 recorded cases with real translators. `known.txt` lists those that differ, with reasons |
| `model.rs` | 200 clients, random calls, midnight and new year, store away for 1, 5 and 30 seconds. Python's `budget_model.py` replays every ledger command. `P13_SEEDS` sets the number of seeds |
| `cancel.rs` | The answer is dropped at every poll. The client leaves and the gateway stops at every named point |
| `unproven.rs` | 298 kinds of provider answers over TCP through the real client, into SQLite and Valkey, with the one ledger row each may leave. Fails for every rule that releases or charges too much |
| `interrupted.rs` | A client leaves a stream at different places, for each format, with and without reading on. The gateway's stop and the provider's break aren't mistaken for it |
| `review.rs` | The second reader's findings: a hold before its minute is committed, slow side stores, sends after the stop |
| `flow.rs` | Claims, caches, minutes, pools, headers, masking |

## Differences from Python

| Case | Python | Here | Allowed by |
| --- | --- | --- | --- |
| Connection failed before any byte | Pending, key blocked | Released, key free | Ruling 9.4, 9.5. The key follows the same proof |
| Client leaves a stream | Pending | What arrived is charged, the rest released | The owner's decision of 28 December |
| Provider can't serve the request | Refused after admission | Before anything is held | Ruling "refuse before admission" |
| Counter above 64 bits | Charged | Pending | `gw-wire` |
| Pool without size limits | Translates once | Translates twice if the first replica isn't picked | Follows from the row above |
| Rejected stream | Reads up to 5 more seconds for its usage | Stops at once | The usage never changed the ledger |
| Violation found after the stream started | Counted in a metric | Not counted | Gap, see INTERFACE_NOTES.md |
| Slot and claim of a stream | Freed after the last byte | Just before it | A client that waits for the end can send its next request |
| The ledger contradicts the hold (SQLite) | 500 | 503 | INTERFACES.md section 6 |
| Buffered reply over 256 MiB (`max_reply`) | Accepted | 502, pending | None yet. **Needs a yes from the owner** |

## Dependencies

`tokio` and `bytes`. The rest are crates of this workspace.
