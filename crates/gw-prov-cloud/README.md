# gw-prov-cloud

Chat translators for AWS Bedrock Converse, Azure OpenAI, Azure AI Foundry and Cohere v2, buffered and streaming. No I/O. [INTERFACE_NOTES.md](INTERFACE_NOTES.md) says what callers must know. **Foundry can't authenticate until note 1 is resolved.**

```rust
let mut table = Registry::new();
assert!(gw_prov_cloud::register(&mut table));
```

## How it works

- `request.rs` drops unset options, cleans messages that came from an SDK, and sizes the request.
- `node.rs` is a JSON tree of source slices. Whatever nobody changed is copied, not rebuilt. Plain Azure and Foundry requests are the client's own bytes with one or two edits.
- `bedrock.rs`, `azure.rs`, `foundry.rs` and `cohere.rs` check and translate requests and buffered replies. Every refusal happens before anything is sent.
- `bedrock_stream.rs` reads AWS event messages, framed by `frames.rs`. Both checksums are verified before a message is used.
- `tools.rs` and `pattern.rs` remove schema patterns that Python's `re` can't compile, as LiteLLM does.

## Differences from Python

| Input | Python | Here |
| --- | --- | --- |
| Events before a bad one in the same read | Lost | Delivered, so the result doesn't depend on the cut |
| JSON deeper than 512 levels, tool arguments included | Accepted up to about the recursion limit | Refused |
| Usage above `u64::MAX` | Charged | Passed on, but proves nothing. The hold stays pending |
| Output limit times choices above `u64::MAX` | Exact | `u64::MAX` |
| Buffered reply in UTF-16 or UTF-32 | Decoded | 502 |
| Unpaired surrogate in a provider's error text | Escaped, or a crash | U+FFFD |
| AWS headers that overrun their block, with right checksums | Value cut short | 502 |
| Order of Cohere's sampling fields | Changes from process to process | Fixed |
| `\N{NAME}` in a schema pattern | Checked against the Unicode names | Any plausible name is accepted |

## Dependencies

| Crate | Why |
| --- | --- |
| `gw-types`, `gw-wire`, `gw-size` | Interfaces, SSE framing and usage proof, sizes |
| `bytes` | The interface's buffer type |
| `crc32fast` | AWS checksums with hardware instructions |
| `simdutf8` | Fast UTF-8 check of whole bodies |
| `rand` | Completion IDs |

`gw-golden` and `serde_json` are used by tests only.

## Tests

```sh
cargo test                                                    # units, rules, golden corpus
PYTHONPATH=/p/src:/deps cargo test --test python -- --ignored # 30,000 generated cases against Python
```

The second needs the `fb-rust` image with the volume `fb-golden-deps` at `/deps` for botocore. `P20_COUNT` and `P20_SEED` change the cases. Each stream is replayed whole, in single bytes and at random cuts.

```sh
python tests/bench.py write /tmp/b && python tests/bench.py run /tmp/b
cargo run --release --example bench /tmp/b
```
