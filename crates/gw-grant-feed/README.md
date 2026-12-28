# gw-grant-feed

Client grants that a trusted control plane keeps current over a private listener. A request looks up its key in memory, and a revocation counts from the moment the control plane has its answer.

**Off by default.** Without `FORGEBENCH_GATEWAY_GRANT_FEED` nothing here runs, and the standalone gateway keeps its token or key database.

| Item | Purpose |
| --- | --- |
| `Grants` | The `KeyStore` for requests. It takes the place of `LeasedKeys` in gw-store-sqlite, which has no changes and can free a million keys on a request's thread |
| `Feed`, `Running` | The listener, on a thread of its own |
| `client/grant_feed.py` | The publisher for the control plane: one file, standard library, Python 3.11 or later |

## Settings

Set `"key_source": "external"` in the policy, without `key_db`.

| Variable | Value |
| --- | --- |
| `FORGEBENCH_GATEWAY_GRANT_FEED` | `unix:/absolute/path` in a directory of mode 0700, or `IP:PORT` |
| `..._GRANT_FEED_TOKEN` | At least 32 characters. Required for `IP:PORT`. Never valid as a client key |
| `..._GRANT_FEED_TLS_CERT`, `..._TLS_KEY` | Required outside loopback |
| `FORGEBENCH_GATEWAY_GRANT_LEASE_S` | 1 to 3600, default 30 |

No other user may be able to write to a directory above the socket, unless it has the sticky bit. On a Unix socket the kernel must also report this process's own user. Give each gateway process its own socket path, also during a rolling restart: a second process refuses to start on a path in use.

**Whoever can write here can grant access to anyone.** Protect the socket or the token like the provider keys.

**Prefer the Unix socket.** On plain loopback, any local user can take the port while the gateway is down. It then gets the token and can answer that a revocation is confirmed. The client refuses `http://` unless it is told `plain_loopback=True`.

## Wire format

HTTP/1.1, one request per connection, `content-length` required, path `/v1/grants`.

| Request | Body |
| --- | --- |
| `GET` | None. Returns the status |
| `PUT` | A snapshot: `{"revision": 41, "issued_at": 1798452000, "grants": [GRANT, ...]}` as in the guide |
| `PATCH` | A change: `{"base": 41, "revision": 42, "issued_at": ..., "add": [GRANT], "change": [GRANT], "revoke": ["64 hex digits"]}`. Lists may be missing. With none, it renews the lease |

```json
{"digest": "64 hex digits", "client_id": "acme", "models": ["chat"], "operations": ["/v1/chat/completions"], "expires_at": null}
```

Every answer has the status: `state`, `revision`, `issued_at`, `expires_at`, `age_seconds`, `count`, `fresh`, `lease_seconds`, `now`. No client, alias or digest is ever in it. A refusal adds `error`, `message` and `snapshot_needed`.

**`state`** is a random name of the process plus the number of messages it has applied. `PUT` and `PATCH` must send it in `if-match`, and **the publisher must have learned it before it began to read its database**. This one rule covers replays, reordering, two publishers and restarts without trusting any clock: if something was applied after the read began, the message is refused.

| Status | `error` | Meaning |
| --- | --- | --- |
| 200 | | Every later lookup sees it. `"applied": false`: this exact change was the last one applied, and its first answer got lost |
| 400 | `invalid`, `request` | Nothing was applied. The text never repeats what was sent |
| 401 | `token` | |
| 409 | `gap`, `revision`, `mismatch`, `empty` | Send a snapshot |
| 409 | `future`, `too_old` | `issued_at` is ahead of this clock, or its lease is over |
| 412, 428 | `state` | Something came between, or `if-match` is missing. Read again and send a snapshot |
| 408, 413, 503 | `timeout`, `too_large`, `busy` | |

Limits: 1 GiB and 2,000,000 grants in a snapshot, 16 MiB in a change, 5 seconds between pieces, 120 seconds for a body.

## Rules

- **A lease** ends `lease_seconds` after `issued_at` on the wall clock, or after the same time on the steady clock, whichever comes first. Then every request gets 503 and readiness is off. A change or a snapshot starts a new one.
- **An unknown field in a grant is refused.** It could be a limit that this gateway would not enforce.
- **Revoking a digest that has no grant is fine** and is counted in `absent`. Adding one that is there, or changing one that isn't, means that the two sides have parted.
- **Admitted requests finish.** The gateway looks a key up at the headers and again after the upload. A request past the second look goes on, also after the revocation is confirmed.

Differences from `LeasedClientKeys`: a snapshot that is already too old is refused and doesn't end a good lease. A repeated digest or unknown field is refused. Everything else agrees in a random comparison (`tests/python.rs`).

## Several gateways

The control plane sends to each gateway. A revocation holds everywhere when each one is in one of two states:

1. **Confirmed:** it answered 200, or its status shows a revision at or above the one of the revocation.
2. **Lapsed:** `lease_seconds` plus a margin for clocks have passed since anything older was last sent to it. It refuses everything by then, reachable or not.

A gateway that nobody sends to has no lease, so none can be forgotten. After a restart of the control plane, count from that restart, because its predecessor could have sent something just before. `Publisher.wait` does all of this, and `report.done` is the answer.

This needs **one counter in the database** for changes and renewals, with `base` taken from it. Otherwise an old publisher could renew a gateway without knowing of the revocation.

## How it works

- 4,096 sorted parts by the first bits of the digest. A change copies the parts it touches, about 250 grants each for a million keys, and then exchanges pointers under the lock.
- Lookups copy a few pointers under that lock and keep no share in the table, so no request ever frees an old one.
- The writer tries for the lock before it sleeps for it. A sleeping writer makes all requests behind it wait until it wakes.
- Snapshots are parsed while they arrive, on a thread with the lowest priority. The text is never in memory as a whole.
- Connections that have shown no token are limited to 64. One more closes the oldest, so a crowd can't keep the control plane out.

## Dependencies

`serde` and `serde_json` are used for typed messages only: they keep no unknown member and reject a repeated field. `httparse`, `tokio`, `tokio-rustls`, `rustls`, `sha2`, `rand`, `rustix` and `bytes` are in use elsewhere in the gateway.

## Tests

`./run.sh cargo test`, without a network. `client/`: `python3 -m unittest test_grant_feed`. With a lab build of gw-server: `tests/py/end_to_end.py BINARY SECONDS`. Sizes and times: `cargo run --release --example measure -- 1000 100000 1000000`.
