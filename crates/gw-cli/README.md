# gw-cli

Operator commands of the native gateway (package P29). The library has everything. `src/main.rs` is a thin binary without `serve`. The server binary calls `gw_cli::run_process(&Host { serve, demo })` instead.

| Command | Replaces |
| --- | --- |
| `check`, also `--check` | `forgebench-gateway --check` |
| `check --against-python [--python PATH]` | New |
| `keys --db PATH create, list, info, block, unblock, rotate, update, revoke` | `manage_keys` |
| `ledger provision --db PATH` | `provision_budget` |
| `ledger month provision`, `ledger month seal` | `valkey_policy provision`, `seal` |
| `ledger report --namespace NAME --day DAY --daily SCOPE --monthly SCOPE` | `read_calendar_report`, which has no command in Python |
| `ledger sqlite pending, inspect, apply` | `reconcile_policy` |
| `ledger scope inspect, apply` | `reconcile_budget` |
| `ledger stored inspect, apply` | `reconcile_stored` |
| `ledger valkey pending, inspect, apply` | `reconcile_valkey_policy`, allowances included |
| `ledger replay inspect` | `reconcile_idempotency` |
| `ledger slots pending, release` | `reconcile_valkey_slots` |
| `ledger batches inspect, release, bind, refresh, abandon, deletes` | `reconcile_batches`. The last two are new |
| `demo` | `standalone_demo` |
| `health [--address ADDRESS:PORT]` | New. The health check of a container without a shell |
| `version`, also `--version` | New |

JSON input, JSON output, exit codes (0 done, 1 failed, 2 wrong usage) and failure texts are Python's. A new credential goes only into the file given with `--out` (mode 0600).

## Differences from Python

| Case | Python | Here |
| --- | --- | --- |
| Usage and help texts | Name the module. Some repeat the arguments | Name this program and never repeat an argument |
| `check` with Valkey | Doesn't connect | Connects and only reads. Fails if the server, the sign-in, this month's budget or a saved limit policy is wrong |
| `check` with a damaged `idempotency_db` | Passes, then requests with a key fail | Fails |
| `check` with a wrong setting and a broken or missing store | May create a ledger first and may name the store first | Names the setting and creates nothing |
| `check` with an unexpected failure | One general text | Says which store or setting |
| `check` with a storage key that isn't the one the ledger was first used with | Refuses with one general text | Names the setting. A ledger without the tables passes, and nothing is created |
| `check` with an unusable `SSL_CERT_FILE` or proxy address | Passes | Fails |
| `check` with `client_concurrency_dir` | Pins the policy in the directory | Reads it and prints a notice (PORT_MAP D6) |
| Amounts of 2^127 or more, JSON with unpaired surrogates, nesting above 512 | Accepted | Refused |
| Non-ASCII digits in `--expires-at`, model names that aren't UTF-8 | Accepted | Refused |

`check --against-python` compares the decision, the reason, aliases with their models, and the fingerprints for shared minutes, slots and replay. It fails if there is no Python gateway to compare with. The Python side opens its stores as its own `--check` does.

## Not covered

- `ledger batches` needs the gateway's provider client, so only the server binary runs it (`Host::batches`).
- Without `Host::verify`, `check` says that it didn't look at storage keys. The server binary supplies it. It also covers CA certificates, proxies and vocabularies.
- `demo` runs the real configuration and translator with a mock provider. Until the server passes its application through `Host::demo`, it shows neither HTTP nor admission.

## Tests

`cargo test` in the `fb-rust` image, with `PYTHONPATH` set to the Python gateway. `tests/differential.py` generates command lines, requests and store states, and runs them on twin directories and Valkey databases. One twin sees only Python. On the other, 85% of the commands run in Rust and 15% in Python, so each reads what the other wrote. After each command it compares the exit code, output, file modes, every row and every Valkey key. It runs as an ordinary user, so file modes count.

`GW_CASES` (default 700) sets the cases for each of four sections, `GW_SEED` the sample.

## Dependencies

| Crate | Reason |
| --- | --- |
| `tokio`, `rusqlite`, `base64`, `bytes` | On the common list |
| `getrandom` | New credentials. It reports failure instead of panicking |
| `rustix` | Creates and removes the key file relative to its directory, without unsafe code |
| `caseless`, `unicode-normalization` | Python's `casefold` and NFC, to keep the key file off the registry's side files on file systems that ignore case |
| `gw-prov-openai` | The translator behind `demo::Direct`. Remove it with `Direct` once the server supplies the application |
