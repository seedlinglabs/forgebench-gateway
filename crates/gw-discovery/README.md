# gw-discovery

What the gateway answers or observes without a provider (package P25). No HTTP server code: P14 authenticates, reads bodies and mounts these on routes.

| Need | Call |
| --- | --- |
| `GET /v1/models`, `/v1/models/{alias}` in OpenAI and Anthropic form | `Discovery::list`, `retrieve` |
| `GET /v1/model/info`, `/v1/model_group/info`, `/v1/utils/supported_openai_params` | `model_info`, `model_group_info`, `chat_params` |
| `GET /v1/key/info` | `serves_key_info`, `key_info` |
| `GET /v1/usage/self` | `serves_self_usage`, `check_usage`, then `Discovery::usage` with the store's balances |
| `POST /v1/utils/token_counter` | `check_estimate`, `plan_count`, `CountPlan::count`, charge, `CountPlan::reply` |
| `POST /v1/cost/estimate` | `serves_quotes`, `check_estimate`, `plan_quote`, charge, `quote` |
| `GET /metrics` | `Metrics::watch` around every request, `MetricsAccess::scrape` |
| Chat and embedding caches | `cacheable_target`, `ChatCache`, `EmbeddingCache` |

`Discovery::new(&config)` works everything out once. Each method then only filters by the caller's grants. A failed call returns a `Refusal`, which renders in the client's dialect.

## Security

- An alias the caller may not use gets the same answer as an unknown one, in lists, details, cursors and estimates.
- A cache key is a SHA-256 over a random value per cache, the digest of the caller's key, the client ID and the exact body. Chat adds the reply contract and the upstream model. The shared token is never cached.
- An entry is written only after settlement, and only from a complete reply whose headers allow reuse. Waiting requests get no error and no reply of another request, only the stored entry.
- Metric labels come from fixed lists: 19 operations and 4 outcomes. `/metrics` accepts only the operator's token.

## Differences from Python

| Case | Python | Here |
| --- | --- | --- |
| Metrics | One set per worker | One set for the process |
| `GET /v1/models/{alias}` in OpenAI form, and the 422 for a bad `healthy_only` | No `cache-control` | `private, no-store`, like the other answers |
| Order of `daily` and `monthly` in the usage report | As in the policy file | As the store returns them. `Caps` doesn't keep the order |
| Embeddings cache without `coalesce`, body with a repeated key | May be cached | Never cached |
| Embeddings reply whose field names contain JSON escapes, or with a token count of 2^64 or more | May be cached | Never cached |

## Tests

`./run.sh NAME COMMAND` runs a command in the build container. The image has no `prometheus_client`, so `run.sh` mounts version 0.27.0, the one the gateway pins, from `GW_PROM`. Python is required: without it the tests fail, they don't skip.

| Test | Compares |
| --- | --- |
| `discovery` | Status, exact body and headers of 8 requests per generated setup, through the whole Python application |
| `names` | Mode and Chat parameters of real and damaged model names, and that the generated table is current |
| `cache` | Which requests and replies are cached, and random schedules in virtual time with expiry, eviction, refresh, failures and cancellation |
| `metrics` | The whole text output for random event histories, and the scrape endpoint |

`GW_CASES` and `GW_SEED` choose how many and which. If the Python adapters change, run `python3 tests/tables.py > src/chat_params_table.rs`.

## Dependencies

The `gw-*` crates for shared types, configuration, prices, token counts and the cache key. `tokio` for waiting, `sha2` for digests, `rand` for scopes and reply IDs, `base64` to check vectors, `bytes` for bodies.
