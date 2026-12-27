# Notes on INTERFACES.md

1. **`mask` has no shared home.** Errors inside a 2xx reply must be masked by the translator, but the function is in `gw-http-client`, which translators don't use. `src/mask.rs` is a copy. It should move to `gw-types`.
2. **A reply that is charged but can't be shown.** If a reply holds an unpaired surrogate, Python settles it as complete and then answers 502. `GatewayError` can carry `Proof::Final`, but not the state. P13 should settle an error with `Proof::Final` as complete with the provider's status.
3. **No clock in the traits.** `created` comes from the system clock. Tests can't set it.
4. **`chat_options` can't say "unknown".** Python returns null for a model it can't build a request for. Here the list is empty.
5. **Two parsers.** The pipeline's `JsonText` was already checked, so the crate reads it again with its own borrowed tree (`src/json.rs`) that keeps strings escaped. Request text is copied once.
6. **`failure` writes nothing.** Python breaks off a Chat stream from Gemini without another byte. The server must then cut the connection, not end the body.
7. **Family `vertex` has two owners.** `Chat::new(Host::Vertex)` serves models for which `is_vertex_gemini` is true. The owner of the partner models registers one translator that picks.
8. **`full_input` is always set.** It costs nothing unless an assistant message holds reasoning or a refusal.
9. **`portable_history` runs in the pipeline**, at step 13, for `openai`, `azure`, `anthropic` and `mistral` targets. It works on `gw_types::Value`.
