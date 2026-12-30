# Configuration

Everything is read once, at the start. `forgebench-gateway check` finds mistakes and opens every store, without
sending anything to a provider. A message names the setting and never shows its value.

## Environment

| Variable | Meaning | Default |
| --- | --- | --- |
| `FORGEBENCH_GATEWAY_MODELS` | JSON object from alias to `provider/model`, or to a [pool](#several-keys-for-one-model) | Required |
| `FORGEBENCH_GATEWAY_TOKEN` | One token that all clients share. Not together with a policy file | Required without a policy |
| `FORGEBENCH_GATEWAY_POLICY` | Absolute path of the [policy file](#policy-file) | |
| `FORGEBENCH_GATEWAY_RPM`, `FORGEBENCH_GATEWAY_TPM` | Requests and tokens per minute for the whole gateway | No limit |
| `FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S` | Seconds a provider has for a call | 300 |
| `FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S` | Seconds a stream may be silent | |
| `FORGEBENCH_GATEWAY_STREAM_START_TIMEOUT_S` | Seconds a provider may take to begin a stream. Reasoning models can need minutes | The request timeout |
| `FORGEBENCH_GATEWAY_MAX_ATTEMPTS` | 1 to 3. How many Azure replicas may be tried | 1 |
| `FORGEBENCH_GATEWAY_VALKEY_URL` | `redis://`, `rediss://` or `unix://` address for every Valkey store | |
| `FORGEBENCH_GATEWAY_BUDGET_URL` | The same, if only budgets are in Valkey | |
| `FORGEBENCH_GATEWAY_METRICS_TOKEN` | Turns on `GET /metrics` and is its token | Off |
| `FORGEBENCH_GATEWAY_TOKENIZER_DIR` | Folder with `cl100k_base.tiktoken` and `o200k_base.tiktoken`, for local token counts | |
| `FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES` | `1` also serves the routes without `/v1` | Off |
| `FORGEBENCH_GATEWAY_LITELLM_CORRELATION` | `1` adds the correlation headers that LiteLLM clients read | Off |
| `FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION` | `preview`, `latest` or `v1` | |
| `FORGEBENCH_STORED_RESPONSES_KEY` | Fernet key for `stored_responses` | |
| `FORGEBENCH_BATCH_STORAGE_KEY` | Fernet key for `managed_batches` | |
| `FORGEBENCH_BATCH_POLL_SECONDS` | How often to ask about open batches: 10 to 3600, or 0 for never | 60 |
| `BATCH_FILE_MAX_BYTES`, `BATCH_MAX_LINES` | Lower limits for a batch file | 4 MiB, 1000 |
| `VOICE_MAX_UPLOAD_BYTES`, `VOICE_MAX_AUDIO_SECONDS` | Limits for an audio upload | 25 MiB, 600 |
| `HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, `NO_PROXY` | Proxy for providers, also in lowercase | |
| `SSL_CERT_FILE`, `SSL_CERT_DIR` | CA certificates in place of the system's | |

Settings of the [grant feed](../crates/gw-grant-feed/README.md), which replaces the key database:
`FORGEBENCH_GATEWAY_GRANT_FEED`, `FORGEBENCH_GATEWAY_GRANT_FEED_TOKEN`, `FORGEBENCH_GATEWAY_GRANT_FEED_TLS_CERT`,
`FORGEBENCH_GATEWAY_GRANT_FEED_TLS_KEY` and `FORGEBENCH_GATEWAY_GRANT_LEASE_S`.

These are from an earlier version. They are checked and do nothing:
`FORGEBENCH_GATEWAY_HTTP_TRANSPORT`, `FORGEBENCH_GATEWAY_JSON_DECODER`, `FORGEBENCH_GATEWAY_TEXT_COUNTER` and
`FORGEBENCH_GATEWAY_REQUEST_ENGINE`. `GATEWAY_RESPONSE_CONTRACT` does nothing either: a reply that calls a tool
nobody offered is always refused. `FORGEBENCH_BATCH_API_KEY` belongs to a batch mode that no longer exists. Use `managed_batches`.

`forgebench-gateway serve --help` lists the options for addresses, threads, TLS, memory and stopping.

## Providers

A route is `prefix/model`. Set the key, and the place where one is listed.

| Prefix | Credential | Other required settings | Operations |
| --- | --- | --- | --- |
| `anthropic` | `ANTHROPIC_API_KEY` |  | Chat, Messages, Messages token count |
| `anthropic_compatible` | `ANTHROPIC_COMPATIBLE_API_KEY` | `ANTHROPIC_COMPATIBLE_HOST` | Messages |
| `azure` | `AZURE_API_KEY` | `AZURE_OPENAI_RESOURCE` | Chat, Embeddings, Responses |
| `azureai` | `AZUREAI_API_KEY` | `AZURE_AI_RESOURCE` | Chat with plain text |
| `bedrock` | `BEDROCK_API_KEY` | `BEDROCK_REGION` | Chat with text and function tools |
| `bedrock_mantle` | `BEDROCK_MANTLE_API_KEY` | `BEDROCK_MANTLE_REGION` | Responses |
| `cohere` | `COHERE_API_KEY` |  | Chat with plain text, Embeddings, Rerank |
| `deepgram` | `DEEPGRAM_API_KEY` |  | Transcription |
| `deepinfra` | `DEEPINFRA_API_KEY` |  | Embeddings |
| `deepseek` | `DEEPSEEK_API_KEY` |  | Chat |
| `elevenlabs` | `ELEVENLABS_API_KEY` |  | Speech |
| `fireworks_ai` | `FIREWORKS_AI_API_KEY` |  | Embeddings, Rerank |
| `gemini` | `GEMINI_API_KEY` |  | Chat, Embeddings |
| `groq` | `GROQ_API_KEY` |  | Transcription, Chat |
| `jina_ai` | `JINA_AI_API_KEY` |  | Embeddings, Rerank |
| `minimax` | `MINIMAX_API_KEY` |  | Chat |
| `mistral` | `MISTRAL_API_KEY` |  | Transcription, Chat, Embeddings, Moderation, OCR |
| `moonshot` | `MOONSHOT_API_KEY` |  | Chat |
| `nvidia` | `NVIDIA_API_KEY` |  | Chat |
| `openai` | `OPENAI_API_KEY` |  | Speech, Transcription, Audio translation, Chat, Embeddings, Image edits, Image generation, Moderation, Responses, Responses compaction, Responses input token count |
| `openai_compatible` | `OPENAI_COMPATIBLE_API_KEY` | `OPENAI_COMPATIBLE_HOST` | Chat |
| `openai_compatible_embeddings` | `OPENAI_COMPATIBLE_API_KEY` | `OPENAI_COMPATIBLE_HOST` | Embeddings |
| `openai_compatible_responses` | `OPENAI_COMPATIBLE_API_KEY` | `OPENAI_COMPATIBLE_HOST` | Responses |
| `openrouter` | `OPENROUTER_API_KEY` |  | Chat, Embeddings, Responses |
| `sarvam` | `SARVAM_API_KEY` |  | Chat |
| `together_ai` | `TOGETHER_AI_API_KEY` |  | Chat, Embeddings |
| `vertex` | `VERTEX_ACCESS_TOKEN` | `VERTEX_PROJECT`, `VERTEX_LOCATION` | Chat, Embeddings |
| `vertex_express` | `VERTEX_EXPRESS_API_KEY` |  | Chat |
| `voyage` | `VOYAGE_API_KEY` |  | Embeddings, Rerank |
| `vultr` | `VULTR_API_KEY` |  | Chat |
| `xai` | `XAI_API_KEY` |  | Chat, Responses |
| `zai` | `ZAI_API_KEY` |  | Chat |

A `..._HOST` is a DNS name without scheme, port or path. The gateway uses HTTPS on port 443.

## Several keys for one model

```json
{"chat": {"model": "openai/gpt-4o-mini", "strategy": "least_busy", "cooldown_seconds": 30, "deployments": [
  {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_EAST"}, {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_WEST"}]}}
```

| Field | Meaning |
| --- | --- |
| `model` | `provider/model` for all of them |
| `strategy` | `round_robin`, `least_busy`, `latency_based`, `usage_based` or `simple_shuffle` |
| `cooldown_seconds` | How long a failing one is left out, 0 to 3600. Default 0 |
| `allowed_fails` | Failures before that, 0 to 100 |
| `retry_on_429` | Try one other after a 429. OpenAI and Anthropic only |
| `deployments` | 2 to 32 entries |

| Field of an entry | Meaning |
| --- | --- |
| `key_env` | A variable that starts with `FORGEBENCH_DEPLOYMENT_KEY_`. Each entry needs its own key |
| `weight` | 1 to 1000. Default 1 |
| `max_parallel_requests`, `rpm`, `tpm`, `max_input_tokens` | Limits of this entry. `usage_based` needs `rpm` |
| `order` | Lower ones are used first |
| `routing_tag` | For `team_deployment_tags`. On all entries or none |
| `timeout` | Seconds. Can only shorten the general one |
| `resource`, `region`, `project`, `location` | The place, for Azure, Bedrock and Vertex |

## Policy file

A JSON object. Paths are absolute. The databases must belong to the gateway's user, with mode 0600 in a directory
of mode 0700. Make sure that nobody else can write to the policy file.

```json
{
  "version": 1,
  "key_db": "/srv/gateway/keys.db",
  "budget_db": "/srv/gateway/spend.db",
  "client_budgets": {"reports": {"daily": 100000000, "monthly": 2000000000}},
  "model_prices": {"openai": {"gpt-4o-mini": {"text": {"input_per_token": 15, "output_per_token": 60, "reserve_max_output": true}}}}
}
```

Money is a whole number in a unit you choose, the same everywhere in the file. Here it is a hundredth of a
millionth of a dollar.

### Keys and access

| Field | Meaning |
| --- | --- |
| `version` | `1` |
| `key_db` | SQLite file with client keys. Make it with `forgebench-gateway keys` |
| `key_source` | `"external"` in place of `key_db`: keys come over the grant feed |
| `client_teams` | Client to team. Needs at least one setting for teams |
| `team_models`, `team_operations` | Team to a list of aliases or routes. Every team needs an entry |
| `team_deployment_tags` | Team to alias to `routing_tag` |
| `tool_allowlists` | Alias to the function names that it may call |
| `web_search_forbidden` | `clients` and `aliases` whose requests lose web search before they are sent. See [budgets.md](budgets.md) |
| `checked_chat_streams`, `checked_messages` | Aliases whose streams or Messages are checked against that list |
| `messages_via_chat` | Aliases that serve Messages through a Chat model |
| `self_key_info` | `true` lets a client read its own grants |

**Tool lists on Responses.** The list covers functions and custom tools, in `tools` and in Codex's `additional_tools`. A tool in a namespace needs both names on the list: `functions` and `exec` for `functions.exec`. With `functions`, `clock`, `exec` and `sleep` on the list, `clock.exec` would pass too, because the list has no pairs. Everything a provider runs itself is refused, so web search has to be off: `web_search_forbidden` for the alias, or `web_search = "disabled"` in Codex. The request needs `"store": false`, which Codex sends. Calls of earlier turns count as well, and a reply with another call ends with the code `tool_response_blocked`, although it is paid. In a stream that is a `response.failed` with `invalid_prompt`, because Codex would try again, and pay again, five times after anything else.

Codex sends its whole tool list every time, so all of it must be allowed. `exec` runs any command or script on the user's computer. A list that has it limits what the model can name, not what it can do.

### Limits

| Field | Meaning |
| --- | --- |
| `client_limits`, `team_limits` | Name to `{"rpm": N, "tpm": N}` |
| `client_model_limits`, `team_model_limits` | Name to alias to the same |
| `client_limits_db` | SQLite file for these limits. Without a store each process counts alone |
| `client_concurrency`, `team_concurrency` | Name to the number of open requests |
| `client_concurrency_dir` | From an earlier version. Only checked. The limits hold inside one process, or in Valkey |
| `idempotency_db` | SQLite file. Turns on `Idempotency-Key` |

### Money

| Field | Meaning |
| --- | --- |
| `client_budgets`, `team_budgets` | Name to `{"daily": N, "monthly": N}`, in UTC days and months |
| `budget_db` | SQLite ledger |
| `budget_ledger_id` | The ledger's ID, so that a wrong or new file is refused |
| `model_prices` | Provider to model to prices: `text` with `input_per_token` and `output_per_token`, `embeddings_input_per_token`, `speech_per_character`. [budgets.md](budgets.md) has the other fields of `text` |
| `self_usage_clients` | Clients that may read their own spend |
| `cost_estimate_units_per_usd` | A power of ten. Turns on cost estimates |
| `response_cost_header` | `true` adds the cost to replies |

In `text`, `max_output_tokens` is the most a model writes, and `reserve_max_output` holds money for that if the
client sets no limit.

### Valkey

| Field | Meaning |
| --- | --- |
| `valkey_budget_namespace` | Budgets in Valkey in place of `budget_db` |
| `valkey_limits_namespace` | Minute limits in place of `client_limits_db` |
| `valkey_concurrency_namespace` | Open requests |
| `valkey_idempotency_namespace` | Replay in place of `idempotency_db` |
| `valkey_idempotency_max_entries`, `valkey_idempotency_max_replay_bytes` | Its limits. Default 10000 and 0 |
| `valkey_budget_allowances` | `true` takes budget in portions, which saves round trips |
| `valkey_stream_request_ids` | `true` saves the provider's request ID with a stream's hold |
| `valkey_pipeline` | Checked, and does nothing: commands are always sent together |

### Stored objects and caches

| Field | Meaning |
| --- | --- |
| `stored_responses` | Alias to `{"cached_input_per_token": N}`, and optionally `snapshots` and `retain_encrypted_text`. Needs `budget_ledger_id` |
| `managed_batches` | Alias to `"chat"` or `"embeddings"`. Needs `budget_ledger_id` |
| `chat_cache`, `embedding_cache` | `{"ttl_seconds": N}`, and optionally `max_entries` (256), `max_bytes` (8 MiB) and `coalesce`, which lets equal requests wait for one reply |
