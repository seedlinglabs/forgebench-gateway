# Interface notes

Nothing here blocks another package. Each item needs a decision by the owner of `gw-types` or the caller.

1. **`Call.units` is a `u64`, but audio seconds have fractions.** Python holds `12.345` seconds. `Seconds::millis` gives the exact value. Rounding up to whole seconds would hold more than Python does. Suggestion: count `AudioSeconds` in thousandths.
2. **`PromptBound` in `gw-types` can't answer `for_model`.** Python resolves the ceiling per model, because each provider prices images, PDFs and sound differently. `gw_size::Bound` keeps what that needs, and `PromptBound::from(&bound)` gives the short form. Callers that need the ceiling (stored Responses, P26) should keep the `Bound`.
3. **The Messages and Responses views belong to `gw-wire`.** `token_sizes` takes the view, as in Python. `scan_request(_, Api::Messages)` has the Messages view built in, for plain requests only.
4. **`scan_request` parses by itself.** It is a complete strict pass that returns the top-level spans, so a request it accepts needs no other parse before splicing. If P01 would rather keep one scanner, the counting is `Acc` and `Scanner::string` in `src/scan.rs`.
