# Notes for the coordinator

1. **One pair, two packages.** `(vertex, Chat)` serves Gemini too. `VertexChat::new(clock, gemini)`
   takes P18's translator. Register only `VertexChat`. Its `prepare` gets the same request and target.
2. **`created` needs a clock**, which `Translator` doesn't pass. Constructors take `Arc<dyn Clock>`.
3. **`StreamStage::feed` may write and fail in one call.** The trait doesn't say so. Without it,
   the client's output depends on how the network cut the stream. The pipeline must forward first.
4. **A failed call can be billed.** `GatewayError.proof` can be `Final` after a complete reply that
   can't be encoded. Python settles this as `complete` with status 200. The error has no field for
   the state, so P13 should derive it from the proof.
5. **`StreamStage::failure`** gets errors of the provider client. Partner streams end with an error
   event then, Claude streams write nothing, as in Python. After an error of its own, a stage writes
   nothing.
6. **Left to the pipeline (P14)**, because Python does it before any adapter: removing `source` and
   `trace_id`, `portable_history` for signed Gemini replies, tool permission checks.
7. **Done here, although the pipeline could:** dropping unset options and cleaning replayed SDK
   replies. Money is held for that cleaned form.
8. **`requested_output` can't hold every limit Python accepts.** See the README.
9. **Shared code.** `regex.rs` (Python's `re.compile` check), `schema` cleaning in `partner.rs` and
   the replay rules in `request.rs` are also needed by P15 and P20.
10. **Masking in `gw-http-client`** uses Rust's `is_alphanumeric` for word boundaries. Python doesn't
    count combining marks and circled letters, so a key right after one is masked there and not in
    `gw-http-client`. `text.rs` here uses Python's table.
