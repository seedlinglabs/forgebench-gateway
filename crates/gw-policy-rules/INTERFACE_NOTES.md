# Notes on INTERFACES.md from P12

Shared types come from `gw-types`. `gw_policy_rules::types` re-exports them for crates that already use that path.

## Requested changes

1. **`TokenUsage` can't price every Anthropic cache write.** Writes for 5 minutes and for an hour have different
   prices, and it has one count for both. Please add `cache_write_long: Option<u64>`. Until then,
   `MessagesRates` leaves such holds pending when it only gets a `Proof`. `TextPrice::settle` takes the raw
   evidence and charges them. No policy file can select `MessagesRates` today (D11).
2. **`gw_types::PoolRefusal` lacks two cases**, so `Pool` returns this crate's own `PoolRefusal`:
   `RequestTooLarge { input_limited }`, because Python has two messages, and `MissingEstimate`, for a caller that
   left out `tokens` or `input`. Please adopt it, or delete the shared one.
3. **There are two `Evidence` types.** The one in `gw-types` counts sends and replies. The one here also ties the
   ID to a budget attempt, checks the endpoint and handles stream checkpoints. If P04 fills the shared one, it
   should pass it the result of `request_id_of`, which makes the same checks.
4. **`Route::Pool` needs the targets too:** `Pool { config: PoolConfig, targets: Vec<Target> }`. `PoolConfig`
   holds only rules. `group.members[lease.index()]` is the position in `targets`.

## Differences from the sketch

- `Lease::index()` is a method. A public field could be changed, and the wrong replica would be released.
- Ask `tpm_limited()` and `input_limited()` which estimates `acquire` needs.
- `PoolRefusal` gives `status`, `code`, `message` and `retry_after`.

## What callers must do

- **P05, P13, P15 to P21:** build `Proof` with `text_proof`, `embedding_proof` or `speech_proof`. They hold
  the checks that Python makes at settlement. Python sets `messages_evidence` and `responses_evidence` in
  `execution.py`, which belongs to P13.
- **P04:** call `Evidence::sent` before the first byte of each possible transmission. A connection that failed
  before any byte must not count, or a later valid ID is lost. Pass every credential of the attempt to `observe`.
- **P13:** `take_checkpoint` gives the ID to save before a stream starts. Limit that save to 0.1 seconds. The
  approved release for connections that never sent a byte is separate from `local_refusal`: use `Proof::Unsent`.
- **P07:** `PromptBound::has_media` covers images, PDF pages, audio input and spoken replies. `cache_writes`
  alone does not refuse a flat price in Python, although the comment on `PromptBound` says so.
- **P07 or P13:** the output limit times the choice count can exceed `u64`. Saturate `requested_output`. The
  result is the same, because such a hold is refused unless output is free.
- **P06:** parses deployments, prices and tag grants. Weight defaults to 1, except for `simple_shuffle`, where
  a missing weight stays `None`. It also checks that `retry_on_429` is only used with OpenAI or Anthropic.
  Refuse prices above `u128`, limits above `u64` and `order` outside `i64`. Python has no such bounds.
- **P25:** the 16 KiB limit, the query check and the generic 400 of `/v1/cost/estimate`.

## Known differences from Python

| Case | Python | Here |
| --- | --- | --- |
| Hold above 2^128 - 1 | Reserves it, then the cap refuses | 429 `insufficient_quota` at once |
| Charge above 2^128 - 1 | Charges it | Hold stays pending |
| Provider counter above 2^64 - 1 | Charges it | Hold stays pending |
| Delay after a retry finds no second replica | Can be negative, never shown | Zero |
