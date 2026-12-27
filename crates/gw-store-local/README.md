# gw-store-local

Minute limits and idempotent replay kept on one host. Replaces `rate_limit.py`,
`standalone_minute_limits.py`, `sqlite_rate_limit.py` and `sqlite_idempotency.py`.

| Type | Use |
| --- | --- |
| `MemoryMinutes` | RPM and TPM in this process: `app` for the whole app, `clients` for clients, teams and their models |
| `SqliteMinutes` | The same windows in one file. Python may use it at the same time |
| `SqliteReplay` | Idempotent replay in one file. Python may use it at the same time |
| `RateHeaders` | `x-ratelimit-*` headers. Keep one per client request and record every attempt |
| `SlotDirectory` | Reads what a Python slot directory was set up for, for the startup notice (PORT_MAP D6) |

In-memory slots and in-memory replay are in `gw-store-valkey-limits`.

## Rules for callers

- With a budget: `hold`, reserve the budget, then `commit` or `release`. Without one: `charge`,
  which takes one transaction instead of two.
- `StoreError::Missing` from `hold` or `charge` is Python's 403. Any other error, and every
  error from `commit`, is 503.
- A `hold`, `charge` or `claim` future dropped before its answer is undone. So is a `commit`
  that fails or is dropped after it started.
- Every SQLite write runs on the database's own thread and finishes even if nobody waits.
  Call `drain` at shutdown, or queued writes are lost with the process.
- Log every `Report` as an error. It means a row stayed behind and an operator must look.

## Intended differences from Python

- A client that needs a team and has none gets 403. Python answers 500 with in-memory limits.
- Limits, and the use reported in `Window`, are 64-bit. A larger limit in a Python policy can't
  be expressed. Larger token counts in a shared file are read correctly.
- `SqliteMinutes` also refuses a blank client ID beside a team limit.

## Dependencies beyond the common list

- `getrandom`: random row names and claim owners. `rand` uses it too, and it reports failure
  instead of panicking.
- `rustix`: the effective user ID without unsafe code, for the check that files are private.
- `loom`: only with `--cfg gw_loom`, for the interleaving test.

## Tests

`cargo test` needs Python 3.12 with the gateway's source on `PYTHONPATH` (default `/p/src`) and
`/dev/shm`. `STEPS` sets the steps per differential test. The interleaving test:

    RUSTFLAGS="--cfg gw_loom" cargo test --release --test loom
