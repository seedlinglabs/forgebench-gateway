# gw-store-sqlite

Client keys and budgets in SQLite. It uses the Python gateway's files and schema, so both can run on one host at once.

| Item | Purpose |
| --- | --- |
| `SqliteKeys` | `KeyStore` for requests, and `lookup_active` for objects that belong to a key |
| `KeyRegistry` | Register, update, rotate, revoke, block, describe and list keys. Blocks its thread |
| `SqliteBudget` | `BudgetStore`, plus `reserve_operation` and `settle_operation` for stored responses and batches |
| `prepare_budget_db`, `provision_budget_db` | Create, migrate and identify a ledger |
| `reconcile` | Pending holds, one attempt, one old scope, and evidence-bound settlement |
| `calendar` | Scope names per UTC day and month |
| `MemoryKeys`, `LeasedKeys` | Registries without a file |

## How it works

**Keys.** One thread owns a read-only connection. For each batch of waiting lookups it checks the file's identity and mode, then `PRAGMA data_version`. If nothing changed, it answers from memory. The check runs after the lookup was made, so a change committed before the lookup always counts. This holds in every journal mode.

**Budgets.** One thread owns the connection. It commits up to 128 waiting calls in one transaction, each in a savepoint. If the commit fails, every call in it gets `Unavailable`. A caller that is dropped before it learns of a fresh hold gets a refund. A settlement that has been queued runs even if its caller is dropped.

**Dates.** A reservation uses the day on which the call began. Settlement reads the day back from the ledger, so it stays correct after midnight and after a restart.

**Waiting for other processes.** SQLite has no queue for its lock, and Python looks again only every 100 ms. So after 50 ms of continuous work the ledger thread steps back for a quarter of that time. Its own waiting starts as slowly as Python's and speeds up after half of the 5 seconds. A call fails after 5 seconds of waiting for the lock. If it was already waiting for its turn, one more try can bring that to about 10. A refund, or a settlement whose caller has left, goes on for 60 seconds.

**Settlement errors.** `try_settle` says what to do next:

| Error | State | Caller |
| --- | --- | --- |
| `Busy` | Nothing was written | Keep the hold, answer the client, retry in the background |
| `Unknown` | Perhaps written | The same. Repeating the same amount never charges twice |
| `Refused` | The ledger's records don't allow it | Stop. The hold needs reconciliation |

Python today answers 500 here, after the provider was paid, and a client that retries pays twice.

Create one `SqliteBudget` per file and process, and share it. Two of them would compete for the lock.

**Refusals.** `Exceeded` says why. The reason comes from the same transaction, and requests that fit cost nothing more. `src/running.rs` tells running requests from holds that nobody will free: this process knows its own, others are judged by their age. That is why attempt IDs are UUIDs of version 7, which hold the time. Tables and columns are unchanged, and Python reads the IDs like its own.

## Differences from Python

- Amounts stop at 2^127 - 1 and give `Overflow` beyond that. Python has no limit.
- A grant list with an unpaired surrogate escape is refused as malformed. No request can name such a model.
- Ledgers without an identity can be migrated and reconciled, but not used for new reservations. The Python policy never does that either.
- `MemoryBudget` and the lazy `SQLiteBudget` file are not ported. They were for Python library users.
- 8,192 lookups and new reservations can wait. Python allows 1,024 lookups per worker.

## Dependencies

`rusqlite` (bundled SQLite), `sha2`, `rand` and `tokio` (channels and one timeout) are on the allowed list. `rustix` is an addition: the ownership check needs `geteuid`, and the standard library has no safe call for it.

A panic in an operation callback is caught, so the release profile must not use `panic = "abort"` if that protection is wanted.

## Tests

`cargo test` needs the `fb-rust` image with `PYTHONPATH=/p/src` and takes about two minutes. Longer runs, from `tests/py` after `cargo build --example drive`:

| Command | Checks |
| --- | --- |
| `differential.py SEED ROUNDS` | Random commands on twin files: same answers, rows and schema text |
| `mixed.py DIR SECONDS [MODE]` | Both languages in one ledger, then a model built only from their logs. Repeat with the same directory to continue. `SLOW_SYNC_MS=100 WRITERS=3` imitates a loaded disk |
| `kill.py ledger\|keys MODE [torn]` | Kill at each file operation, recover with either language, reconcile |
| `crash.py ROUNDS` | Kill two busy processes at random moments. Every call they acknowledged must be in the ledger |
| `revoke.py MODE STEPS SEED SECONDS` | Changes are visible at the next lookup in other processes |
