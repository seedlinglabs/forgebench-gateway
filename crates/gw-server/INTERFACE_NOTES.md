# Notes from P14

1. **`ApiRequest` can't say that a Messages client wrote a Chat request.** `CONVERTED` in `translators.rs` marks it with a header name that no client can send, so that `require_preserved` runs after the translator and before admission. A field would be better.
2. **`Translator` gets new methods with defaults.** The wrapper in `translators.rs` must forward each one. It once missed `withhold`, and encrypted reasoning reached the client. A default that is unsafe should not exist.
3. **`gw-store-valkey-limits` has its own copies of the store types.** `valkey.rs` converts them and goes away when it uses `gw-types`.
4. **The runner writes no cost header on a cache hit.** Python sends `x-litellm-response-cost: 0`. `caches.rs` adds it. It belongs in gw-attempts.
5. **Stored responses, files and batches are native** (`managed.rs`). A body for files or batches has 30 seconds, and one more for each 16 KiB that arrived. Only Gemini interactions (D7) and the shared batch project (D5) still go to Python, or answer 503 without it. `tests/py/objects.py` compares both gateways as real processes.
6. **Known difference:** Azure Responses without a price is 503 before 400. No money is involved. `azure/responses/` cases: `field/input-image` and three more, printed by the golden test as `known`.
7. **A cap on the memory of all request bodies together** is still missing.
