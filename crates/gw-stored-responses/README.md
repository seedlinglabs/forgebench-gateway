# gw-stored-responses

Creates, continues, reads and deletes stored OpenAI Responses (package P26). Replaces `standalone_stored.py`, `stored_responses.py`, `stored_history.py`, `stored_functions.py`, `standalone_stored_request.py`, `response_store.py` and the response parts of `resource_ledger.py` and `resource_request.py`. `reconcile_stored.py` is `ledger stored` in `gw-cli`.

A client gets a random handle, `resp_fb_` and 64 digits. The record behind it is encrypted, lives in the budget's SQLite file for 24 hours, and belongs to one generation of one client key. The provider's ID never leaves the gateway. Python and this crate can use one file at the same time.

## Use

```rust
let stored = StoredResponses::open(&ledger, &ledger_id, parts)?;   // blocks for a moment
reserved_digests.insert(stored.credential_digest());               // no client may present this key

// POST /v1/responses, after authentication, grants and the request checks, before idempotency:
match stored.duty(&body) {
    Duty::Serve => stored.create(request, caller, body).await,
    Duty::Refuse(reply) => reply,
    Duty::Pass => /* the ordinary pipeline */,
}
// GET and DELETE /v1/responses/{id}, after authentication and `lacks_team`:
stored.resource(request, caller, id).await

stored.idle().await;                                               // then close the budget store
```

Parse the body of every create with `parse_body` while stored responses are on. Pass the same `SqliteBudget` that ordinary calls use. `StoredResponses` takes its own concurrency slot and minutes, so don't take them before.

`StoredResponses::check` tells `check` whether the key fits the ledger, without writing.

## Money

| Step | Row | Hold | After a crash |
| --- | --- | --- | --- |
| Reserve | `pending` | Held | Nothing was sent. Reconcile at zero |
| Claim | `dispatched` | Held | Perhaps sent. Reconcile with the provider's record |
| Settle | `active` | Charged, in one transaction | Done. Nobody knows the handle, and the row expires |

There is one send, with one connection attempt. A retry by an SDK gets 409, and every answer says `x-should-retry: false`. Requests run on their own task, so a client that leaves changes nothing.

| Ending | Hold | Row |
| --- | --- | --- |
| Accepted reply | Charged | Active |
| Certainly not sent | Released | Removed |
| Incomplete reply, late reply, or access lost during the send, with verified usage | Charged | Removed |
| Anything else | Pending, with the provider's request ID beside it | Stays `dispatched` |

## Who can use a record

Its owner is a fingerprint of the key's ID, its digest, the client and the team. It is computed again before and after each lookup, before the send, after it, and before the answer. A rotated, blocked, changed or expired key has no records. Every refusal is the same 404. An envelope also contains its own row, so it can't be moved to another one.

## Differences from Python

| Case | Python | Here | Why |
| --- | --- | --- | --- |
| Connection failed before any byte | Pending | Released | Rulings 9.4 and 9.5 |
| Text with a key after an escape such as `\n`, or an escaped key | Kept | Hidden or refused | `gw_types::mask` hides more |
| JSON deeper than 512 levels | Accepted | Refused | Ruling 3.5 |
| Damaged base64 in a token | Ignores foreign characters | Refused | Neither side writes them |

There is no cancel route, as in Python. Only foreground responses are stored, so there is nothing to cancel.

## Dependencies

| Crate | Reason |
| --- | --- |
| `aes`, `cbc`, `hmac`, `sha2`, `base64`, `rand` | Fernet and handles. All on the allowed list |
| `rusqlite`, `tokio`, `bytes` | On the allowed list |

## Tests

`./run.sh NAME cargo test` needs the `fb-rust` image. The image has no `cryptography` package, so `tests/py/shim` stands in with OpenSSL. `real.py` checks against the real package.

| Command, from this folder | Shows |
| --- | --- |
| `cargo test --test golden` | 100 recorded sequences, no Python needed. `record.py` records them again |
| `cargo test --test service` | Lost connections, late replies, panics, a locked ledger, clients that leave, strangers, privacy |
| `python3 tests/py/differential.py SEED COUNT` | Random sequences through Python, native, and both in turns on one ledger. Same answers, sends, rows and schema |
| `python3 tests/py/kill.py 1 3000 [torn]` | Kill at each file operation, recover with either language, reconcile. Needs the `gw-cli` binary in `/target/debug` |
| `python3 tests/py/together.py SECONDS` | Both languages at the same moment |
| `tests/py/real.py` | Records exchanged with the real `cryptography` package |
