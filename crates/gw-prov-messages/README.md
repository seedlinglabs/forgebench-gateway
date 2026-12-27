# gw-prov-messages

Anthropic Messages in its own format, for Anthropic (`anthropic`) and for operator-run servers (`anthropic_compatible`), and the tool permission checks on Messages and Chat replies.

`register` adds three pairs to a `Registry`. The rest are functions that the pipeline calls:

| Step | Function |
| --- | --- |
| Before the idempotency claim | `require_customer_messages`, `require_plain_messages` |
| Tool check on a Messages request | `request_tools` |
| Tool check on a reply | `check_messages_reply`, `check_count_reply`, `check_chat_reply`, `check_customer_chat_reply` |
| Tool check on a stream | `check_messages_stream`, `check_chat_stream` |
| Pools with `max_input_tokens` | `deployment_input_tokens` |

The crate documentation says how to drive a stream. That order matters for the outcome.

## How it works

- **Requests are always spliced.** The provider gets the client's bytes with another model name. This holds for attachments too. Only the retry without old thinking blocks builds a new body, and it copies what stays as it is.
- **Streams from Anthropic pass through.** Only events up to `message_start` are looked at, to put the alias back. After that, only lines that could report an error are read, to hide keys.
- **One scan sizes a plain request** and answers what else has to be known about its messages.
- **A check owns the way to the client.** The stage before it writes into a private buffer. Only events that passed are written out, from the check's own reading of them.
- What passes keeps only members that the check knows, in Messages and Chat, streamed and buffered. An unknown one could hold a call. A buffered Chat reply is passed on as it is, so there an unknown list or object is refused. The lists are those of Python's `reply_members.py`.

## Differences from Python

| Case | Python | Here |
| --- | --- | --- |
| Error inside a 2xx, buffered or streamed, that quotes a key | Shown | Masked |
| Stream lost within a line that could still become an error | The piece is sent | Left out |
| Token counter or output limit above 64 bits | Exact | Counter: the hold stays pending. Limit: saturated |
| Compatible server sends good events and a bad one in one chunk | Drops the good ones. Before the first byte that is a 502 | Sends the good ones, then the error event. The result no longer depends on chunks |
| Blocked reply that also holds NaN or half a surrogate pair | "Tool response not permitted" | "Upstream response could not be encoded as JSON". Both are 502 |
| Checked stream lost before its first event | 200 with an error event | 502 |
| Buffered Chat reply with a repeated member, on an alias with a tool list | Last value counts | Blocked |
| Checked Messages reply with a member the check doesn't know | Kept until `reply_members.py` lands, then left out | Left out |
| Checked Messages reply where a text is not a string | The same, then 502 | 502 |
| Buffered checked Chat reply with an unknown list or object | Kept, then left out | Blocked |
| Buffered checked Chat reply with another unknown member | Kept, then left out | Kept |
| Buffered checked Chat reply, extra member of a call | OpenAI and Azure: left out. Anthropic and Gemini: kept | Blocked. A call may have only `provider_specific_fields` with a text `thought_signature`, from the Gemini adapter |
| Reply nested deeper than 512 levels | Accepted | 502 |

## Dependencies

`bytes`, `memchr`, and the gateway's own `gw-types`, `gw-wire`, `gw-size` and `gw-policy-rules`. Tests add `gw-golden`, `serde_json` and `gw-http-client`, for its error function. `src/unprintable.rs` is a copy of the generated table in `gw-policy-rules`, which doesn't export it.

## Tests

```sh
cargo test                              # unit tests, recorded cases, marked blocked calls
P16_SKIPPED=1 cargo test --test golden -- --nocapture       # lists the skipped cases
cargo build --release --examples
export PYTHONPATH=/p/wt-tool-holes     # or /p/src, without reply_members.py
python3 tests/py/differential.py /target/release/examples/oracle SEED COUNT    # add -v for the inputs
python3 tests/py/bench.py /tmp/b && /target/release/examples/bench /tmp/b
```

Seven recorded cases differ, see `known` in `tests/golden.rs`: one counter above 64 bits, and six streams where Python's answer depends on how the bytes arrive. Cut into events, Python gives the same as this crate for all six. Five collected cases lack the reply to Python's last call. What comes before it is compared.
