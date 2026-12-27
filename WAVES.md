# Work packages and order

Types and rules are in [INTERFACES.md](INTERFACES.md). Features, risks and rulings are in [PORT_MAP.md](PORT_MAP.md). Line counts are Python lines the package replaces. They were computed by assigning every module to exactly one package, and they add up to 38,208 of 38,209 (the last one is an empty package marker).

## 1. Task zero

One person, before anything merges, not before anyone starts. Turn the Rust in INTERFACES.md into the `gw-types` crate, compile it, fix the file, and set up CI (build, lint, tests, `cargo deny`, address sanitizer run). Until it lands, packages work from the file and stub what they need.

## 2. Packages

Every package owns its files alone. If you need a change elsewhere, ask that package's owner.

### Wave 1: twelve packages, all can start at once

They depend only on INTERFACES.md.

| ID | Package | Replaces | Lines | Accepted when |
| --- | --- | --- | --- | --- |
| P01 | **JSON**: strict parser, spans, splice, Python-compatible output | `request_json`, C codec, `wire_fields` | 191 + C | One million random values and mutations agree with Python on accept or refuse and on `json.dumps` text, floats and big integers included. The Rust prototype's JSON tests pass |
| P02 | **Golden**: recorder, corpus, replayer, difference report | new | new | Section 3 works for every provider and route pair. A deliberate one-byte change in Python is caught |
| P03 | **Server**: HTTP/1.1, TLS, limits, stop, request IDs, unversioned routes, health, the bridge to Python | `workers`, `standalone_http`, `request_limits` | 1,169 | Conformance groups 0, 2, 10, 11, 12. `test_workers` cases that still apply. 100,000 connections without a descriptor leak |
| P04 | **Provider client**: TLS, pools, proxies, deadlines, proof of sending, masked errors, gzip | `transport`, `aiohttp_transport`, `prov/errors`, `error_context`, `errors`, `results`, `dispatch` | 1,971 | Conformance 6 and 9 with TLS on. A fault proxy that cuts the connection at every byte never yields `Sent::No` after a byte was accepted |
| P05 | **Wire formats**: SSE framing, usage observers, harness views, reply contract | `streams`, `sse_frame`, `harness_wire`, `usage`, `response_contract`, `contracts` | 1,447 | Every recorded stream gives the same events and usage at every split point |
| P06 | **Configuration**: environment, policy file, catalog, deployments, access rules | `standalone_config`, `policy`, `cloud_config`, `deployment_config`, `access_policy`, `provider_snapshot` | 1,153 | 500 generated policies and environments are accepted or refused exactly as in Python. No message contains a configured value |
| P07 | **Sizing**: script-aware estimates, media, audio length, local tokenizer | `tokens`, `prompt_sizing`, `media_sizing`, `audio_duration`, `token_count`, `offline_tokenizer`, `document_probe`, `token_counter` | 1,761 | Integer-equal to Python on 100,000 prompts in ten scripts, and on every fixture's `Call` |
| P08 | **Valkey money**: client, budget months, allowances, balance report | `valkey_budget`, `valkey_allowance`, `valkey_pipeline`, `valkey_report`, `valkey_policy` | 1,492 | Conformance 5 and 7. `test_valkey_allowance` schedules replayed. Python and native settle each other's holds. TLS, password and database number supported |
| P09 | **Valkey limits**: minutes, slots, replay | `valkey_rate_limit`, `valkey_slots`, `valkey_idempotency`, `idempotency`, `standalone_concurrency` | 1,159 | Python and native share one namespace in a mixed run without an inconsistency error. Scripts are copied byte for byte |
| P10 | **SQLite money and keys**: registry, ledger, groups, identity, calendar scopes | `sqlite_client_keys`, `client_keys`, `sqlite_budget`, `budget_policy`, `calendar_budgets`, `budget` | 1,714 | Both languages write one file at once for ten minutes, balances match an independent model. Kill at every step, then reconcile |
| P11 | **Local limits**: memory windows, SQLite minutes, SQLite replay, rate headers | `rate_limit`, `sqlite_rate_limit`, `sqlite_idempotency`, `standalone_minute_limits`, `file_slots` | 1,013 | Same decisions as Python over random schedules with a fake clock |
| P12 | **Rules**: pools, tags, tool permissions, prices, request ID evidence | `deployment_pool`, `deployment_state`, `standalone_deployments`, `tool_permissions`, `text_pricing`, `embeddings_pricing`, `budget_evidence`, `cost_estimate` | 1,519 | Same picks as Python for five strategies over random schedules, with a fixed random source. Every price and proof combination matches |

### Wave 2: thirteen packages

Each translator package needs P01, P02 and P05. It can start on fixtures while those are being finished.

| ID | Package | Lines | Needs | Accepted when |
| --- | --- | --- | --- | --- |
| P13 | **Attempts and settlement**: observer, admission order, retries, rendering, replay | 1,469 | P04, P05, P08 to P12 | Section 4's money tests. Every failure point gives the same ledger entry as Python, except the approved rulings |
| P14 | **Application**: routes, pipeline order, authentication, request checks | 2,122 | P03, P06, P13 | For every pair of errors that can happen together, the same one wins as in Python |
| P15 | **OpenAI-format Chat**: 13 providers, model rules, tool cleaning, option discovery | 1,583 | | Its fixtures. Splice and rebuild agree on every plain request |
| P16 | **Messages and checked replies**: native Messages, counting, operator servers, tool checks | 1,394 | P12 | Its fixtures. No byte of a blocked call is ever sent |
| P17 | **Claude Chat and Vertex partners** | 1,264 | | Its fixtures, images, PDFs and schemas included |
| P18 | **Gemini requests**: tools, JSON Schema, history | 1,458 | | Its fixtures plus 10,000 generated schemas |
| P19 | **Gemini replies**: buffered, streams, Express, embeddings, history export | 1,160 | P18 for end to end | Its fixtures |
| P20 | **Cloud Chat**: Bedrock with binary streams, Azure, Foundry, Cohere | 1,252 | | Its fixtures. AWS frames with damaged checksums are refused |
| P21 | **Responses**: five families, reasoning, compaction, input counting | 1,423 | | Its fixtures. Encrypted reasoning never appears in an error |
| P22 | **Client format bridges**: Google `v1beta`, Messages through Chat | 1,646 | P05 | Its fixtures. Every refusal in the Python bridge is still a refusal |
| P23 | **Embeddings, rerank, moderation, OCR** | 1,320 | P07 | Its fixtures, unit quantities included |
| P24 | **Media**: images, speech, transcription, uploads | 1,028 | P07 | Its fixtures. Audio longer than the limit is refused before sending |
| P25 | **Discovery, estimates, metrics, caches** | 1,304 | P06, P09, P12 | Same JSON for every grant combination. Same metric names, labels and buckets |

### Wave 3: five packages

| ID | Package | Lines | Needs | Accepted when |
| --- | --- | --- | --- | --- |
| P26 | **Stored responses** | 1,448 | P10, P13, P21 | Python reads what native stored and the reverse. Interruption at each step leaves a recoverable record |
| P27 | **Files and batch storage** | 1,095 | P10 | The same, for files and batch input and output |
| P28 | **Batches**: creation, polling, prices, settlement | 1,424 | P27, P13 | Hosted managed-batch scenarios rebuilt as fixtures. Two processes never settle one job twice |
| P29 | **Commands**: `check`, `keys`, `ledger`, `demo` | 1,223 | P08 to P12 | Same JSON output and exit codes as the Python modules. `check --against-python` works |
| P30 | **Grant feed**: replaces `LeasedClientKeys` | 6, mostly new | P06, P14 | See below |

**P30 in short.** A second listener on a private Unix socket, or on loopback with its own token, accepts the snapshot format from the guide: `revision`, `issued_at` and `grants`. The rules are those of `client_keys.py:86-179`: strictly rising revisions, no future times, explicit operations, a lease that ends with 503. Whoever can write to this socket can grant access, so it needs its own security review. An owner decision on D1 comes first.

### Wave 4

| ID | Package | Needs | Done when |
| --- | --- | --- | --- |
| P31 | **Cutover**: remove the bridge and Python, packages and images, guide rewrite, licence notices, a 72-hour soak, an outside security review | All | Section 5, last row |
| P32 | **Hosted**: take ownership of the copied code, delete what it doesn't use, retire the release tool | Owner decision, no native code | Hosted CI passes with no reference to the gateway repository. It can start today |

Licence note for P17 to P19, P21, P23 and P24: parts of the Python were adapted from LiteLLM (MIT) and Google code. A port is still a derived work. Carry the notices over.

## 3. Golden fixtures

### Tried today

A 70-line script built the real application with `create_app(mock_provider=...)`, sent one request per entry of `native.HANDLERS`, and recorded what each provider would have received. **It captured 60 of the 63 pairs in one run.** The other three (`count_tokens`, `input_tokens` and Interactions) refuse calls under a budget, which is correct, and need a second pass without one. A streamed Claude reply cut into 1, 7, 64 and all bytes gave identical output and settlement on Messages and Chat. The script was a trial and isn't part of these files.

### How the recorder works

1. **Build the application** from a case's environment and policy, with a fake clock, a seeded random source and temporary databases.
2. **Record the request** the mock provider receives: method, URL, headers and body. This is after translation and before the network.
3. **Reply from the case's script**: status, headers, body chunks, or a failure at a chosen point.
4. **Record the client's response**: status, headers, body and, for streams, each write.
5. **Record the money**: wrap the admission hooks and save every `Call`, `Outcome` and settled amount.
6. **Normalise** what is random: request IDs, `created`, `chatcmpl-` and call IDs. Everything else must match.

One file per case, plus binary files for bodies above 4 KiB:

```json
{
  "id": "anthropic/chat/stream/tool-call",
  "python": "source digest of the package that recorded it",
  "env": {"FORGEBENCH_GATEWAY_MODELS": "{\"a\":\"anthropic/claude-sonnet-4-5\"}"},
  "policy": null,
  "request": {"method": "POST", "path": "/v1/chat/completions", "headers": [], "body": "..."},
  "provider": [{"expect": {"url": "...", "headers": [], "body": "..."},
                "reply": {"status": 200, "headers": [], "chunks": ["..."], "end": "clean"}}],
  "response": {"status": 200, "headers": [], "body": "..."},
  "call": {"prompt_tokens": 9, "completion_tokens": 5, "bound": {}},
  "outcome": {"state": "complete", "proof": {"final": {"prompt": 9, "completion": 4}}},
  "charged": 61
}
```

### Where the cases come from

| Source | How | Expected cases [guess] |
| --- | --- | --- |
| Generated | For each of the 63 pairs: a minimal call, then each allowed field alone, then random pairs of fields. Each streaming format gets nine endings: clean, cut, idle, error event, missing usage, repeated usage, usage before the end, bad JSON, empty | 6,000 |
| Refusals | Each documented 400, 403 and 404, and each unknown field | 1,500 |
| Hosted tests | Run hosted's 338 test files that use a mock transport with the recorder patched in, and keep every exchange that goes through the shared adapters. The authors already chose the hard cases | 5,000 |
| Provider documents | Synthetic examples per wire format, checked by hand | 300 |
| Models | One request per catalog model that Python treats differently | 170 |

Never record real traffic. Fixtures hold synthetic text and placeholder keys only. A scan for key patterns runs before each commit.

### Comparing

| Part | Rule |
| --- | --- |
| Provider request body | Same JSON value and member order. Bytes may differ in spacing and escapes |
| Provider headers | Same set, except `user-agent` and `accept-encoding` |
| Client response body | Same JSON value. Streams: same event sequence and same event names |
| `Call`, `Proof`, charge | Exactly equal |
| Splits | Every stream is replayed whole, in single bytes and at 20 random split points. Results must be equal |

An intended difference goes into one file, `rulings.toml`, with the ruling from PORT_MAP.md section 5. A difference that isn't listed fails CI. If Python changes before the end, the source digest changes and CI asks for a new recording.

**What fixtures can't show:** timing, cancellation, connection reuse, crashes and concurrent use of a store. The conformance suite, the fault proxy and the mixed-language store tests cover those.

## 4. Money tests

These gate P13 and every stage in section 5.

1. **Failure points.** Interrupt at each of 14 points between reading the request and releasing the slot, buffered and streaming, for each store. Compare ledger rows with Python.
2. **Model check.** Port `tests/budget_model.py` and compare balances after random schedules with 200 clients.
3. **Mixed ledger.** Python and native share a ledger for one hour under load with random kills. After reconciliation, committed equals the mock provider's bill, and no scope ever exceeded its cap by more than the known shortfall of estimates.
4. **Midnight.** Run across a UTC day and a month change with a shifted clock.
5. **Store loss.** Stop Valkey for 1, 5 and 30 seconds, and drop replies after the write. Nothing is sent without a confirmed hold.

## 5. How the hybrid shrinks

The native process is in front from stage 1. It serves what it owns and hands everything else to Python over a private socket, whole and before anything is held. Rebuild `../blood/hybrid/python/backend.py` unchanged where possible, because its plan, grant and conclude messages already work.

| Stage | Native serves | Ready after | Python still needed for |
| --- | --- | --- | --- |
| 0 | Nothing. All traffic passes through the front | P03 | Everything |
| 1 | Plain Chat to `openai` and Messages to `anthropic`, single targets, shared token or SQLite keys, no budget or Valkey budgets | P01, P04 to P08, P10, P12, P13 | Requests that aren't plain, all other providers and features |
| 2 | All text Chat, Messages and Responses, pools, SQLite budgets, minutes, slots, replay | P09, P11, P14 to P21 | Bridges, embeddings, media, discovery, managed objects |
| 3 | Every stateless route | P22 to P25 | Stored responses, files, batches |
| 4 | Everything. The bridge is off by default | P26 to P30 | Rollback only |
| 5 | Everything. Bridge and Python deleted | P31 | Nothing |

**Rules for each stage**

- Move ownership by (route, provider, stream, feature), listed in one table in the code. Never by percentage inside the front. Percentages belong to the load balancer.
- A configuration with in-memory limits, pools or caches moves only when native owns every alias that shares them.
- A stage ships when its fixtures pass, the money tests pass, the conformance suite with Python's behaviour as the reference passes, and one week of side-by-side running shows no unexplained pending hold.
- Speed gate: CPU per request must not be worse than the previous stage for 1 KB, 66 KB and 1 MB bodies.
- Rolling back a stage means turning its rows off in the ownership table. The Python half stays warm through stage 4.

## 6. Order and staffing

```text
Task zero
Wave 1   P01 P02 P03 P04 P05 P06 P07 P08 P09 P10 P11 P12        12 at once
Wave 2   P15 P16 P17 P18 P20 P21 P22 P23 P24                     start on fixtures from P02
         P13 -> P14, P19 after P18, P25
Wave 3   P26   P27 -> P28   P29   P30
Wave 4   P31
Any time P32
```

- **Longest chain:** P04, P13, P14, P26 or P28, P31. Put the most experienced people on P04 and P13.
- **Start P13 early** with the prototype's `proxy.rs` as a first version for stage 1, and replace it while P14 grows around it.
- **Reviews:** P04, P08 to P10, P12, P13, P16, P26, P28 and P30 need a second reader who did not write them, and who works from the Python and the rulings.
- **Pace:** no time estimate is given. Nothing measured supports one. After the first three wave 1 packages are accepted, scale from their actual effort and line counts.

## 7. Decisions that block work

| Decision | Blocks |
| --- | --- |
| Rust or Blood. Blood's TLS states it isn't ready for production | Everything after task zero |
| The rulings in PORT_MAP.md section 5, first four rows most of all | P13, P15 |
| D1: replace the Python embedding interface with a grant feed | P30, and announcing the change |
| D5 and D7: drop the shared batch mode and Interactions | P19, P28 |
| Hosted takes ownership of its copy | Deleting Python in P31 |
