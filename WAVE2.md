# Translator packages (wave 2): common brief
You are building part of a fully native (Rust) AI gateway that replaces a 38,000-line Python one. Read AGENTS.md first and follow it, then INTERFACES.md section 6 and 7, your row in WAVES.md, and crates/gw-types.
- Implement the translator traits from gw-types for your providers and routes: request in, provider request out; reply or stream in, client reply out; the `Call` used for sizing; usage and proof; option discovery where your Python module has it. No network code.
- Behaviour bar: crates/gw-golden/corpus (read its FORMAT.md; the recorder agent is still widening it, and its Rust replayer crate is how you compare). Every case for your pairs must replay equal, whole, byte by byte and at random splits. Also write your own differential generator that drives the Python functions directly with at least 20,000 varied and mutated inputs, including invalid ones: same status, same message, same provider request, same reply.
- When Python refuses, refuse. Never silently drop a field that changes meaning or cost. Never let provider keys, prompts or encrypted reasoning appear in an error.
- Untouched content is passed as raw spans, not rebuilt. Report time per request at 66 kB and 1 MB and per stream event against Python.
- gw-json, gw-wire, gw-size and gw-policy-rules are being finished by others. Use them by path when they compile, else code against gw-types and stub.
- Parts of the Python were adapted from LiteLLM (MIT) and Google code: carry the notices into your crate's NOTICE file.
- Report: coverage table, fixtures passed out of total, differential counts, remaining mismatches with reasons, lines of code, speed, API gaps.
