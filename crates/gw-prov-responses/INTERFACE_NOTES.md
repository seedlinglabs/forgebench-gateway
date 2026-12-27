# Notes on INTERFACES.md

The first two must be settled before production.

1. **HTTP errors can leak encrypted reasoning.** OpenAI quotes what it can't decrypt, and the provider client builds that error without knowing which text is secret. Python replaces the message (`response_compaction.withhold_http_error`). No trait lets a translator do that. Add to `Translator`:

   ```rust
   /// Clean an error of the provider client before anyone sees it. `sent` is the refused body.
   fn withhold(&self, error: GatewayError, _sent: &[u8]) -> GatewayError { error }
   ```

   `Responses::withhold` already has this signature. Until the trait has it, P13 must call it directly, before the error is logged.
2. **`Prepared` can't name the secrets to mask.** Azure masks the resource and deployment too, a customer endpoint its host and model. P13 must put `Responses::secrets(target)` into `AttemptCx.secrets`. Better: a `secrets` field in `Prepared`.
3. **A broken stream has no outcome.** `StreamStage::finish` runs only after a clean end. Python still charges verified usage that came before a cut (`openai/responses/stream/cut-after-end`). A `UsageObserver` behind the stage gives the right answer, and errors from `feed` and `finish` carry it in `proof`.
4. **`failure` that appends nothing** means: break the connection. Only customer endpoints append an error event, after which the stream ends cleanly.
5. **A reply that can't be written as JSON** (an unpaired surrogate) is a 502 for the client, but Python settles it as complete. `GatewayError` has a `proof` and no `state`. Treat `ReplyRejected` with a final proof as `Complete`.
6. **The cost header needs more than `BufferedReply` has:** whether the reply repeated a key, and whether cached and reasoning counters were consistent.
7. **`full_input` is always set** for requests a pool may send, because `ApiRequest` can't say whether it is needed. It is `None` for reasoning, compacted windows and customer endpoints.

## Left to the pipeline

- Azure and compaction need an exact price: 503 "Text pricing unavailable" before `prepare`.
- `store` must be `false` for Azure and customer endpoints, without a query or replay (`standalone_request_checks.py`).
- Pools refuse compaction, reasoning and file citations (`requires_single_deployment`). The translator accepts reasoning for every OpenAI target, because it can't see that a pool chose it.
- Every error on `/v1/responses/compact` gets `x-should-retry: false`.
- Events before a bad one are in `out` when `feed` fails. Write them first. Then the result doesn't depend on how the stream was cut.
- Python reports an invalid Mantle target or key after admission, this crate before.
