# Notes on INTERFACES.md from P16

1. **`StreamStage` can't say how a broken stream ended.** Python records a state and often a final charge for a stream that was cut or blocked. Here `finish` after `failure` returns that `Outcome` and writes nothing. All streams of this crate do it. Please make it part of the trait's contract, or add a method.
2. **What `feed` wrote before it failed is valid.** The trait doesn't say so. The driver must send it.
3. **Who ends the response?** If `failure` writes something, end the stream properly. If not, cut the connection. Python does the same.
4. **`BufferedReply` can't say that a cost header is unsafe.** Python withholds the header if the provider's reply repeats a member, holds an `error`, or isn't a `message`. The proof is still final, so the pipeline would show a cost. Please add a flag.
5. **`Prepared` can't know that a pool needs `full_input`.** It stays `None`. Call `deployment_input_tokens`.
6. **`ApiRequest::headers` lacks what compatible servers must refuse:** a query, `idempotency-key` and `x-stainless-retry-count`. The pipeline must call `require_customer_messages` with all headers.
7. **`gw-policy-rules` has its own `Value`.** This crate builds small values of that type for the shared rules. When it moves to `gw-types`, `Rule` here becomes `gw_types::Value`.
8. **The limit of 128 chunks for the tail depends on how the network cuts it.** With tiny chunks, a blocked reply can end without its usage, in Python too.
