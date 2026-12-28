# Port map: Python gateway to one native binary

Read this first. [INTERFACES.md](INTERFACES.md) holds the types to code against. [WAVES.md](WAVES.md) holds the work packages.

Sources, all read on 28 December 2026:

- **Python**: `../src/forgebench_gateway` (1.0.0rc4 plus the speed patches). Paths below are relative to it, with `core/` for `gateway_core/` and `prov/` for `providers/`.
- **Lab**: `../blood` (SPEC.md, `rust/`, `gate/`, `hybrid/`, `conform/`).
- **Hosted product**: `~/Developer/fb-own-providers`.

Words used with a fixed meaning: **[guess]** marks an estimate nobody measured. **Golden** means a fixture recorded from Python. **Hold** means money reserved but not settled.

## 1. Summary

| Fact | Value |
| --- | --- |
| Python to replace | 38,209 lines in 166 files, plus 768 lines of C |
| Provider and route pairs | 63, over 32 provider prefixes and 16 inference paths |
| Tests shipped with the package | about 3,000 lines, thin outside workers, allowances and streaming |
| Tests in the hosted repository | 98,795 lines in files that touch the shared code. This is the real test suite |
| Rust prototype | 3,206 lines, two providers, plain HTTP, one price for all models |
| Expected native size | 27,000 to 33,000 lines plus 9,000 to 12,000 of tests [guess, see below] |

How the size was estimated: the three Rust store files (`valkey.rs`, `ledger.rs`, `budget.rs` with its Lua, 1,146 lines) cover about the same ground as three Python files (1,174 lines). So one Python line costs about one Rust line. Section 6 removes roughly 3,000 to 5,000 lines before that ratio applies. The ratio comes from storage code only. Translators may differ.

### Three facts that shape the plan

1. **Passing 321 checks does not mean matching Python.** The suite tests SPEC.md, a reduced gateway. Python itself passes 254 of the 321 and differs on 67, all listed in `conform/python_gate.py`. The Rust prototype follows SPEC.md on those 67. Several change who pays. Section 5 lists each one for a ruling.
2. **The prototype has no TLS, no DNS policy, no proxy support, no gzip and no SQLite.** Every real provider needs TLS. Nothing native can carry production traffic until packages P03 and P04 land.
3. **Hosted does not import the package.** It carries a copied set of 163 Python files at rc3. Nothing in hosted breaks the day the package is deleted, but 56 hosted files use the copy, and its owner disappears. Section 7 covers this.

## 2. Inventory

Columns: **Use** is likely traffic and is always a [guess]. **Diff** is porting difficulty (S, M, L, XL). **Risk**: `$` can lose or misstate money, `S` is security sensitive, `$S` both. **Pkg** is the package in WAVES.md. Tests named `hosted:x` are `apps/control-plane/tests/test_x.py`.

### 2.1 Inference routes

| Route | Python | Tests | Use | Diff | Risk | Pkg |
| --- | --- | --- | --- | --- | --- | --- |
| `POST /v1/chat/completions` | `standalone.py:627-755`, `prov/execution.py:616-638` | `test_streaming`, `test_adapter`, `test_early_encoding`, hosted:standalone_gateway | Most calls | L | $S | P13, P14, P15 |
| `POST /v1/messages` | same, `prov/anthropic_messages.py` | `test_streaming`, hosted:provider_anthropic, standalone_anthropic_sdk | High, coding agents, large bodies | L | $S | P16 |
| `POST /v1/messages/count_tokens` | `prov/native.py` handler table | hosted:provider_anthropic | Medium, agents call it often | S | | P16 |
| `POST /v1/responses` | `prov/responses.py` | hosted:provider_responses, standalone_responses_pricing | Medium and rising | L | $ | P21 |
| `POST /v1/responses/input_tokens` | `prov/responses.py:285-362` | hosted:standalone_responses_input_tokens | Low | S | | P21 |
| `POST /v1/responses/compact` | `prov/responses.py:366-453`, `prov/response_compaction.py` | hosted:standalone_response_compaction | Low | M | $ | P21 |
| `POST /v1/embeddings` | `prov/unit_execution.py`, six adapters | hosted:provider_text_embeddings, google_embeddings, compatible_embeddings, azure_embeddings | Medium, many small calls | M | $ | P23 |
| `POST /v1/rerank` | `prov/text_rerank.py`, `prov/json_operations.py:123-141` | hosted:provider_text_rerank | Low | S | | P23 |
| `POST /v1/moderations` | `prov/mistral_moderation.py`, `prov/json_operations.py` | hosted:provider_mistral_moderation | Low | S | | P23 |
| `POST /v1/ocr` | `prov/json_operations.py:104-120` | hosted:provider_json_operations | Rare | S | | P23 |
| `POST /v1/audio/speech` | `prov/speech.py` | hosted:provider_speech, standalone_speech_sdk | Low | S | $ | P24 |
| `POST /v1/audio/transcriptions` | `prov/transcription.py`, `deepgram.py`, `mistral_transcription.py` | hosted:provider_transcription, provider_deepgram | Low | M | | P24 |
| `POST /v1/audio/translations` | `prov/audio_translation.py` | hosted:provider_audio_translation | Rare | S | | P24 |
| `POST /v1/images/generations`, `/edits` | `prov/images.py`, `image_edits.py` | hosted:provider_images, provider_image_edits | Low | M | | P24 |
| `/v1beta/models/*:generateContent`, `:streamGenerateContent`, `:countTokens` | `prov/gemini/routes.py`, `gemini_formats.py` | hosted:gemini_formats, standalone_gemini_sdk | Low to medium | L | $ | P22 |
| `POST /v1beta/interactions` | `prov/gemini/interactions.py` | hosted:gemini_interactions | Rare | S | | drop, D7 |

### 2.2 Management, discovery and health routes

| Route | Python | Use | Diff | Risk | Pkg |
| --- | --- | --- | --- | --- | --- |
| `GET /healthz`, `/health/liveliness`, `/health/liveness`, `/health/readiness` | `standalone.py:524-542` | Every deployment | S | | P03 |
| `GET /v1/models`, `/v1/models/{alias}` (OpenAI and Anthropic form, `healthy_only`, paging) | `standalone_discovery.py:137-238,378-391` | High, SDKs and pickers | M | S | P25 |
| `GET /v1beta/models`, `/v1beta/models/{alias}` | `prov/gemini/routes.py:34-76` | Low | S | S | P22 |
| `GET /v1/model/info`, `/v1/model_group/info`, `/v1/utils/supported_openai_params` | `standalone_discovery.py:277-376` | LiteLLM clients | M | S | P25 |
| `GET /v1/key/info` | `standalone_discovery.py:241-274` | Low, opt in | S | S | P25 |
| `GET /v1/usage/self` | `standalone.py:552-571` | Low, opt in | S | $S | P25 |
| `POST /v1/utils/token_counter` | `prov/token_counter.py`, `core/token_count.py`, `core/offline_tokenizer.py` | Low, needs local vocabularies | M | | P07, P25 |
| `POST /v1/cost/estimate` | `prov/cost_estimate.py`, `core/cost_estimate.py` | Low, opt in | S | $ | P25 |
| `GET /metrics` | `standalone_metrics.py` | Operators | S | S | P25 |
| `POST, GET /v1/files`, `/v1/files/{id}`, `/content` | `prov/standalone_batches.py`, `batch_files.py` | Low, opt in | L | $S | P27 |
| `/v1/batches`, `/v1/batches/{id}`, `/cancel` | `prov/standalone_batches.py`, `standalone_batch_jobs.py` | Low, opt in | XL | $S | P28 |
| `/v1/files`, `/v1/batches` with one shared project key | `prov/batch_routes.py` | Rare | M | S | drop, D5 |
| `GET, DELETE /v1/responses/{id}`, and create with `store: true` | `prov/standalone_stored.py`, `stored_responses.py` | Low, opt in | XL | $S | P26 |
| Same paths without `/v1` | `standalone_http.py:42-73` | LiteLLM migrations, opt in | S | S | P03 |

### 2.3 Chat providers

All 22 prefixes share the route. What differs is the wire format.

| Wire format | Prefixes | Python | Translation needed | Diff | Pkg |
| --- | --- | --- | --- | --- | --- |
| OpenAI Chat | `openai`, `openrouter`, `vultr`, `xai`, `groq`, `deepseek`, `mistral`, `moonshot`, `minimax`, `zai`, `nvidia`, `together_ai`, `sarvam` | `prov/openai_chat.py`, `direct_chat.py` | Per-model field rules, tool schema cleaning, replay cleaning, Mistral call IDs | L | P15 |
| OpenAI Chat, operator's server | `openai_compatible` | `prov/customer_gateway.py:48-70` | Text only, strict replies | M | P16 |
| Azure OpenAI v1 | `azure` | `prov/azure_chat.py` | Content filter fields, usage proof, ordered replicas | M | P20 |
| Azure AI Foundry | `azureai` | `prov/foundry_chat.py` | Text only | S | P20 |
| Anthropic Messages | `anthropic` | `prov/anthropic_chat.py` | Full request, reply and stream conversion, images, PDFs, schemas | L | P17 |
| Gemini generateContent | `gemini`, `vertex`, `vertex_express` | `prov/gemini/*`, `vertex_express.py` | Full conversion, JSON Schema rewriting (985 lines), thought signatures | XL | P18, P19 |
| Vertex partner models | `vertex` | `prov/vertex_chat.py`, `cloud_messages.py` | Claude and OpenAI formats behind Vertex URLs | M | P17 |
| Bedrock Converse | `bedrock` | `prov/bedrock_converse.py`, `bedrock_stream.py` | Full conversion, AWS binary event stream | L | P20 |
| Cohere v2 | `cohere` | `prov/cohere.py` | Text only | S | P20 |

Model lists are data, not logic: 34 IDs in `direct_chat.MODELS`, 57 OpenAI, 23 Gemini and 16 Anthropic Chat rows in `routing/provider_catalog.json`, 14 for Vertex Express, 11 for Mantle. Embed the same JSON file in the binary.

### 2.4 Other provider formats

| Operation | Prefixes |
| --- | --- |
| Messages | `anthropic`, `anthropic_compatible` |
| Responses | `openai`, `azure`, `openrouter`, `xai`, `bedrock_mantle`, `openai_compatible_responses` |
| Embeddings | `openai`, `mistral`, `openrouter`, `azure`, `cohere`, `voyage`, `gemini`, `vertex`, `deepinfra`, `fireworks_ai`, `jina_ai`, `together_ai`, `openai_compatible_embeddings` |
| Rerank | `cohere`, `voyage`, `jina_ai`, `fireworks_ai` |
| Transcription | `openai`, `groq`, `mistral`, `deepgram` |
| Speech | `openai`, `elevenlabs` |

### 2.5 Protocol conversions between client formats

| Conversion | Python | Diff | Risk | Pkg |
| --- | --- | --- | --- | --- |
| Messages request to Chat, refusing anything it would lose | `prov/messages_bridge.py` | M | $ | P22 |
| Chat reply and stream to Messages | `prov/messages_reply.py` | M | $ | P22 |
| Google `v1beta` to Chat and back, buffered and SSE | `gemini_formats.py`, `prov/gemini/routes.py` | L | $ | P22 |
| Signed Gemini history to another provider | `prov/gemini/replay.py` | S | | P19 |
| SDK replay cleaning (null fields, parsed copies) | `prov/openai_chat.py:276-317`, `prov/responses.py:81-142` | M | | P15, P21 |

### 2.6 Authentication and access

| Feature | Python | Tests | Use | Diff | Risk | Pkg |
| --- | --- | --- | --- | --- | --- | --- |
| One shared token | `standalone_auth.py:96-106` | `test_gateway` | Development, small installs | S | S | P14 |
| SQLite key registry, live revocation, expiry, blocking | `core/sqlite_client_keys.py` | `test_grants`, hosted:sqlite_client_keys | Most managed installs | M | S | P10 |
| Leased grants from a publisher, second check after upload | `core/client_keys.py:86-179`, `standalone.py:673-675` | `test_grants` | None found in the code read, documented | M | S | P30 |
| Exactly one credential header, provider keys never accepted | `standalone_auth.py:39-92` | `test_client_auth` | All | S | S | P14 |
| Team model and operation grants, tag grants | `core/access_policy.py`, `standalone_deployments.py` | hosted:standalone_team_grants | Medium | S | S | P06, P12 |
| Operator fields refused in bodies | `standalone_request_checks.py:15-38` | hosted:standalone_gateway | All | S | S | P14 |
| Request IDs, LiteLLM correlation headers | `standalone_http.py:100-145` | hosted:standalone_request_ids | All | S | | P03 |

### 2.7 Policy file (version 1)

One JSON file, loaded once. Unknown fields and duplicate keys stop startup (`core/policy.py:88-171`). The native loader must accept every field that Python accepts, and reject what Python rejects.

| Group | Fields |
| --- | --- |
| Required | `version`, and one of `key_db` or `key_source: "external"` |
| Grants | `client_teams`, `team_models`, `team_operations`, `team_deployment_tags`, `self_key_info` |
| Minute limits | `client_limits`, `client_model_limits`, `team_limits`, `team_model_limits`, `client_limits_db`, `valkey_limits_namespace` |
| Concurrency | `client_concurrency`, `team_concurrency`, `client_concurrency_dir`, `valkey_concurrency_namespace` |
| Spending | `client_budgets`, `team_budgets`, `model_prices`, `budget_db`, `budget_ledger_id`, `valkey_budget_namespace`, `valkey_budget_allowances`, `valkey_stream_request_ids`, `self_usage_clients`, `response_cost_header`, `cost_estimate_units_per_usd` |
| Replay | `idempotency_db`, `valkey_idempotency_namespace`, `valkey_idempotency_max_entries`, `valkey_idempotency_max_replay_bytes` |
| Caches | `chat_cache`, `embedding_cache` |
| Tools and bridges | `tool_allowlists`, `checked_chat_streams`, `checked_messages`, `messages_via_chat` |
| Managed objects | `stored_responses`, `managed_batches` |

Environment settings: `FORGEBENCH_GATEWAY_MODELS`, `_TOKEN`, `_POLICY`, `_RPM`, `_TPM`, `_MAX_ATTEMPTS`, `_REQUEST_TIMEOUT_S`, `_STREAM_IDLE_TIMEOUT_S`, `_UNVERSIONED_ROUTES`, `_LITELLM_CORRELATION`, `_METRICS_TOKEN`, `_TOKENIZER_DIR`, `_VALKEY_URL`, `_BUDGET_URL`, `_AZURE_RESPONSES_API_VERSION`, `FORGEBENCH_DEPLOYMENT_KEY_*`, `FORGEBENCH_BATCH_API_KEY`, `FORGEBENCH_BATCH_STORAGE_KEY`, `FORGEBENCH_BATCH_POLL_SECONDS`, `FORGEBENCH_STORED_RESPONSES_KEY`, `VOICE_MAX_*`, provider keys, proxy and TLS trust variables. `_HTTP_TRANSPORT`, `_JSON_DECODER`, `_TEXT_COUNTER` and `GATEWAY_RESPONSE_CONTRACT` are candidates to retire (D2, D8).

### 2.8 Money, limits and state

| Feature | Python | Tests | Use | Diff | Risk | Pkg |
| --- | --- | --- | --- | --- | --- | --- |
| Valkey budgets, calendar months, one Lua script | `core/valkey_budget.py` | hosted:valkey_budget, valkey_budget_months | Multi-host installs | M, prototype done | $S | P08 |
| Shared allowances (experimental) | `core/valkey_allowance.py` | `test_valkey_allowance`, `budget_model.py` | Opt in | XL, prototype done | $ | P08 |
| SQLite budgets, decimal text, group binding, ledger identity | `core/sqlite_budget.py`, `budget_policy.py`, `calendar_budgets.py` | hosted:sqlite_budget_group, standalone_budget_worker_death | Single-host installs | L | $S | P10 |
| Prices: text, embeddings, speech | `core/text_pricing.py`, `embeddings_pricing.py`, `budget_policy.py:180-248` | hosted:messages_rates, openai_chat_rates | All budgets | M | $ | P12 |
| Which usage counts as final | `prov/execution.py:184-497` | `test_streaming`, hosted:native_stream_usage | All budgets | XL | $ | P13 |
| Request ID evidence for pending holds | `core/budget_evidence.py` | hosted:standalone_budget_evidence | All budgets | M | $S | P12 |
| Rolling minute limits, in process | `core/rate_limit.py`, `standalone_minute_limits.py` | hosted:standalone_minute_limits | Common | M | $ | P11 |
| Minute limits in SQLite | `core/sqlite_rate_limit.py` | hosted:sqlite_minutes | Some | M | | P11 |
| Minute limits in Valkey | `core/valkey_rate_limit.py` | hosted:valkey_rate_limit | Multi-host | M | | P09 |
| Concurrency slots: memory, files, Valkey | `standalone_concurrency.py`, `core/file_slots.py`, `core/valkey_slots.py` | hosted:valkey_slots, standalone_team_concurrency | Some | M | | P09, P11 |
| Idempotency: SQLite and Valkey | `standalone_replay.py`, `core/*idempotency.py` | hosted:sqlite_replay_workers, valkey_idempotency | Low, important when used | L | $ | P09, P11, P13 |
| Chat cache, embedding cache, waiting for one fill | `core/chat_cache.py`, `embedding_cache.py` | hosted:chat_cache_coalescing, standalone_embedding_cache | Low | M | $ | P25 |
| Tool allowlists, checked replies and streams | `core/tool_permissions.py`, `prov/checked_*.py` | hosted:standalone_tool_permissions_http | Low, security buyers | L | S | P12, P16 |
| Deployment pools: five strategies, cooldown, tags, RPM, TPM, order, one 429 retry | `core/deployment_pool.py`, `prov/deployment_config.py`, `standalone_attempt.py` | hosted: 17 files named standalone_deployment_* | Medium | L | $ | P12, P13 |
| Token estimates, media sizing | `prompt_sizing.py`, `core/tokens.py`, `core/media_sizing.py` | `test_prompt_sizing`, hosted:gateway_sizing_equivalence | All budgets and TPM | L | $ | P07 |

### 2.9 Transport, tools and the Python interface

| Feature | Python | Diff | Risk | Pkg |
| --- | --- | --- | --- | --- |
| Pools, deadlines, proof that nothing was sent, bounded and masked errors, proxies, pinned addresses | `prov/transport.py`, `prov/errors.py` | L | $S | P04 |
| Worker processes, connection hand-over, graceful stop | `workers.py` | replaced by threads | | P03 |
| `forgebench-gateway [--check]` | `standalone.py:820-853` | S | | P29 |
| `manage_keys`, `provision_budget`, `valkey_policy provision` and `seal` | `core/` | M | $S | P29 |
| `reconcile_budget`, `_policy`, `_stored`, `_idempotency`, `_valkey_policy`, `_valkey_slots`, `reconcile_batches` | `core/`, root | M | $ | P29 |
| `read_calendar_report` | `core/valkey_report.py` | S | $ | P08, P29 |
| `standalone_demo` | root | S | | P29 |
| Embedding API: `from_environment`, `ClientAccess`, `LeasedClientKeys`, `registration_digest`, and unsupported `create_app` hooks | `embedding.py`, `standalone.py:167-330` | replaced | S | P30 |

## 3. State that must stay byte compatible

Python and native will share these stores while both run. Each contains text produced by Python's `json.dumps`, so the native side needs an exact copy of that function (P01).

| Store | Exact text |
| --- | --- |
| Valkey budget hash `NS:month:YYYY-MM` | Fields `s:DAY:client:X`, `s:MONTH:team:Y`, `a:YYYY-MM:DD:HEX32`. Terms are the sorted scope names in compact JSON. The Rust copy of the Lua script was compared today and is identical |
| Valkey minutes `forgebench:minutes:v1:{hex}:active`, `:pending` | SHA-256 of a compact JSON policy, limits and members in the source order |
| Valkey slots `forgebench:slots:v1:{hex}` | SHA-256 of sorted compact JSON `[clients, teams, members]` |
| Valkey replay `forgebench:idempotency:v1:{hex}:*` | Three SHA-256 values and a policy string. Reply payload is JSON with base64 |
| SQLite keys | `models` and `operations` as sorted JSON with default separators |
| SQLite budget | Scope names `["calendar-v1",...]` in compact JSON. Amounts as decimal text. Identity also in `FILE.ledger-id` |
| SQLite minutes | The whole policy as JSON with default separators, compared as text at startup |
| SQLite replay | `user_version` 1, triggers that count entries and bytes |
| Idempotency fingerprint | Sorted compact ASCII JSON of `[path, body, headers, ...]`. Floats print as Python prints them (`1e-05`, `1e+16`, `1.0`), integers have no size limit |
| Stored responses, files, batches | Fernet ciphertext, owner fingerprints, key proof row |

If two halves disagree on one character, an idempotency key stops matching and a retried call is sent and billed twice. P01 therefore carries the highest test count in wave 1.

## 4. What the prototypes already prove

- `rust/` and `gate/` (Blood) both pass 321 of 321 against SPEC.md.
- `hybrid/` (Blood front, Python behind it) ends every check the way its own Python fallback run does (255 pass, 64 declared differences of 319).
- Two lab rounds put Rust at 0.06 ms of CPU for a short call against 0.36 ms for Python, and 1.6 ms against 8.6 ms for a 1 MB Chat body. Other agents shared the machine, so treat these as indicative.
- The hybrid's three messages between halves are worth keeping: **plan** (Python says what the front may serve and why not), **grant** (Python answers for one key digest), **conclude** (Python finishes an attempt from a reply the front already received, without sending again).

## 5. Rulings needed on behaviour differences

The prototype and Python differ here. The recommended column is what the native gateway does now. The owner decided 9.2 and 8.14 on 28 December. Everything else holds until the owner says otherwise. "Python today" is the frozen last commit da69989.

| Check | Python today | Prototype | Recommended |
| --- | --- | --- | --- |
| 9.1, 9.6, 9.14: provider answers with an error | Hold stays pending | Hold released | Keep Python. The guide promises that a provider's 400 alone never releases money |
| 9.2, 9.16: provider is too busy (429, 529, or OpenAI's own 503 with the code `server_is_overloaded`; a complete JSON object that names no usage) | The same as recommended | Hold released | **Release at once, charge nothing.** The owner's decision of 28 December. Exact answers in blood/SPEC.md rule 9. Also for the creation of a stored response and the submission of a batch. Tokens go back to the minute limit and the request stays counted, so request limits still bound a client that provokes such answers |
| 9.4, 9.5: connection failed before any byte left | Hold stays pending | Released | Release. The new client can prove that nothing was sent. Announce it |
| 9.3: client leaves a buffered call | Call finishes and settles | Call cancelled, hold pending | Keep Python. Cancelling creates holds someone must reconcile |
| 8.14: client leaves a stream | Hold stays pending | Hold stays pending | **Charge what arrived, release the rest at once.** The owner's decision of 28 December. The provider's counters so far win; without them the estimated input and the output that arrived are charged. Bedrock Chat is read to its end first, because Bedrock goes on and bills all of it. The hold stays if the provider broke the stream, if it was already ending with an error, or if the gateway stops. Details in crates/gw-attempts/README.md |
| Stream order: a stream that the gateway ends as broken, with usage in it | By network reads: an event that shares a read with the broken one can be dropped, and usage after it can count | By network reads | By the order of events alone. Usage before the broken event counts, usage after it doesn't. After a refusal by a tool rule or a conversion the provider's stream itself is sound, so later usage is still read, for 64 KiB, 128 events or 1 second at most |
| 9.9: a tool call that the request didn't allow, in a stream | 502 before the first content, hold kept. After it, the call passes | The same | Keep Python |
| 8.8: usage in a chunk that has choices | Hold kept | Settled | Keep Python |
| 4.1: estimate | Script-aware estimate, output limit may be required | Bytes divided by four | Keep Python exactly |
| 3.3: duplicate JSON keys | Last value wins on most routes | 400 | Reject. Raw forwarding is only safe if both sides read the same value. Announce it |
| 3.5: nesting deeper than 512 | Accepted | 400 | Reject |
| 3.7: model missing | 400 | 404 | Keep Python |
| 3.8: Chat for an Anthropic alias | Translated | 404 | Keep Python |
| 6.1: headers to providers | Sends `user-agent: python-httpx`, forwards `anthropic-beta` | Fixed small set | Forward `anthropic-beta`. Send a fixed product user agent |
| 6.4: unknown Chat fields | 400 | Forwarded | Keep Python. Unknown fields can carry charges |
| 7.1: alias in Messages replies | Restored | Not restored | Keep Python |
| 8.2: first Chat event | Held until the second when no tools were declared | Sent at once | Keep the check. It can still fail over before the first byte |
| No check: a request that a translated provider can't serve | Refused after admission, uses up one request of the minute limit | Not covered | Refuse before admission. Nothing is used up |
| 2.6, 2.8: header and body size | No limit | 64 KiB, 16 MiB | Limit both, body default 64 MiB and configurable. Several inline images can pass 16 MiB |
| 2.3, 10.2: odd framing | Lenient, or the server's own error | Strict 400 | Strict |

One more change needs a warning: **limits kept in memory become stricter.** Python workers each count alone, so four workers allow up to four times `client_limits`, pool RPM and concurrency. One native process counts once. Operators who tuned around this must be told before the switch.

## 6. Proposals to drop, simplify or merge

All of these need the owner's yes. Lines are Python lines that would not be ported.

| ID | Proposal | Why | Lines |
| --- | --- | --- | --- |
| D1 | Drop `create_app` hooks and custom registries. Keep leased grants through a local grant feed (P30) | Hooks are Python callables. Contributing notes already call them unsupported. The guide's own use case is a publisher that refreshes grants | about 450 |
| D2 | Drop `httpx` or `aiohttp`, JSON decoder and text counter choices. Accept the variables, log once that they do nothing | One native client and parser replace them | 412 plus 768 of C |
| D3 | Drop worker processes. One process, `--workers N` means threads. Keep the flags | Threads share pools, limits and connections | about 750 |
| D4 | Pipelined Valkey becomes the only mode. Keep allowances off by default | Already the faster path in the lab | about 100 |
| D5 | Drop the shared-project batch mode (`FORGEBENCH_BATCH_API_KEY`). Keep managed batches | Two implementations of one route, and this one has no budgets, clients or ownership | about 250 |
| D6 | Never port file-based slots. Accept `client_concurrency_dir`, enforce the caps in memory and say so at startup | Only needed to share caps between processes on one host. Until Python is gone, each half counts alone | 84 |
| D7 | Drop `/v1beta/interactions` | One model family, refuses budgets, text only | 201 |
| D8 | Fix the reply contract at `enforce`. Drop `off` and `observe` | One behaviour to test. The default is already `enforce` | about 60 |
| D9 | Merge the 13 OpenAI-format Chat providers into one table with per-provider rules | They already share a wire format. No provider needs to be dropped | about 300 |
| D10 | Merge Azure replica lists into pools. Keep the list syntax | Two failover mechanisms, one of which needs special transport code | about 150 |
| D11 | Drop price types that no policy file can select: `MessagesRates`, `OpenAIChatRates`, two per-client hooks, `MemoryBudget`, single-hash `provision` | The policy builds only `TextRates`, embeddings and speech prices. Stored responses still need `OpenAIResponsesRates` | about 250 |
| D12 | Merge seven reconcile tools into `forgebench-gateway ledger ...`. Keep the JSON input and output | Same data, one help text | about 200 |
| D13 | Leave the hosted-only parts of `harness_wire.py` behind (redaction, text capture, old SSE parser) | The gateway itself calls about half of the file | about 300 |
| D14 | Replace the demo with `forgebench-gateway demo`, a built-in mock provider | Python snippets go away with Python | 85 |

D11 also raises a product question. A policy cannot price cached tokens, so cached input is billed at the full input rate. Adding an optional cached rate to `model_prices` would be a new feature. It is out of scope for the port.

**Do not drop**, although they look removable: LiteLLM headers and unversioned routes (migrating customers rely on them [guess]), the model catalog checks, `x-should-retry: false`, and every refusal in the bridges. Each refusal prevents a silent change to what the customer asked for.

## 7. Hosted control plane

### What it uses

The release tool `apps/gateway/release.py` copies reviewed sources into `apps/control-plane/app/` and pins them in `release.lock.json` (rc3, commit `d1d944b`). ADR 0015 chose this so that hosted requests reach a provider without an extra service.

| Measure | Value |
| --- | --- |
| Copied Python files | 163, 35,760 lines |
| Hosted files that import them | 56, using 60 modules directly |
| Copied code those 60 modules need | 93 modules, 21,378 lines |
| Copied code no hosted module needs | 14,382 lines: policy, SQLite, Valkey, `standalone*`, managed objects |
| Hosted test files that import copied code | 410 |

No hosted module outside the copy uses `create_app`, `LeasedClientKeys` or the Valkey stores. No file under `deploy/` starts the copied gateway. The image can still start it through `entrypoint.sh gateway`.

### Callers that block deleting the shared Python source

| Hosted callers | Need | Answer |
| --- | --- | --- |
| `gateway.py`, `harness_gateway.py`, `routers/chat.py`, `routers/harness.py`, `egress/failover.py` | Result types, errors, SSE frames, `Dispatch` | Hardest. Core request path, 12,000 lines around it |
| `providers/anthropic.py`, `openai_compatible.py`, `hosted_*_chat.py`, `hosted_vertex_claude.py`, `hosted_groq_chat.py` | Subclass or wrap private helpers of the adapters | Hard. They depend on underscore names |
| `metering.py`, `call_measure.py`, `routing_path/pipeline.py` | Token and media sizing | Medium. Pure functions, but they decide prices |
| `native_batches.py`, `native_batch_input.py`, `routers/batches.py`, `hosted_response_objects.py`, `native_response_binding.py`, `provider_expenses.py` | OpenAI object and batch contracts | Medium |
| `hosted_embeddings.py`, `hosted_images.py`, `hosted_audio.py`, `hosted_moderations.py`, `embed_rerank_gateway.py`, `voice/duration.py` | Unit adapters | Easy, one call each |
| `routers/gemini.py`, `routers/cost_estimate.py`, `main.py` token counter | Format conversion, local estimates | Easy |

### Recommendation

1. **Hand over now.** Hosted becomes the owner of its copy. Delete the 14,382 unused lines, the `entrypoint.sh gateway` mode and the release tool, and keep the other 93 modules as hosted code. After this, the gateway repository can delete Python without asking hosted.
2. **Later, move sending to the native binary** as a process beside each control-plane worker, over a Unix socket, one provider family at a time. The control plane keeps admission, budgets, audit and credentials. This needs a new decision record because ADR 0015 rejects a second process on the request path. It is outside this plan's packages except P32.

A Python wheel around the native code is the alternative. It keeps one process but brings back a Python package to build and support, which is what the owner wants to end.

## 8. Operator migration

### What stays the same

Same policy file, `FORGEBENCH_GATEWAY_*` variables, key database, SQLite ledger, Valkey ledger and namespaces, routes, aliases, error bodies and metrics names. Unknown policy fields still stop startup. Old module commands map to subcommands:

| Python | Native |
| --- | --- |
| `forgebench-gateway --check` | the same |
| `python -m forgebench_gateway.workers --workers 4 ...` | `forgebench-gateway serve --workers 4 ...`, same flags |
| `python -m ...manage_keys --db X create ...` | `forgebench-gateway keys --db X create ...` |
| `python -m ...provision_budget --db X` | `forgebench-gateway ledger provision --db X` |
| `python -m ...valkey_policy provision ...` | `forgebench-gateway ledger month provision ...` |
| `python -m ...reconcile_policy pending` | `forgebench-gateway ledger sqlite pending`, same JSON |

### Who can run both side by side

| Store in the policy | Side by side? |
| --- | --- |
| Valkey budgets, minutes, slots, replay | Yes, across hosts. Policies must match exactly |
| SQLite keys, budget, minutes, replay | Yes, on one host with a local disk, same user and mode 0600 |
| Minute limits or pools in memory, slots in memory or files | Yes, but each half counts alone, as Python workers do today. Halve the values or move them to Valkey first |
| Chat and embedding caches | Yes, separate caches |
| Stored responses | Yes, on one host. Follow-ups work on either half |
| Managed batches | One half only. Exactly one process may poll and settle jobs |
| Leased grants | Publish each snapshot to both halves |

### Steps

1. **Check.** Run `forgebench-gateway check --against-python` with the production policy. It loads the policy, prints what is not supported yet, and compares fingerprints for minutes, slots and replay with the stored ones without writing.
2. **Shadow offline.** Replay recorded, scrubbed requests through both with the mock provider and compare. Never send live requests twice. That would bill twice.
3. **Side by side.** Start native on another port with the same policy. Send one client's traffic to it at the load balancer, then 1%, 10%, 50%, 100%. Keep each idempotency key's client on one half where possible.
4. **Compare each day.** Pending holds per half, error rates by status, and ledger totals against provider invoices. Native attempts carry `user-agent: forgebench-gateway/VERSION` so provider logs can separate them.
5. **Finish.** Drain Python with `SIGTERM`, wait for its holds to settle, reconcile the rest, then remove it.

### Rollback

Send traffic back to Python and stop native with `SIGTERM`. No data migration is needed in either direction, because native never changes a schema or a key format while Python is supported. That rule holds until one full calendar month after the last Python worker stops. Rollback is not possible for a client that uses a native-only setting, so new settings wait until then too.

**Never** change a cap, price unit, namespace or team membership in the same step as the switch. A changed cap within a period makes both halves refuse with 503.

## 9. Limits of this document

- Traffic and customer counts are guesses. No production data was available.
- Hosted test names were matched to features by file name. Their contents were not reviewed one by one.
- The Rust in INTERFACES.md has not been compiled. This machine has no Rust toolchain, and Docker was out of scope. Compiling it is the first step in WAVES.md.
- Hosted usage was found by reading imports. Code that builds import names at run time would be missed.

## Added ruling request (28 December): implausible provider usage

A provider that reports an absurd token count, by fault or on purpose, is charged at face value in Python and in the prototypes, so one bad reply can use up a client's budget. Proposal: when reported usage is more than a configurable multiple of the request's own bounds (input above one token per body byte, or output above the requested limit), keep the hold and log it instead of settling. This changes Python's behaviour, so it needs the owner's approval. Until then P13 and P12 keep Python's rule and leave one place where the check can be added.

Dependencies accepted by the coordinator on 28 December: `caseless` and `unicode-normalization` (Python-compatible name comparison), `tokio-rustls` in the server too, `crc32fast` (AWS frame checksums), `tokio-rustls` and `socket2` (TLS over tokio, socket options), `rustix` (file owner checks without unsafe code), `getrandom` (OS randomness), `loom` (tests only).

## Added ruling request (28 December): Valkey certificate names

The native client checks that a `rediss://` server's certificate matches its host name. redis-py 5.2.1, used by the Python gateway, doesn't check the name by default. Recommendation: keep the check in native, and turn it on in Python as well in the next release, with a release note. An address missing from its certificate will stop connecting until the certificate or address is fixed.

## Decided (28 December): retries

SDKs repeat a 502 and most other 5xx by themselves, so a customer could pay twice. What the native gateway does now:

**What it tells the client**

| Answer | `x-should-retry: false` |
| --- | --- |
| The provider answered with success, but its answer can't be delivered (unreadable, broken off, refused by a check) | Always, for every operation and format. The provider has done the work |
| The provider's own error says `x-should-retry: false` | Passed on. Any other value, `true` included, is dropped |
| Our own 401 (key) and 403 (model, operation, tool, team) | Always. Not for a 503 from a key store that can't be read, and not for limits |
| Stored responses, files and batches | On every answer, as in Python |
| Compaction | On every error, as in Python |

An error that a provider answered also carries that provider's request ID as `x-upstream-request-id`: 1 to 128 letters, digits, `-` or `_` that share no eight characters with a credential. `x-request-id` stays our own. An error passed on to an Anthropic client keeps `"type": "error"` at the top.

**What it repeats itself**

| Case | Second try |
| --- | --- |
| No connection to the provider | Up to `FORGEBENCH_GATEWAY_MAX_ATTEMPTS`, only while no byte was sent |
| Ordered Azure replicas | The next one, within the same number of attempts and only while it is proven that nothing was sent |
| Pool with `retry_on_429`, Chat and Messages | One other member after a plain 429 without usage. Each send has its own hold. Not if the provider advises against it, because all members share one provider |
| Anthropic refuses the signature of an old thinking block (400) | Once, without those blocks, in the same hold. The first send counts as possibly billed, so a second answer of "too busy" doesn't release the hold |

`x-litellm-num-retries: 0` from the client turns all four off.

## Added ruling requests (28 December): tool checks and cache writes

- **Tool permission checks on Messages and buffered Chat.** The second reader showed that Python forwards unknown members of a reply, so a blocked tool call could hide in an unusual field or in a differently spelled `Name`. A normal provider doesn't send this; a compromised or custom endpoint could. The native version now forwards only known members on aliases with tool rules. Recommendation: do the same in Python. Cost: new provider fields disappear on those aliases until they are listed.
- **Cache writes on flat text prices.** Python and native bill them at the plain input rate, although INTERFACES.md called such prices unusable. Anthropic charges more for cache writes, so spend can be under-counted. Recommendation: document it now, and require cache prices for Claude in a later policy version.

## Added ruling request (28 December): size limit for buffered replies

Native refuses a buffered provider reply above 256 MiB; Python has no limit, so one reply can exhaust the server's memory. Recommendation: keep the limit and make it configurable.

## Added ruling request (28 December): two operator commands for batches

`ledger reconcile` for batches gains `abandon`, which refunds a submission that never reached the provider, and `deletes`, which resolves deletions whose answer was lost. Python has neither. `abandon` believes the operator, so a wrong statement releases money. Recommendation: keep both, and require the operator to name the batch and confirm that the provider has no record of it.
