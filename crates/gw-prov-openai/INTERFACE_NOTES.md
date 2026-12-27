# Notes on INTERFACES.md

1. **A reply can be charged and still fail.** Python settles a reply it then can't encode, for example one with half a surrogate pair. The error carries `Proof::Final`. The state of such a call is `Complete` with status 200, not `Failed`. `GatewayError` has no field for that.
2. **An ambiguous reply has no flag in `BufferedReply`.** Python shows no cost header for a reply that repeats a member name. The pipeline can't know. Suggestion: `BufferedReply::ambiguous`.
3. **`Translator::prepare` doesn't know whether a call is metered.** See `searches_the_web`.
4. **`Translator::chat_options` can't say "unknown".** Python answers 400 for `openrouter`, `vultr` and `openai_compatible`. Use `OpenAiChat::known_options`.
5. **`source` and `trace_id`** are dropped here, because `JsonText` can't be edited.
6. **A buffered reply that breaks the contract** carries its usage in `GatewayError::proof`, as Python charges it. Its state is `Failed` with status 502. Don't take it for a complete reply because of its proof.
7. **`openai_compatible`** is in this crate although PORT_MAP.md gives it to P16. Its request rules are those of the other providers. The strict check of its replies (`checked_chat_stream.py`) is left to P16, which can wrap the stage and the buffered body.

# Differences from Python

| Input | Python | Here |
| --- | --- | --- |
| A role, type or choice that is a list or an object where a name belongs | 500 | 400 |
| Output limit times choices beyond 64 bits | Exact | `u64::MAX` |
| Several events in one read, the last one broken | The good ones are lost | They are kept, so the result doesn't depend on the read |
| Pattern with `\N{NAME}` | Looked up | 400 |
| Reply in UTF-16 or UTF-32 | Read | 502 |
| Half a surrogate pair inside `usage` of a complete reply | 502, usage charged | 502, hold stays pending |
| Token counter beyond 64 bits | Charged | Hold stays pending (`gw-wire`) |
| Streamed event that repeats a name and holds NaN or half a surrogate pair | NaN is passed on | The stream breaks off |
| Streamed error whose name holds an escape | Passed on, the stream goes on, usage charged | An error event without keys. The stream ends, hold stays pending |
| Error object with NaN or half a surrogate pair | Shown as Python prints it | Shown as received, keys masked |
| `error` beside choices in a complete reply | Passed on as it is | Keys masked |
| Stream event that isn't a JSON object | Passed on as it is | Keys masked |
| Regex nested about 400 deep | Depends on the stack | Counts as broken |
