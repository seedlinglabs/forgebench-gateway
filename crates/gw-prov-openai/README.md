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

`closing.rs` finds the end of a string in checked JSON. `gw-prov-messages` and `gw-prov-claude-chat` have a copy.

`pyjson.rs` reads provider JSON as Python does, with the same error text. `regex.rs` decides whether Python's `re.compile` takes a pattern.

## For the pipeline

- `searches_the_web`: refuse these models if the call is metered.
- `HideUsage`: the last stage of a stream. Run the observer inside this crate first, then the reply contract from `gw-wire`, then the tool checks, then this.
- `portable_history`: run it on Chat requests for `openai`, `mistral`, `azure` and `anthropic` before `prepare`. The translator doesn't, because Python leaves Messages requests that go through Chat alone.
- A buffered reply that calls a tool although none was declared is an error with `Proof::Final`, if it reported its usage. Python charges it.
- After an error from `feed`, `out` can still hold good events that came before it.

## Tests

```sh
./run.sh cargo test                      # needs ../gw-golden. GW_GOLDEN=DIR uses a copy of it
./run.sh cargo build --release --example oracle
./run.sh python3 -W ignore tests/oracle.py /target/release/examples/oracle SEED 40000 15000 6000
./run.sh sh -c 'cd bench && python3 bench.py /target/bodies && cargo run --release -- /target/bodies/*'
```

The oracle also plays the Messages bridge: for three of ten requests, both sides skip `portable_history`.

One recorded case differs, see `KNOWN` in `tests/golden.rs`. 33 collected cases have no recorded reply, because the recorder had none to give. Only their admission is compared.

## Speed

Microseconds for `prepare` on a shared arm64 machine, before and after `closing.rs`: agent request of 72 kB 31.9 and 24.4, of 1 MB 402 and 293. One text of 1 MB: 270 and 176. 1 kB: 1.0 and 0.8. About half of what is left is `scan_request`. An event that isn't compact went from 0.57 to 0.38, a small complete reply from 0.83 to 0.75.

## Dependencies

`gw-types`, `gw-wire`, `gw-size`, `bytes`, `memchr` and `simdutf8`, as in the other crates. `unicode-ident` tells which regex group names are identifiers. It has no dependencies.
