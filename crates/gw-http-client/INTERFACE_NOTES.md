# Notes for the owners of gw-types and P13

1. **Pinned address.** `Outbound` has no field for it. Python passes `pin` for registered customer endpoints. `Client::send_pinned` exists meanwhile. Proposal: `Outbound.pin: Option<IpAddr>`.
2. **`stream_idle` also says whether the call streams.** `None` is buffered: the deadline covers the whole body, and an error body that breaks off is a transport error. P13 must pass `Some(target.timeout)` for a stream when no idle limit is configured (`standalone_attempt.py:120-132`).
3. **First translated output.** Python's deadline runs until the translator produced something. This client can only see the first raw chunk. P13 should keep its own `timeout_at(cx.deadline, ...)` until the first output.
4. **Azure replicas.** `send` ignores `target.replicas`, because one `Outbound` has one URL. P13 can loop over them while the error has `Sent::No`. Python doesn't move on after a pool timeout: the message then starts with `PoolTimeout`.
5. **Broken 2xx replies** are `ReplyRejected` with status 502. Python has no status there and sets `reply_rejected`. Both render as 502 with `x-should-retry: false`.
6. **Other methods.** `Client::object` sends GET, POST and DELETE. `Outbound` is unchanged.
7. **`mask`** moved to `gw-types`, so translators can use it.
8. **Additional CA.** `Trust::add_pem` has no setting yet. P06 decides its name.
9. **Crate name.** INTERFACES.md has one `gw-http`. This is its client half.
10. **P14: `adapters/managed_http.rs`.** Copy it to `gw-server/src/managed_http.rs` and pass `ManagedHttp::stored(client)` as `Parts.client` and `ManagedHttp::batches(client)` as `Stores.http`. Both can share one `Client`. `PostOnly` in gw-stored-responses can then go.
11. **Known limit: stored responses ignore the configured proxies,** as in Python. Where the only way out is a proxy, they fail with nothing sent. The owner will decide whether that stays. `with_proxies(true)` changes it. Files and batches use the proxies. Python deletes files without one, the adapter doesn't.
