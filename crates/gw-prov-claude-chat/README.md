# gw-prov-claude-chat

OpenAI Chat in and out, for three kinds of provider:

| Type | Family | Models | Format on the wire |
| --- | --- | --- | --- |
| `AnthropicChat` | `anthropic` | Claude | Anthropic Messages |
| `VertexChat` | `vertex` | Claude | Anthropic Messages, inside Vertex URLs |
| `VertexChat` | `vertex` | Mistral and 25 open models | Chat |

`VertexChat::new` takes the Gemini translator as an option. It checks the project, location and
token first, and then passes requests for Gemini models on.

## What is supported

| | Anthropic | Claude on Vertex | Partners |
| --- | --- | --- | --- |
| Text, system text, tool calls and results | yes | yes | yes, tools for 7 models |
| Images, PDFs | yes | refused | refused |
| Strict tools, JSON schema output | catalog models | refused | refused |
| `cache_control` on messages or tools | refused | refused | refused; removed inside tool schemas |
| Thinking in replies | checked, then left out | an error | `reasoning` is copied to `reasoning_content` |
| Thinking in requests | refused | refused | refused |
| Verified usage of a stream | yes, with cache tokens | yes | never, so the hold stays |

These are Python's rules, not new ones.

## Rules worth knowing

- A request value that nobody changed is copied from the client's text. Escapes and spacing can
  therefore differ from what Python sends, the JSON value can't.
- `StreamStage::feed` can write output **and** return an error. Forward the output first. **Python
  drops good events that share a network read with a bad one, so its output depends on how the
  network cut the stream. Here the good events always go out.** No charge depends on it: a failed
  stream proves no usage either way.
- An unterminated last event is read, but its counters prove nothing.
- `finish` leaves the output untouched when it fails.
- An error can carry `Proof::Final`: the reply was complete and billed, but holds text that UTF-8
  can't carry.
- The usage event is always written unless the client set `include_usage` to false. Hiding it from
  clients that didn't ask is the pipeline's stage 4.

## Differences from Python

| Input | Python | Here |
| --- | --- | --- |
| Request that the provider can't serve | Refused after admission | Refused before, as ruled |
| Nesting beyond 512 levels, repeated names in a request | Accepted | Refused, as ruled |
| Counters whose sum passes 64 bits | Charged | Shown to the client, but no proof. The hold stays |
| Output limit beyond 64 bits | Kept | `requested_output` is `u64::MAX`. The provider gets the original |
| Reply in UTF-16 or UTF-32 | Decoded | 502 |
| Reply that makes Python crash | 500 | 502 |
| `\N{NAME}` with an unknown name in a schema pattern | Pattern removed | Kept |

## Tests

```sh
./all.sh 20000 1          # lints, unit tests, fixtures, golden cases, 20,000 generated calls
./run.sh NAME COMMAND     # anything else in the build container
```

- `tests/golden.rs` replays `../gw-golden/corpus`, whole, in single bytes and at 20 random splits.
- `src/fixtures.rs` runs the recorded cases in `../../../blood/translate/fixtures`.
- `tools/differential.py` sends generated and damaged calls through Python's `native.invoke` and
  through this crate, and compares the provider request, the admission call, the reply and the proof.
- `examples/bench.rs` and `tools/bench.py` time the same work in both languages.

`src/tables.rs` comes from `tools/tables.py`.

## Dependencies

`gw-types`, `gw-size` (estimates), `gw-wire` (event framing, proof rules), `bytes`, and `memchr`,
which finds the end of long strings with vector instructions.
