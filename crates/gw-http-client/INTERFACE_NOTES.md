# Notes for the owners of gw-types and P13

1. **Pinned address.** `Outbound` has no field for it. Python passes `pin` for registered customer endpoints. `Client::send_pinned` exists meanwhile. Proposal: `Outbound.pin: Option<IpAddr>`.
2. **`stream_idle` also says whether the call streams.** `None` is buffered: the deadline covers the whole body, and an error body that breaks off is a transport error. P13 must pass `Some(target.timeout)` for a stream when no idle limit is configured (`standalone_attempt.py:120-132`).
3. **First translated output.** Python's deadline runs until the translator produced something. This client can only see the first raw chunk. P13 should keep its own `timeout_at(cx.deadline, ...)` until the first output.
4. **Azure replicas.** `send` ignores `target.replicas`, because one `Outbound` has one URL. P13 can loop over them while the error has `Sent::No`. Python doesn't move on after a pool timeout: the message then starts with `PoolTimeout`.
5. **Broken 2xx replies** are `ReplyRejected` with status 502. Python has no status there and sets `reply_rejected`. Both render as 502 with `x-should-retry: false`.
6. **Other methods.** Files, batches and stored responses (P26 to P28) need GET and DELETE. Proposal: `Outbound.method`. Only POST is sent now.
7. **`mask` and `stream_error`** are needed by translators, which may not depend on this crate. Proposal: move `errors.rs` to `gw-types` or `gw-wire`.
8. **Additional CA.** `Trust::add_pem` has no setting yet. P06 decides its name.
9. **Crate name.** INTERFACES.md has one `gw-http`. This is its client half.
