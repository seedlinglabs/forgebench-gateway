# gw-attempts

Takes an authorised request to a settled one: limits, sending, retries, streams, idempotent replay and the reply. Replaces `providers/execution.py`, `unit_execution.py`, `standalone_attempt.py`, `standalone_dispatch.py`, `standalone_response.py`, `standalone_replay.py`, `standalone_admission.py` and the hooks in `gateway_core/budget.py`.

## Order

Claim, slot, translation, replica, minute hold, budget, minute commit, send, settlement, tool checks and conversion, release (replica, slot, claim), answer.

A request runs on its own task until its answer is ready. A client that leaves early doesn't stop it.

## Why money can't get lost

| Rule | Enforced by |
| --- | --- |
| A hold ends once | `Held::finish` takes it by value |
| A hold can't be forgotten | Dropping `Held` settles it in the background. If even that task can't run, one log line names the attempt |
| Money is released only if nothing was sent | `settled_outcome` in `proof.rs` checks the client's own flag again, whatever the caller claims |
| Settlement comes before the end of the answer | `live.rs` settles, then writes the last bytes. A failed settlement cuts the stream |
| A disconnect during settlement changes nothing | Settlement runs on its own task |

## What each ending does

| Ending | Hold |
| --- | --- |
| Verified usage | Charged |
| Nothing was sent (connection, own refusal) | Released |
| Provider error, whatever its status | Pending |
| Buffered reply that broke the reply contract, with usage | Charged |
| Stream that broke the reply contract, with usage | Pending |
| Client left, or the gateway stopped, after verified usage | Charged |
| The same, before it | Pending |
| Connection lost after the usage report, OpenAI format | Pending |
| Anything else | Pending, with the provider's request ID beside it |

## Two switches in one place each

- **Implausible usage:** `accept_reported_usage` in `proof.rs`. It accepts everything, as Python does.
- **Settlement fails after the provider answered:** `Unsettled` in `admission.rs`. `Withhold` is Python's behaviour and the default. `DeliverAndRetry` gives the client its reply and retries for about a minute.

## Use

```rust,ignore
let attempts = Attempts::new(settings, parts);           // once, inside the runtime
let served = attempts.serve(job, exchange).await;        // per request
attempts.shutdown(grace, limit).await;                   // then close the budget store
```

`Job::shape` holds what lies between the provider's reply and the client: tool checks, hiding the usage event, conversion. It must not be used to decide money.

## Tests

`./run.sh cargo test` needs the `fb-rust` image, because Python and `valkey-server` take part.

| File | Shows |
| --- | --- |
| `points.rs` | 302 scenarios at 14 points through Python and this crate, on SQLite and Valkey: same rows, request IDs, sends and fate of the client |
| `golden.rs` | 3,985 recorded cases with real translators. `known.txt` lists the 15 that differ, with reasons |
| `model.rs` | 200 clients, random calls, midnight and new year, store away for 1, 5 and 30 seconds. Python's `budget_model.py` replays every ledger command. `P13_SEEDS` sets the number of seeds |
| `cancel.rs` | The answer is dropped at every poll. The client leaves and the gateway stops at every named point |
| `flow.rs` | Claims, caches, minutes, pools, headers, masking |

## Differences from Python

| Case | Python | Here | Allowed by |
| --- | --- | --- | --- |
| Connection failed before any byte | Pending, key blocked | Released, key free | Ruling 9.4, 9.5. The key follows the same proof |
| Provider can't serve the request | Refused after admission | Before anything is held | Ruling "refuse before admission" |
| Counter above 64 bits | Charged | Pending | `gw-wire` |
| Pool without size limits | Translates once | Translates twice if the first replica isn't picked | Follows from the row above |
| Rejected stream | Reads up to 5 more seconds for its usage | Stops at once | The usage never changed the ledger |
| Violation found after the stream started | Counted in a metric | Not counted | Gap, see INTERFACE_NOTES.md |
| Slot and claim of a stream | Freed after the last byte | Just before it | A client that waits for the end can send its next request |
| Settlement error in SQLite | 500 | 503 | INTERFACES.md section 6 |
| Buffered reply over 256 MiB (`max_reply`) | Accepted | 502, pending | None yet. **Needs a yes from the owner** |

## Dependencies

`tokio` and `bytes`. The rest are crates of this workspace.
