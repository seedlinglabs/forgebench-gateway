# Notes for other packages

## Gaps in the shared types

1. **`prepare` can't tell whether a call is metered.** Python refuses a call without a known quantity ("Cannot determine reservation units") only if admission is on, and checks this before the adapter's own rules. Here `Metering` is fixed when the table is built. A gateway where only some callers are metered needs two tables, or a flag in `ApiRequest`. With `Metering::On` everywhere, the only visible loss is OCR of a linked document without `pages`.
2. **`Outcome` has no measured quantity.** Rerank, moderation and OCR have no price a policy can express, so their proof is `Unknown` and the hold stays pending, as in Python. But Python's minute limits still replace the token estimate with the reply's count (`standalone_minute_limits.py:actual_tokens`). P13 can get it from `measure(op, &reply.body)`: use `actual` unless `unverified` is set, and only if the call's unit is tokens.
3. **`BufferedReply` doesn't say whether the provider named the requested model.** Python shares an embedding reply between waiting requests only then (`embedding_model_verified`). The name is gone after translation, so P25 has to call `is_from_model` on the provider's reply.
4. **A reply that fails validation** is `GatewayError::provider(502, ..)`, not `reply_rejected(..)`. Python sends no `x-should-retry` header for these. `reply_rejected` is used only where Python raises `UnusableReply`.
5. `Call::prompt_tokens` repeats a token quantity, so that prompt plus completion is what a minute limit counts. It is 0 for pages.
6. **`rulings.toml` covers early refusals only for priced calls.** `refuse-before-admission` asks for the proof `unsent`. Rerank, moderation and OCR record `unknown` without a price, so `tests/golden.rs` leaves the admission of those refusals out.

## Not here

- Images, speech and audio, also in `unit_execution.py`, belong to P24. `measure` returns no quantity for them.
- The settlement of a cache hit (`local_embedding_tokens`) belongs to P25.
- `isprintable` is now in four crates, each with its own table. `gw-size` could export its version.

## Differences from Python

- Refusals come before admission, by the approved ruling. A refused request uses up nothing.
- `NaN`, `Infinity`, lone surrogate escapes, UTF-16 and UTF-32 in a provider's reply are not JSON here. Python reads them and rejects the reply only if they end up in a checked field or in the client's reply. All shared parsers refuse them.
- Replies nested deeper than 512 levels are refused.
- A verified token count above 64 bits leaves the hold pending. Python would charge it.
- A token ID or index written as `-0` is forwarded as written. Python sends `0`.
