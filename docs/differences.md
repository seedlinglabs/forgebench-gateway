# Differences that an operator will notice

The full reasons are in [PORT_MAP.md](../PORT_MAP.md), section 5. The owner still has to confirm some of them.

## Not supported

| What | What happens |
| --- | --- |
| Gemini Interactions (`/v1beta/interactions`) | 503. **Check first** |
| Files and batches with one shared provider key (`FORGEBENCH_BATCH_API_KEY`) | A line in the log at the start, and 503. Managed batches (`managed_batches`) work. **Check first** |
| An application of your own around `create_app` or `from_environment` | Those are Python interfaces. `"key_source": "external"` works, but the keys come over the [grant feed](../crates/gw-grant-feed/README.md) instead of a Python object. Without the feed it doesn't start. **Check first** |
| `client_concurrency_dir` shared with other processes | The limits hold inside this process only. The log says so. **Check first** |
| macOS, Windows, Alpine as a host | No build |

## Limits and money

| What | Python | Native |
| --- | --- | --- |
| Limits kept in memory (`client_limits`, concurrency and replica limits without a store) | Each worker counts alone, so 4 workers allow up to 4 times as much | The process counts once. Limits become as strict as they are written. **Check first** |
| The connection to a provider fails before any byte is sent | The reserved money stays pending | Released, and the idempotency key is free again |
| A request that a translated provider can't serve | Uses up one request of the minute limit | Refused first, uses up nothing |
| A budget has no room only because of running requests | 429 `insufficient_quota` | 429 `budget_busy` with `retry-after`. See [operations.md](operations.md) |
| A provider reports more than 2^64 tokens | Charged | Stays pending |
| A client leaves a stream before its end | The reserved money stays pending | What had arrived is charged, the rest is released. See [budgets.md](budgets.md) |
| A stream breaks after web searches | The hold stays as it was | A second hold covers what the searches can have cost |
| `gpt-4o-mini` and `gpt-4.1-mini` with web search | The fixed 8,000 tokens a search are always added to the charge | Only if the reported input can't contain them. The hold has them beside the found text |
| `web_search_forbidden` in the policy | Doesn't start | Takes web search out of requests. **Check first** |
| A budgeted request with an option or a kind of content that nobody knows | Passed on, without a price | 400. See [budgets.md](budgets.md) |
| Cached input, cache writes and long prompts under a budget | All input at `input_per_token` | At their own prices. See [budgets.md](budgets.md). New settings for them stop a Python gateway that reads the same policy |
| Images with `"detail": "low"` through another provider than OpenAI | Holds 2,833 tokens for OpenAI models | Holds the largest size |
| A field that only the gateway reads, such as `trace_id` | Counts toward the strict hold | Isn't sent and doesn't count |

## Requests that are refused now

| What | Answer |
| --- | --- |
| The same key twice in a JSON object | 400. Python took the last one |
| JSON nested deeper than 512 levels | 400 |
| A body above 64 MiB | 413. Change it with `--max-body-bytes` |
| Too many large bodies at once | 429 for one client's share, 503 for all. See [limits.md](limits.md) |
| A head above 64 KiB or 256 lines | 431 |
| A body that arrives too slowly | 408 after 30 s, plus 1 s for each 16 KiB |
| Broken HTTP framing, for example two lengths | 400, and the connection closes |
| A provider's buffered reply above 256 MiB | 502, and the money stays pending |

## Clients and tools

| What | Python | Native |
| --- | --- | --- |
| An error that came from a provider | Only our own `x-request-id` | Also the provider's, in `x-upstream-request-id` |
| A failed call | No line in the log | One line with both IDs. See [operations.md](operations.md#find-a-failed-call) |
| An alias with `tool_allowlists` on `/v1/responses` (OpenAI only) | 403 | Works, also streamed and with Codex. See below. **Check first** |
| OpenAI's `prompt_cache_options` on `/v1/responses` | 400 | `ttl` (`30m`, `12h`) and `mode` are passed on. With a budget, 400 for a model whose price for the longer time isn't known |

**Tool lists on Responses.** The list covers functions and custom tools, in `tools` and in Codex's `additional_tools`. A tool in a namespace needs both names on the list: `functions` and `exec` for `functions.exec`. With `functions`, `clock`, `exec` and `sleep` on the list, `clock.exec` would pass too, because the list has no pairs. Everything a provider runs itself is refused, so web search has to be off: `web_search_forbidden` for the alias, or `web_search = "disabled"` in Codex. The request needs `"store": false`, which Codex sends. Calls of earlier turns count as well, and a reply with another call ends with the code `tool_response_blocked`, although it is paid. In a stream that is a `response.failed` with `invalid_prompt`, because Codex would try again, and pay again, five times after anything else.

Codex sends its whole tool list every time, so all of it must be allowed. `exec` runs any command or script on the user's computer. A list that has it limits what the model can name, not what it can do.

## Connections

| What | Python | Native |
| --- | --- | --- |
| Valkey over TLS (`rediss://`) | Doesn't check the host name | Checks it. An address that isn't in the certificate stops working. **Check first** |
| CA certificates | Uses its own list if the system has none | Needs the system's, `SSL_CERT_FILE` or `SSL_CERT_DIR`. A file that can't be read stops the start |
| `User-Agent` at the provider | `python-httpx/...` | `forgebench-gateway/VERSION` |
| Idle client connections | Closed after 5 s | After 75 s. `--keep-alive 5` brings the old value back |
| `GET /v1/models/{alias}` | No `cache-control` | `cache-control: private, no-store` |

## Settings that do nothing now

`FORGEBENCH_GATEWAY_HTTP_TRANSPORT`, `_JSON_DECODER`, `_TEXT_COUNTER`, `_REQUEST_ENGINE` and `valkey_pipeline` chose between Python packages. They are still checked, and the log says that they do nothing. The same goes for `--loop`, `--http`, `--stuck-timeout`, `--log-level`, `--no-proxy-headers` and `--forwarded-allow-ips`.

No extra packages are needed for metrics, Valkey, stored responses, Bedrock streams or local token counts. The two vocabulary files for `FORGEBENCH_GATEWAY_TOKENIZER_DIR` are still yours to supply.
