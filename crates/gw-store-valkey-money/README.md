# gw-store-valkey-money

Shared spending limits in Valkey for the native gateway (P08). It replaces `valkey_budget`, `valkey_allowance`, `valkey_pipeline`, `valkey_report` and the budget half of `valkey_policy`. Python and Rust can use one ledger at the same time and settle each other's holds.

| Item | Use |
| --- | --- |
| `Endpoint`, `Client` | One pipelined connection, or up to `with_connections(n)`: TCP, TLS or Unix socket, user, password, database number |
| `ValkeyBudgets` | `gw_types::BudgetStore` for all clients. `buffered()` gives the view that may use allowances |
| `CalendarBudget` | One client's budgets: `reserve`, `settle`, `inspect`, `correlate`, `inspect_request`, `snapshots` |
| `AllowanceBudget` | The same calls, answered from a short-lived shared reservation when possible |
| `provision_month`, `seal_month`, `read_calendar_report` | For P29's commands |
| `Script::eval` | Runs any other script on the same connections, for P09's stores |

## Rules

- A script is sent again only after `NOSCRIPT`, which proves that it did not run. Any other lost reply is `Unavailable`.
- Connecting and each reply have two seconds. One missed reply fails everything in flight on that connection.
- With several connections, a request takes one on which no reply is due, and another one opens only when there is none. From four due replies on the first connection on, requests stay on it, because batches cost less at high rates. Two unrelated requests on one connection delay each other: Linux keeps back a small write while the one before it is still in the network card's queue (`net.ipv4.tcp_autocorking`, on by default), although `TCP_NODELAY` is set, and Valkey's replies meet the same rule.
- Nothing may rely on the order of two commands unless the first one's reply has arrived. That was already so across a reconnect.
- When a connection fails, the ones that nobody waits for are closed too.
- `budget.lua` and `split.lua` are copies of the Python text. Never edit them alone. A test compares them with Python.
- `refusal.lua` takes the place of the one line in `budget.lua` that refuses, so the native gateway runs a script of its own with the same rules. It adds the reason. Requests that fit run exactly Python's lines.
- `day.lua` takes the place of another line in the same way. It says when only the UTC day in a new ID is wrong, with the store's clock. `gw-attempts` then asks once more with an ID of that day.
- `watch.lua` keeps notes about running holds in keys of its own, see `src/running.rs`. It never writes to the ledger.
- Allowances follow `opt6/allowance` (commit 4a58500): an overrun splits the allowance in one atomic step that no limit can refuse.
- Call `BudgetStore::close` before `Client::close`. Otherwise open allowances stay pending.
- `reserve`, `settle` and `correlate` need a Tokio runtime with time enabled.

- Every TLS connection checks the certificate in full. Session resumption is off, because `rustls` doesn't check again when it resumes: a server that can resume an earlier session, which was fully checked, stayed accepted on a reconnect after its certificate had expired or changed. A server without such a session was always refused.

## Differences from Python

- TLS checks the host name. redis-py 5.2 doesn't. A `rediss://` URL with an address that isn't in the certificate stops working.
- Host names in the URL must be ASCII, and database numbers must fit in 64 bits.
- A missing script costs one `EVALSHA` and one `EVAL`. Python's bound path sends `EVALSHA` twice first.
- The single-hash ledger (`provision`, `ValkeyBudgetGroup` without a month) is not ported, per D11.
- An allowance whose reservation is cut off by shutdown is logged. Python leaves it pending without a message.

## Dependencies

| Crate | Reason |
| --- | --- |
| `tokio` | Sockets, timers, tasks |
| `rustls` with `aws-lc-rs`, `tokio-rustls` | TLS. `tokio-rustls` is the official adapter for Tokio |
| `rustls-native-certs` | System roots, `SSL_CERT_FILE` and `SSL_CERT_DIR` |
| `sha1` | Script digests |
| `memchr`, `itoa` | Reply lines and numbers on the hot path |
| `rand` | Attempt IDs |
| `rcgen` (tests only) | Certificates |
| `mlua` (tests only) | Runs the real Lua scripts in virtual time |

## Tests

`cargo test` in the `fb-rust` image runs everything. `tests/interop.py` needs `valkey-server`, `gcc`, `openssl` and the Python gateway at `GATEWAY_PYTHON` (default `/p/wt-allowance`). Without them its cases are skipped, unless `INTEROP_REQUIRED` is set.

| Variable | Effect |
| --- | --- |
| `ALLOWANCE_SEEDS`, `ALLOWANCE_FIRST_SEED` | More or other schedules in virtual time |
| `INTEROP_SEED` | Repeat one interop run |

Run one interop case with `cargo test --test interop mixed -- --nocapture`. All of them take about three minutes.
