# gw-store-valkey-limits

Minute limits, concurrency slots and idempotent replay on one Valkey primary. The crate can share a namespace with the Python gateway: scripts, key names, policy digests and stored text are the same.

| Type | Python reference |
| --- | --- |
| `ValkeyMinutes` | `valkey_rate_limit.py` |
| `ValkeySlots`, `SlotConfig` | `valkey_slots.py`, `standalone_concurrency.py` |
| `ValkeyReplay` | `valkey_idempotency.py` |
| `MemorySlots`, `MemoryReplay` | The in-process halves of `standalone_concurrency.py` and `idempotency.py` |
| `pyjson` | `json.dumps`, compact and sorted, until `gw-json` exists |

File slots, SQLite and memory minute windows belong to P11.

## Rules

- Stores reach Valkey only through the `Scripts` trait. A client may resend a script only after `NOSCRIPT`.
- `StoreError::Unavailable` means the write may have happened. Nothing is retried or undone after it.
- Each command runs in its own Tokio task and finishes even if the caller is dropped. If the server confirmed a grant that the caller never received, the grant is returned. Python does this for claims only. For slots and minutes it leaves the grant behind.
- A `Claim` or `SlotTicket` that the caller loses after receiving it stays held until an operator reconciles it.

## Tests

`cargo test` in the `fb-rust` image, with `PYTHONPATH=/p/src`. It starts its own `valkey-server` processes. `SEED` repeats a run, `SCALE` sets the length: 0.4 by default, 1 for the acceptance counts. At 1, run the sections one by one.

`tests/differential.py` sends random schedules to Python and to `examples/driver.rs`, and compares every answer and the stored state. The mixed load and crash tests run both languages at once in separate processes. `tests/abandoned.rs` covers dropped callers and unclear replies without a server.

The tests move stored deadlines back instead of waiting for a day to pass.

## Dependencies

| Crate | Reason |
| --- | --- |
| `tokio` | Tasks that outlive their caller, one timeout |
| `sha2`, `sha1` | Policy and key digests, `EVALSHA` |
| `base64` | Stored reply bodies |
| `getrandom` | Owners, tickets and receipts |
| `bytes` | Reply bodies, as in INTERFACES.md |
| `log` | One line when a release fails |

`serde_json` is used by the test driver only.
