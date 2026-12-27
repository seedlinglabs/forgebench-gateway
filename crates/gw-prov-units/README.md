# gw-prov-units

Embeddings, rerank, moderation and OCR translators (package P23). Bytes in, bytes out, no I/O.

| Route | Families |
| --- | --- |
| Embeddings | `openai`, `openrouter`, `mistral`, `azure`, `cohere`, `voyage`, `gemini`, `vertex`, `deepinfra`, `fireworks_ai`, `jina_ai`, `together_ai`, `openai_compatible_embeddings` |
| Rerank | `cohere`, `voyage`, `jina_ai`, `fireworks_ai` |
| Moderation | `openai`, `mistral` |
| OCR | `mistral` |

`register(&mut table, metering)` fills the shared `Registry`. `measure(op, body)` reads the counters of a finished reply. `cache_key` is the embedding cache's key. `is_from_model` tells whether an OpenAI reply may be shared between waiting requests.

- A request in the provider's own format is the client's text with small edits. Others are built from spans of it.
- A vector is checked and copied as text, never parsed and printed again. The exception is base64 from Gemini and Vertex, which send lists: those numbers are rounded to 32 bits, as in Python.
- `node.rs` walks JSON that already passed `gw_types::JsonText`, so a reply with a million numbers needs no tree.

## Tests

`./run.sh NAME COMMAND` runs a command in the build container.

- `tests/golden.rs` replays this crate's part of the golden corpus.
- `tests/python.rs` compares with the Python adapters on random and damaged input from `tests/oracle.py`. `UNITS_SEED` and `UNITS_CASES` choose which and how many.
- `tests/speed.py` and `examples/speed.rs` time the same calls in both languages.
- `tests/printable.py` writes `src/unprintable.rs`.

## Dependencies

`gw-types` and `gw-size` for the shared types and estimates, `bytes` for bodies, `base64` for vectors, `memchr` for the JSON walk, `rand` for the ID of a rerank reply without one, `sha2` for the cache key.
