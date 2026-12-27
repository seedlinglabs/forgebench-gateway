# gw-prov-gemini

Chat and embeddings for Gemini on AI Studio (`gemini`), Vertex AI (`vertex`) and Vertex Express (`vertex_express`). Bytes in, bytes out, no I/O. Packages P18 (requests) and P19 (replies).

```rust
let chat = Chat::new(Host::Developer);
let prepared = chat.prepare(&request, &target)?;   // Outbound, Call and the reader for the reply
```

| Module | Holds |
| --- | --- |
| `chat` | Checks, addresses, sizing |
| `request` | Options, tools, response formats. `request::history` for messages and thought signatures, `request::schema` for JSON Schema |
| `reply` | Buffered replies, streams, usage and proof |
| `embeddings` | Both directions of `embedContent`, `batchEmbedContents` and `predict` |
| `export` | Signed history for another provider |
| `json` | A JSON tree that borrows its text and follows Python's rules |

Not here: Interactions (ruling D7 drops them), Google's own `v1beta` client format (P22), Vertex partner models (P17). LiteLLM's mapping of Google Search and similar tools is left out, because the Chat checks refuse every tool that isn't a function before it could run.

## Tests

`cargo test` in the `fb-rust` image with `PYTHONPATH=/p/src`.

- `tests/golden.rs`: every recorded case of the three families, whole, byte by byte and at 20 random splits.
- `tests/python.rs`: generated and mutated inputs through `native.invoke` in Python and through this crate. `GW_SEED` and `GW_DIFF` change the inputs and multiply their number.
- `tests/limits.rs`: hostile input and secrets in errors.
- `examples/bench.py DIR`, then `examples/bench.rs DIR`: speed against Python.

## Known differences from Python

| Input | Python | Here |
| --- | --- | --- |
| A list of types that nests and doubles its properties beyond 10 MB | Runs until memory ends | 400 |
| JSON text in tool arguments or results deeper than 512 levels | Depends on its stack | 400 |
| A request whose size can't be estimated | Unhandled exception | 400 |
| `usageMetadata` as a list of pairs in a stream | Read like an object | 502 |
| NaN in a member of a stream event that is passed on | Sends invalid JSON | 502 |
| A reply in UTF-16 or UTF-32 | Read | 502 |
| Members that move into `anyOf` for a list of types | Random order in each process | Fixed order |

## Dependencies

`memchr` and `simdutf8` for scanning, `base64` for embeddings, `rand` for reply IDs, `bytes` from the interface.
