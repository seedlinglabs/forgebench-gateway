# Notes on the shared interfaces

## Blocking

1. **`AuthStyle` has no `api-key: KEY`.** Azure AI Foundry needs it. `foundry.rs` returns `Bearer` for now, in the constant `AUTH`, and **every Foundry call would be refused with 401**. Needed: `AuthStyle::ApiKey` in `gw-types` and one line in `gw-http-client`. Then change `AUTH`, and drop the exception in `tests/common/mod.rs`.

## For the owner of attempts (P13)

2. **Write what `feed` appended before looking at its error.** Events before a bad one are in `out`, so the result doesn't depend on how the stream was cut. `gw_wire::aws` works the same way.
3. **`failure` decides how a broken stream ends.** If it appended something, end the response in order. If it appended nothing, cut the connection. Azure and Foundry clients get an error event for a lost connection. All other breaks are cuts, as in Python. The bytes from `failure` must also pass the usage observer: they turn the state into `failed`.
4. **A rejected reply can be billed.** A complete reply that no JSON text can carry (an unpaired surrogate, NaN) gives "Upstream response could not be encoded as JSON" with `Proof::Final`. Settle with the error's proof. Python records the state `complete` and status 200 here, which `GatewayError` can't say.
5. **Replicas.** `prepare` builds the request for the first Azure resource. `gw_prov_cloud::replica` gives the same request for another one. Both keys are masked in replies.
6. **`Call::full_input`** is always set. It costs nothing without assistant reasoning.

## For the owner of the application (P14)

7. `prepare` also does what `native.py` does around these adapters: it drops unset options, cleans SDK messages, and refuses with "Expected messages" and "Invalid stream option". Doing it earlier too is harmless. It does **not** remove `source` and `trace_id`, and does not convert signed Gemini history.

## Would remove duplicates

8. **`gw_wire::aws`** hides `:content-type`, and maps exceptions to its own statuses and texts. Converse needs the headers. `frames.rs` here is a second decoder until `EventStreamDecoder` can hand out whole messages (headers and payload).
9. **`mask`** is needed by all translators, but lives in `gw-http-client`, to the right of them. `gw-types` or `gw-wire` would be a better home. The same goes for the `isprintable` table (`gw-policy-rules`) and Python's pattern check, which P15 needs too.
10. **`gw_types::JsonText`** shows spans at the top level only, and `provider` refuses replies with unpaired surrogates or NaN that Python accepts and bills. `node.rs` parses again to keep spans at every level.
11. **`gw-golden`**: `bedrock/chat/stream/bad-checksum` has all events in one chunk, so Python drops the good ones. It needs a ruling or a new recording with one event for each chunk.
12. `crc32fast` and `simdutf8` should join the list of allowed dependencies.
