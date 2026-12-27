# Notes on INTERFACES.md

1. **`Call.units` holds whole numbers, but seconds have fractions.** Python reserves `0.1` seconds. Here `Call` has them rounded up, and `quantity()` returns the exact text. No price for seconds exists, so no money depends on it.
   **Proposed change:** [call-units.patch](call-units.patch). Python rounds every length to three decimals, so thousandths of a second are exact and stay a `u64`. `UnitKind::AudioSeconds` becomes `AudioMillis`. The new name makes every place that reads seconds fail to compile instead of being wrong by a thousand. `UnitKind::decimal` prints the quantity in seconds. The patch also changes this crate and the tests of `gw-golden`, `gw-server` and `gw-attempts`. Apply it from the `native` folder with `git apply`. The parts for `gw-types`, `gw-golden` and this crate passed their tests on a copy. The two one-line changes in `gw-server` and `gw-attempts` have not been compiled.
2. **`BufferedReply.mime` is `&'static str`, but a speech provider chooses its audio type.** Common types are constants. Up to 64 other well-formed names are kept for the life of the process. Any more, and names that aren't a token by RFC 9110, become `application/octet-stream`. `Cow<'static, str>` would remove this.
3. **A translator can't see whether calls are metered.** Python skips the size check without a budget, minute limit or hook. `Settings::metered` tells this crate at startup.
4. **`Upload` loses the order of fields and files.** It decides which of two errors an image edit reports. `upload::images` walks the body again when a form is bad. An order in `Upload` would be simpler.
5. **413 from `prepare`.** The trait says every error is a 400. "Audio too long" and files that are too large are 413 in Python and here, with `Sent::No`.
6. **Refused replies have no `x-should-retry` header in Python,** although they may be billed. `ErrorKind::ReplyRejected` would add it, so this crate builds a `Transport` error with status 502. Adding the header would be safer for clients and needs a ruling.
7. **For the pipeline (P14):** `openai` search models are refused on these routes by Python's `_validated_handler`. That check needs the catalog and isn't here. Neither is Groq's list of models.

## Differences from Python

| Case | Python | Here |
| --- | --- | --- |
| The provider can't serve the request | Admitted first, uses up one request of the minute limit | Refused before (ruling in PORT_MAP.md section 5) |
| A file over 25 or 50 MiB inside an allowed upload | 413 after admission, and the hold stays pending | 413 before anything is held |
| Reply with `NaN`, an unpaired surrogate, a byte order mark, UTF-16 or more than 512 levels | Accepted, unless such a value reaches the client | 502, hold stays pending (rule of `gw-json`) |
| Numbers in replies | Printed again: `1.10` becomes `1.1` | Kept as the provider wrote them |
| A speech reply whose type starts with `audio/` but isn't a media type, such as `audio/x"><script>` | Passed on to the client | The audio goes out as `application/octet-stream`, at the same charge |
