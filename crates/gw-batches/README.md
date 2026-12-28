# gw-batches

Files and batches for clients of a gateway, each owned by one client key. Replaces `providers/standalone_batches.py`, `standalone_batch_jobs.py`, `batch_*.py`, `gateway_core/batch_store.py` and `reconcile_batches.py`. Both languages can use one database at the same time.

The batch mode with one shared provider key (`batch_routes.py`) is not ported, by ruling D5.

| Module | Content |
| --- | --- |
| `files` | P27: file records, upload checks and rewriting, the provider's Files API |
| `batches` | P28: job records and phases, prices, the provider's evidence, results, settlement |
| `ledger`, `fernet`, `store` | Encrypted tables in the spend database |
| `service` | The routes. `Batches::serve` answers one request, `Batches::poll` settles in the background |
| `reconcile` | Commands for an operator |

## Use

```rust,ignore
let store = Arc::new(BatchStore::open(&budget_path, &ledger_id, key)?);
let batches = Batches::new(settings, Stores { store, keys, budget, minutes, http })?;
tokio::spawn({ let b = batches.clone(); async move { b.poll().await } });
// At the end, before the budget closes: batches.stop(); batches.idle().await;
// Per request, after authentication, the grant for `action.operation()` and the client's slot:
let reply = batches.serve(Request { action, query, headers }, &caller, &mut body).await;
```

Keep the `Reply` until its body is written. It counts the memory of a download.

## Money

1. The whole batch is held before anything is sent: the estimated input of every line and the most output each line allows. Prices are fixed then and stored with the job.
2. The job and its hold are written in one transaction. Then the one submission is claimed in a second one. Only the process that made the claim sends the POST.
3. The provider's final answer is stored first. Then its result files are downloaded and checked line by line. Only lines that provably succeeded are charged.
4. The charge, the result files and the end of the job are written in one transaction, if nobody else changed the job. So two processes can't charge twice.

Partial, expired, cancelled and failed batches go the same way. Missing, repeated or contradictory evidence keeps the hold, and each poll tries again.

`batches/mod.rs` says what each phase means after a crash.

## Memory

| What | Limit |
| --- | --- |
| Upload | 4 MiB. 4 at a time for one client, 32 for all |
| Requests at work | 2 for one client, 16 for all, plus the poller |
| Result file | 50 MiB. Settlement holds it once, a download twice |
| Result files in memory | 100 MiB for one client, then 429. 384 MiB for all, then 503 |

A result of 45 MiB raised the memory of the test driver by 48 MiB at settlement.

## Differences from Python

| Case | Python | Here |
| --- | --- | --- |
| Submission, cancel or deletion failed before a byte left | Stays claimed, money held | Undone, money returned (ruling 9.4) |
| Many requests at once | Two at work for all clients together, body included. The rest wait without a limit | Two for each client, 16 for all. A wait ends after a minute or the provider's timeout, whichever is longer, with 429 (own) or 503 (all). Nothing was sent then |
| Submission without a confirmed answer | Not logged | One line with the attempt ID and the status, also if the process stops meanwhile |
| Client leaves during a request | Cancelled, and undone if nothing was sent | Runs to its end |
| Crash between claim and POST | No command returns the money | `abandon`, with the operator's evidence, once the claim is older than any POST can be |
| Deletion without an answer | The file stays hidden for good | `deletes` asks the provider |
| Reply body that takes too long | 503 | 502 if the provider client reports it as a rejected reply |
| Deletion that times out | 504 or 502 | 503 |
| JSON nested more than 512 levels | About 1,000 | Refused |

## Tests

```sh
./run.sh cargo test --features oracle       # about two minutes
./run.sh cargo build --features oracle --example drive
./run.sh python3 tests/py/checks.py SEED SECONDS
./run.sh python3 tests/py/routes.py twin|shared SEED ROUNDS
./run.sh python3 tests/py/race.py SEED SECONDS
./run.sh python3 tests/py/kill.py [FROM TO] [torn]
```

| Script | Shows |
| --- | --- |
| `checks.py` | Each check on its own with damaged input: same decision and same text as Python |
| `routes.py twin` | Random requests on two installations: same answers, provider calls and rows, envelopes included |
| `routes.py shared` | Both languages take turns on one installation. The spend is recomputed from the provider's files |
| `race.py` | Two native processes and one Python process do the same thing at the same moment |
| `kill.py` | Killed at each file, lock and network operation, then recovered and reconciled |
| `cases.py` | Isolation, privacy, lost answers, revoked keys, upgrades, damaged rows, a full batch |
| `real.py` | The envelopes with the real `cryptography` package. The build image lacks it and uses `shim/` |

`provider.py` is the fake provider. No real one was used.

## Dependencies

`aes`, `cbc`, `hmac`, `sha2` and `base64` (all RustCrypto or marshallpierce, MIT or Apache-2.0) make Fernet tokens. No maintained Fernet crate works without OpenSSL. `rusqlite`, `tokio`, `bytes` and `rand` are on the project's list. The feature `oracle` is for tests only.
