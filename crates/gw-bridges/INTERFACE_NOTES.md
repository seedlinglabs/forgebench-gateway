# Notes on interfaces

1. **These bridges are not `Translator`s.** A registry entry is picked by family and operation, but `messages_via_chat` is set per alias, and Google routes work with several families. The pipeline calls the functions here before and after the Chat translator.
2. **`StreamStage::feed` can fail after it appended good events.** `out` must be written even then. The trait doesn't say so.
3. **Whether to read on after a failure** can't be said through `GatewayError`. `Broken` says it. Python doesn't read on after an event that isn't JSON.
4. **`Outcome` of a failed `finish`.** `BridgedReader` puts the proof into the error, so a verified usage isn't lost.
5. **Google refusals use `ErrorKind::Request`**, not `Unsupported`, because `render` hides the text of the latter from Google clients.
6. **`JsonText` can only be made by parsing**, so each converted request is checked once more. A way to build one from trusted parts would save about a third of the time.
7. **Refusals of headers and queries** on translated Messages (`anthropic-beta`, versions, any query) are in `standalone_request_checks.py`, which is P14's.
8. **The golden replayer** doesn't match invented IDs in provider requests. `tests/golden.rs` does it itself.

## For gw-prov-openai (P15)

Two differences from the recordings, listed in `tests/golden.rs`:

- **Money:** a complete reply that breaks the reply contract (`messages_via_chat/reply/tool-body`) has `Proof::Unknown`. Python settles it with the reported usage: 138 units in the recording. The hold would stay pending here.
- `prepare` always removes Gemini signatures from the history. Python does that only on `/v1/chat/completions`, so Google clients' signatures reach OpenAI. Removing them looks better, but needs a ruling.
