# gw-wire

Reads what clients and providers send. It has no I/O and no credentials.

| Module | Use it to |
| --- | --- |
| `sse` | Split an event stream, cut anywhere, into complete events. `TailBudget` limits how much of a rejected stream is still read |
| `aws` | Decode AWS binary event streams. Both checksums are verified. `EventStreamDecoder` gives events and turns exceptions into errors. `Messages` gives whole messages with their headers, as Converse needs |
| `text` | Find the end of a string in JSON that was checked before |
| `observe` | Learn how a reply ended and whether its usage may be charged. `UsageObserver` for streams, `buffered` for complete replies |
| `usage` | Normalise Messages, Responses and Gemini counters |
| `contract` | Hold a Chat stream until its first meaningful delta, and reject tool calls nobody asked for |
| `views` | Get the text of a Messages or Responses request for sizing |
| `multipart` | Parse uploads. Files are slices of the body |

## Rules worth knowing

- `Observed::proof()` is the only thing settlement needs. It is `Unknown` unless every rule of the format was kept.
- Call `UsageObserver::end` once, with how the stream ended. `Ending::Broken` is for connection and idle failures, `Ending::Failed` for a stage that refused the stream. They can settle differently. Pass a translator's `Evidence` only after a clean end.
- `UsageObserver::feed` and `observe` must see every event, including those hidden from the client later.
- `EventStreamDecoder::new` takes the secrets of the call, and `AwsError::detail` never shows them. `Messages` knows no secrets: only what looks like a key is hidden there.
- `ReplyContract` judges a whole chunk before any of it is sent. The verdict can therefore depend on how the stream was cut, exactly as in Python. Feed it one event at a time to make it independent of that.

## Differences from Python

| Input | Python | Here |
| --- | --- | --- |
| A counter above `u64::MAX` | Accepted | Not a count. Input, output and total then stay unverified |
| Infinite or NaN counters | Crashes while observing | Not a count |
| Usage nested deeper than 512 levels | Accepted at 3,000 levels, an error at 10,000 | The part below is dropped. Other content may nest without limit |
| AWS events before an error in the same chunk | Dropped | Handed over, so the result doesn't depend on the cut |
| AWS message with malformed headers but right checksums | Crashes, or cuts the value short | 502 |
| Multipart boundary over 256 bytes | Crashes | 400 |
| Multipart with a charset other than UTF-8, ASCII or Latin-1 | Decoded, or read as Latin-1 | 400 |
| `choices` that is a number in a checked stream | Crashes | Ignored |
| UTF-16 or UTF-32 JSON in a checked stream | Decoded | Ignored |

## Dependencies

`gw-types`, `bytes` and `memchr` are on the agreed list. `crc32fast` is not: it verifies AWS checksums with hardware instructions and only depends on `cfg-if`.

## Tests

```sh
cargo test                                      # committed cases
PYTHONPATH=/p/src cargo test --test python      # new cases from Python, plus the golden corpus
cargo run --release --example bench             # nanoseconds per event
```

`tests/oracle.py` generates the cases and says which variables it reads. Every distinct recorded stream is replayed whole, in single bytes and at 20 random sets of cuts. One in 20 is also cut at every position: `GW_WIRE_SHARD=0/1` does that for all of them and takes many minutes. AWS cases need botocore: set `GW_WIRE_BOTOCORE` to a directory that holds it.
