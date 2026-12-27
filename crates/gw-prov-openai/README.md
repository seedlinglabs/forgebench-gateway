# gw-prov-openai

Chat Completions for `openai`, `openrouter`, `vultr`, `xai`, `groq`, `deepseek`, `mistral`, `moonshot`, `minimax`, `zai`, `nvidia`, `together_ai` and `sarvam`, and for an operator's own server (`openai_compatible`).

```rust
let mut registry = Registry::new();
assert!(gw_prov_openai::register(&mut registry));
```

## How a request is translated

1. `request.rs` applies the provider's rules to the options. They are small, so they are always parsed.
2. `plain.rs` looks at the messages and tools without parsing them. If nothing has to change but roles and `"content":null`, they go out as slices of the client's body.
3. Otherwise `tree.rs` and `history.rs` edit the parsed messages. Only changed messages are written again.

`OpenAiChat::always_parse` switches step 2 off. The tests run everything both ways.

## Replies

`relay.rs` copies compact events after a few searches and reads the others. `reply.rs` handles complete replies. Both cut and insert text, and never rebuild a reply unless it repeats a member name.

`pyjson.rs` reads provider JSON as Python does, with the same error text. `regex.rs` decides whether Python's `re.compile` takes a pattern.

## For the pipeline

- `searches_the_web`: refuse these models if the call is metered.
- `HideUsage`: the last stage of a stream. Run the observer inside this crate first, then the reply contract from `gw-wire`, then the tool checks, then this.
- `portable_history`: also needed for `azure` and `anthropic`.
- After an error from `feed`, `out` can still hold good events that came before it.

## Tests

```sh
./run.sh cargo test                      # needs ../gw-golden. GW_GOLDEN=DIR uses a copy of it
./run.sh cargo build --release --example oracle
./run.sh python3 -W ignore tests/oracle.py /target/release/examples/oracle SEED 40000 15000 6000
./run.sh sh -c 'cd bench && python3 bench.py /target/bodies && cargo run --release -- /target/bodies/*'
```

## Dependencies

`gw-types`, `gw-wire`, `gw-size`, `bytes`, `memchr` and `simdutf8`, as in the other crates. `unicode-ident` tells which regex group names are identifiers. It has no dependencies.
