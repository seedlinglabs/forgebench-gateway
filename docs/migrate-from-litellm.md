# Migrate from LiteLLM

Use the migration converter to turn a LiteLLM proxy `config.yaml` into a
starter config for ForgeBench Gateway. The converter keeps your model aliases
and reports every setting it cannot map. You supply credentials, recreate
client keys, and set budgets yourself.

This guide covers the native gateway in this repository.

## Prepare

1. Keep LiteLLM running while you test the new gateway.
2. Install PyYAML. The gateway binary does not need it.

   ```sh
   python3 -m pip install -r tools/requirements-migrate.txt
   ```
3. Export a list of your LiteLLM virtual keys and teams with `/key/list` and
   `/team/list`. The converter reads only the YAML file.
4. If your config uses `include`, merge the included files into one file.
   Add any models that LiteLLM stores only in its database.

## Preview the conversion

Run the converter without `--out` to print the report. This command writes
nothing.

```sh
python3 -m tools.migrate_litellm config.yaml
```

The converter works offline. It does not read your environment variables, so
it never resolves `os.environ/NAME` references. It checks the generated routes
against the same provider tables the gateway uses. When `forgebench-gateway`
is on `PATH` or in `target/debug` or `target/release`, it also runs
`forgebench-gateway check`.

The report puts each source setting in one of these groups.

| Group | Meaning | Blocks output |
| --- | --- | --- |
| Required controls not mapped | A control is lost, an alias is withdrawn, or the converter does not know the field. | Yes |
| Other settings not mapped | Behavior changes, but no control is lost. | No |
| Tasks for you | You finish the setup with a checklist or the worksheet. | No |
| Mapped settings | The starter config uses the setting. | No |

Resolve each required control before you continue. To accept the loss, add
`--allow-unmapped`. Use that flag only after you replace the listed controls
or decide that you do not need them. The converter never writes output when
no alias survives.

| Exit code | Meaning |
| --- | --- |
| 0 | Accepted. |
| 1 | Blocked. The converter wrote nothing. |
| 2 | Invalid command arguments. |
| 3 | Invalid input, missing extra, or an output conflict. |

## Write the starter config

```sh
python3 -m tools.migrate_litellm config.yaml --out migration
```

The converter writes two files.

- `gateway.env` holds `export` lines for settings that are not secret.
  Credentials, client authentication, and compatibility flags appear only as
  comments.
- `MIGRATION.md` holds the report, the credential list, the key checklist, and
  the budget worksheet.

If you rerun the same command, it succeeds and leaves the files alone. If you
edited either file, the converter refuses to overwrite it.

### Example

This LiteLLM config defines one pool and one direct route.

```yaml
model_list:
  - model_name: chat
    litellm_params:
      model: openai/gpt-4.1
      api_key: os.environ/OPENAI_EAST
      rpm: 120
  - model_name: chat
    litellm_params:
      model: openai/gpt-4.1
      api_key: os.environ/OPENAI_WEST
      rpm: 120
  - model_name: writer
    litellm_params:
      model: anthropic/claude-sonnet-4-5
      api_key: os.environ/ANTHROPIC_API_KEY
router_settings:
  routing_strategy: usage-based-routing-v2
litellm_settings:
  drop_params: true
general_settings:
  master_key: os.environ/LITELLM_MASTER_KEY
```

The converter writes this `gateway.env`.

```sh
# Starter config converted from LiteLLM. Read MIGRATION.md first.
export FORGEBENCH_GATEWAY_MODELS='{"chat":{"model":"openai/gpt-4.1","strategy":"usage_based","deployments":[{"key_env":"FORGEBENCH_DEPLOYMENT_KEY_CHAT_1","rpm":120},{"key_env":"FORGEBENCH_DEPLOYMENT_KEY_CHAT_2","rpm":120}]},"writer":"anthropic/claude-sonnet-4-5"}'

# Supply these provider credentials from your secret store.
# FORGEBENCH_DEPLOYMENT_KEY_CHAT_1
# FORGEBENCH_DEPLOYMENT_KEY_CHAT_2
# ANTHROPIC_API_KEY

# The gateway needs client authentication before it starts.
# Set FORGEBENCH_GATEWAY_POLICY for per-client keys, or FORGEBENCH_GATEWAY_TOKEN for development.

# Optional settings for existing LiteLLM clients.
# export FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES=1
# export FORGEBENCH_GATEWAY_LITELLM_CORRELATION=1
```

## Supply credentials and authentication

1. Load the generated settings with `. ./migration/gateway.env`.
2. Set each variable in the credential list of `MIGRATION.md` from your secret
   store. The list names the LiteLLM variable that held each key.
3. If the report says a key was stored in plain text, rotate that key.
4. Choose client authentication. The starter config has none, and the gateway
   does not start without it.
   - For per-client keys, limits, or budgets, set `FORGEBENCH_GATEWAY_POLICY`
     to the absolute path of a [policy](configuration.md#policy-file).
   - For development, set `FORGEBENCH_GATEWAY_TOKEN`. Every client then shares
     one token with no per-client limits.

For Bedrock, create an Amazon Bedrock API key. For Vertex, supply an OAuth
access token in `VERTEX_ACCESS_TOKEN` and
replace it before it expires. See [Configuration](configuration.md#providers).

## Recreate client keys

The converter does not reuse `master_key` or import LiteLLM virtual keys.

1. Create a private state directory and set `STATE` to its absolute path.
2. For each LiteLLM key, choose a stable client ID.
3. Create the key. Grant only the aliases and operations that client needs.
   The gateway has no wildcard model grant.

   ```sh
   forgebench-gateway keys --db "$STATE/keys.db" \
     create --client-id reports --model chat \
     --operation /v1/chat/completions --expires-at 1900000000 \
     --out "$STATE/reports.key"
   ```

4. Copy limits and team membership into the policy.
5. Give each client its new key.
6. After cutover, revoke the old keys in LiteLLM.

| LiteLLM key attribute | ForgeBench setting |
| --- | --- |
| `key_alias` or `user_id` | `--client-id` |
| `models` | `--model` |
| `allowed_routes` | `--operation` |
| `expires` | `--expires-at` |
| `rpm_limit`, `tpm_limit` | `client_limits` |
| `model_rpm_limit`, `model_tpm_limit` | `client_model_limits` |
| `max_parallel_requests` | `client_concurrency` |
| `team_id` | `client_teams` |
| `max_budget`, `budget_duration` | `client_budgets` |

## Fill in the budget worksheet

A spend cap in the LiteLLM config blocks conversion, because the starter
config enforces no cap. Fill in the worksheet in `MIGRATION.md` before you
move traffic.

1. Choose one whole-number unit for prices and caps.
2. Enter your own price in each blank cell. The converter never fills in a
   price. Prices found in the LiteLLM config appear in a separate reference
   table.
3. Enter a `daily` cap, a `monthly` cap, or both for each client or team.
   Gateway periods follow UTC. The report flags other LiteLLM periods.
4. Replace caps on the whole proxy, one provider, or one model with client or
   team caps. The policy has no direct equivalent.
5. Write the values into `model_prices`, `client_budgets`, and `team_budgets`.
   Follow [Budgets](budgets.md).

## Check what the converter maps

The converter recognizes common fields from LiteLLM 1.105.1. Any other field
blocks conversion.

### Models

| LiteLLM | ForgeBench |
| --- | --- |
| `model_name` | The same alias in `FORGEBENCH_GATEWAY_MODELS` |
| A prefix that matches a [gateway provider](configuration.md#providers) | The same provider |
| `vertex_ai/`, `azure_ai/`, `nvidia_nim/` | `vertex/`, `azureai/`, `nvidia/` |
| A model name with no prefix | `openai/` |
| `openai/responses/MODEL`, `bedrock/converse/MODEL` | `MODEL` without the LiteLLM routing prefix |
| `custom_llm_provider` | Used as the prefix |
| `api_key: os.environ/NAME` | An entry in the credential list |
| A literal `api_key` | An entry in the credential list with advice to rotate the key |
| `litellm_credential_name` | Values from the matching `credential_list` entry |
| `model_group_alias` | A copy of the target route under the new alias |

The converter withdraws a whole alias in these cases.

- The gateway does not support the provider or the model ID.
- The alias or model contains a wildcard.
- A model name with no prefix and no `api_base` is one that the gateway's
  model lists assign to another provider.
- A later alias needs a different key or destination for the same provider.
  The gateway allows one of each per provider for direct routes.
- The row restricts access with `access_groups`, `team_id`, `tags`, or
  `blocked`.
- The row and its `credential_list` entry set different values for one field.

### Destinations

| LiteLLM | ForgeBench |
| --- | --- |
| `api_base` equal to the provider's fixed endpoint | Nothing to set |
| `azure/` with `https://RESOURCE.openai.azure.com` | `AZURE_OPENAI_RESOURCE` |
| `azure_ai/` with `https://RESOURCE.services.ai.azure.com` | `AZURE_AI_RESOURCE` |
| `bedrock/` with `aws_region_name` | `BEDROCK_REGION` |
| `vertex_ai/` with `vertex_project` and `vertex_location` | `VERTEX_PROJECT` and `VERTEX_LOCATION` |
| `openai/`, `hosted_vllm/`, or `custom_openai/` with `https://HOST/v1` | `openai_compatible/` and `OPENAI_COMPATIBLE_HOST` |
| The same, with `model_info.mode` set to `embedding` or `responses` | `openai_compatible_embeddings/` or `openai_compatible_responses/` |
| `anthropic/` with `https://HOST` | `anthropic_compatible/` and `ANTHROPIC_COMPATIBLE_HOST` |

A compatible host must be a DNS name
served over HTTPS on port 443, at the path the gateway uses. It needs its own
key. An `anthropic_compatible/` alias serves only `/v1/messages`.

The converter withdraws the alias for any other `api_base`, including one
read from `os.environ/NAME`. It never sends that traffic to the public
provider endpoint.

### Pools and routing

Two to 32 rows with the same `model_name` become a
[pool](configuration.md#several-keys-for-one-model). Every row must
use the same provider and model and its own key. Otherwise the converter
withdraws the alias. Pools do not support compatible hosts.

| LiteLLM | ForgeBench |
| --- | --- |
| Each row's `api_key` | A generated `FORGEBENCH_DEPLOYMENT_KEY_*` variable |
| `simple-shuffle` or no strategy | `simple_shuffle` |
| `least-busy` | `least_busy` |
| `latency-based-routing` | `latency_based` |
| `usage-based-routing`, `usage-based-routing-v2` | `usage_based` when every row has `rpm` and no weight other than 1. Otherwise `simple_shuffle`. |
| Other strategies | `simple_shuffle` |
| `weight`, `rpm`, `tpm`, `order`, `max_parallel_requests` | The same deployment field |
| `model_info.max_input_tokens` with `enable_pre_call_checks` | `max_input_tokens` |
| `cooldown_time` from 1 to 3600 | `cooldown_seconds` |
| `allowed_fails` with a positive `cooldown_time` | `allowed_fails` |
| `router_settings.timeout` or `litellm_settings.request_timeout` | `FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S` |
| `num_retries: 0` | The gateway default of one attempt |

On a single row, `rpm`, `tpm`, and `max_parallel_requests` block conversion.
Move those limits into `team_model_limits`, `client_model_limits`, or a
concurrency setting in the policy.

### Settings left behind

| LiteLLM | Result |
| --- | --- |
| `fallbacks` and the other fallback settings | Required. See below. |
| `guardrails`, `custom_auth`, `allowed_ips`, `pass_through_endpoints` | Required |
| `max_budget`, `budget_duration`, `provider_budget_config` | Required. Listed in the budget worksheet. |
| `master_key`, `database_url` | Task for you. See the key checklist. |
| `input_cost_per_token`, `output_cost_per_token` | Task for you. See the budget worksheet. |
| `callbacks`, `success_callback`, `failure_callback` | Not mapped. Set `FORGEBENCH_GATEWAY_METRICS_TOKEN` and scrape Prometheus metrics from `GET /metrics`. |
| `cache`, `cache_params` | Not mapped. Use `chat_cache` or `embedding_cache` in a policy. |
| `drop_params`, `set_verbose` | Not mapped |
| `num_retries` above 0 | Not mapped. Review `retry_on_429` on an OpenAI or Anthropic pool. |
| `redis_*` | Not mapped. Each worker keeps its own pool counters. |

## Why fallbacks stay unmapped

In ForgeBench Gateway, each alias reaches one provider and one model. Client
grants, tool rules, and prices depend on that pairing. A fallback to another
model would send a request somewhere the alias does not name. The converter
therefore reports fallbacks as required and never turns them into extra
aliases.

You have two options.

- To fail over between keys or regions for the same model, put those rows
  under one `model_name` so they form a pool.
- To fail over to a different model, choose the other alias in your client.
  Give the client a grant for that alias.

## Move clients

1. Run `forgebench-gateway check`, then start the gateway with `forgebench-gateway serve`.
2. Point a test client at the gateway. Use `http://127.0.0.1:8000/v1` for the
   OpenAI SDK and `http://127.0.0.1:8000` for the Anthropic SDK.
3. If a client calls paths such as `/chat/completions` without `/v1`, add
   `/v1` to its base URL. If you cannot change the client, uncomment
   `FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES=1`. That flag exposes a fixed set of
   paths outside `/v1`, so check your ingress rules first.
4. If a client reads `x-litellm-call-id`, uncomment
   `FORGEBENCH_GATEWAY_LITELLM_CORRELATION=1`. The gateway generates its own
   ID. See [Configuration](configuration.md#environment).
5. Send a small request to each alias.
6. Keep one spending authority during cutover. See [Budgets](budgets.md) and [Run it](operations.md).

## Differences clients can notice

- **Z.ai output limits.** The gateway maps `max_completion_tokens` to Z.ai's
  `max_tokens`.
- **Routing fields in the body.** The gateway returns HTTP 400 for body fields
  such as `api_base`, `api_key`, `timeout`, `num_retries`, and `extra_headers`.
- **Timeout and retry headers.** `x-litellm-timeout` and
  `x-litellm-stream-timeout` can shorten a deadline. Only
  `x-litellm-num-retries: 0` has an effect.
- **Retries and timeouts.** LiteLLM retries twice by default. The gateway
  makes one attempt and waits 300 seconds by default.
- **Unsupported parameters.** The gateway has no `drop_params` switch. Check
  `GET /v1/utils/supported_openai_params?model=ALIAS` and the
  [provider list](configuration.md#providers).
- **Cost data.** Cost estimates need prices and `cost_estimate_units_per_usd`
  in a policy. See [Budgets](budgets.md).
- **Errors.** Compare gateway errors with the ones your clients handle. See
  [Run it](operations.md).

## Roll back

Keep the LiteLLM deployment and its keys until cutover is complete. To roll
back, stop new requests to ForgeBench Gateway and let active calls finish.
Reconcile spend, then point clients back at LiteLLM with their old keys.
