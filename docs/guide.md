# Gateway guide

Start with the [offline chat](#run-a-chat-offline) or [connect a model](#configure-one-model).
For shared deployments, see [storage and policy](#managed-storage-and-shared-policy-state),
[replicas](#balance-traffic-between-equivalent-replicas) and
[tool permissions](#limit-which-functions-an-alias-can-call).

Run the examples from the extracted project root in a Python 3.12 or 3.13
virtual environment. If you already installed the gateway, skip this step.
For a source copy, install the base dependencies first.

```sh
python -m venv .venv
. .venv/bin/activate
python -m pip install -r requirements-standalone.txt
```

## Run a chat offline

Run the demo from the environment where you installed the gateway.

```sh
python -m forgebench_gateway.standalone_demo
```

The demo opens no sockets. It uses synthetic credentials, shows the 401
response for a missing key, then checks that a streamed reply matches the
buffered one. Use `create_app(environ=settings, mock_provider=reply)` in your
own tests and start the app lifespan before making requests. The mock only
covers pooled provider traffic. Storage clients have their own connections.

### Inspect the provider request

The mock receives the final HTTP request after alias resolution and provider
translation. Run this script to inspect the demo's outgoing requests without
modifying the installed package.

```python
import asyncio
import json

import httpx

from forgebench_gateway.standalone_demo import main, reply


def inspect_chat(request: httpx.Request) -> httpx.Response:
    body = json.loads(request.content)
    assert body["model"] == "gpt-4o-mini"
    if body.get("stream"):
        assert body["stream_options"]["include_usage"] is True
    return reply(request)


asyncio.run(main(mock_provider=inspect_chat))
```

This checks that the gateway translates the `chat` alias and asks for usage
on streaming calls. For direct OpenAI Chat, set `stream_options.include_usage`
to `true` to receive the separate usage event with an empty `choices` list.
Compatible servers can add fields that cause the gateway to forward a usage
event even when the client omits this option. Filtering the event leaves
accounting unchanged.

Use synthetic inputs and the demo's placeholder keys.
The mock sees authentication headers and the full prompt, so avoid logging
the request.

## Optional dependencies

Install the requirements file for each feature you use, from the extracted
folder with the same virtual environment active.

```sh
python -m pip install -r requirements-metrics.txt
```

From the source directory you can also combine extras in one command.

```sh
python -m pip install ".[metrics,valkey]"
```

When installing a wheel, use the wheel path with the extra names in brackets.
For example, from the directory that contains the downloaded wheel, run

```sh
python -m pip install "./forgebench_gateway-1.0.0rc5-py3-none-any.whl[metrics,valkey]"
```

For each `requirements-NAME.txt` below, the matching wheel extra is `NAME`.

| Requirements file | When to install and how to enable |
| --- | --- |
| `requirements-transport.txt` | Set `FORGEBENCH_GATEWAY_HTTP_TRANSPORT=aiohttp` for direct provider connections. Keep the default `httpx` if you need an outbound proxy. Set `FORGEBENCH_GATEWAY_JSON_DECODER=msgspec` independently to opt into the JSON codec. The default is `stdlib`. |
| `requirements-tokenizer.txt` | Enable local Chat token estimates with `FORGEBENCH_GATEWAY_TOKENIZER_DIR`. See the vocabulary requirements below. |
| `requirements-metrics.txt` | Set `FORGEBENCH_GATEWAY_METRICS_TOKEN` to a separate operator secret. Scrape `GET /metrics` directly on each worker with `Authorization: Bearer <operator-token>`. Metrics are disabled by default. |
| `requirements-stored.txt` | Provides `cryptography` for stored Responses and managed OpenAI Files and Batches. Enable them in a managed policy with a pinned SQLite spend ledger. |
| `requirements-valkey.txt` | Provides the `redis` Python client and the `hiredis` parser for shared policy state. Set `FORGEBENCH_GATEWAY_VALKEY_URL` to your Valkey primary and configure the corresponding policy namespaces. |
| `requirements-bedrock.txt` | Adds the EventStream decoder for `"stream": true` Chat Completions on `bedrock/...` aliases. Set `BEDROCK_REGION` and `BEDROCK_API_KEY`. Buffered Converse works with the base dependencies. |

The metrics scrape reports inference request counts, active requests, time to first response
body and request duration. Labels omit models, client IDs and request contents.

### Local Chat token estimates

Set `FORGEBENCH_GATEWAY_TOKENIZER_DIR` to an absolute directory containing
`cl100k_base.tiktoken` and `o200k_base.tiktoken`. Supply both vocabulary files
separately. The gateway verifies their hashes at startup and loads them from
disk. Send an authenticated `POST /v1/utils/token_counter` with a configured
OpenAI or Azure alias, for example `{"model":"chat","prompt":"Hello"}`.
Managed keys need the alias and the `/v1/chat/completions` grant. The endpoint
returns a local estimate in `total_tokens` without calling the provider.

### Speed up estimates for multilingual prompts

The default estimator runs in Python. For long prompts with non-ASCII text,
you can build the optional character counter from the source archive. Use
CPython 3.12 or 3.13, a C compiler and the matching Python development
headers. From the extracted directory, run

```sh
python -m pip install ./gateway_accel
export FORGEBENCH_GATEWAY_TEXT_COUNTER=native
```

Restart the gateway after changing the setting. Native mode requires the
extension at startup. Unset the variable or use `python` to run without it.
Both modes use the same estimates and byte limits. The counter needs no
vocabulary files and does not change the token counter endpoint.

### Speed up large requests

The same extension reads and writes the JSON of large Chat and Messages
requests. Install it as above with `requirements-transport.txt`, then run

```sh
export FORGEBENCH_GATEWAY_JSON_DECODER=native
```

Both packages are required at startup. The gateway accepts the same requests
and sends the same bytes as with `msgspec`, which still handles unusual values,
invalid input and provider replies.

The extension can also check, size and rewrite an ordinary request in one pass,
without building Python objects. This works with any JSON decoder. To turn it on, run

```sh
export FORGEBENCH_GATEWAY_REQUEST_ENGINE=native
```

It covers Chat on direct OpenAI aliases other than GPT-5 and later, o-series, search
and audio models, and Messages on direct Anthropic aliases. Requests with media,
uncommon options or repeated member names take the usual path. So does every request to an
alias with a tool allowlist, several deployments or Messages translation, and every request
if you configure minute limits, idempotency, response caches, managed storage or shared
concurrency slots. Clients see the same responses and budgets see the same amounts.
The provider gets the client's own spacing, member order and number formats, so its
bytes can differ from those of the usual path, but not their meaning.

### Managed storage and shared policy state

Set `FORGEBENCH_GATEWAY_POLICY` to the absolute path of a version 1 JSON
policy and unset `FORGEBENCH_GATEWAY_TOKEN`. Keep `FORGEBENCH_GATEWAY_MODELS`
and the provider credentials. For local keys, `key_db` is a separate absolute
SQLite path in a private state directory. Run
`python -m forgebench_gateway.gateway_core.manage_keys --help` for registry setup and grants.
See the [base policy](../forgebench_gateway/gateway_core/policy.py) for details.

Each worker thread reuses a read-only SQLite connection and queries the key
on every lookup. Committed blocks and revocations apply at the next lookup.
For inference, the worker checks a SQLite key before reading the body. A call
already uploading can still reach the provider. [Leased grants](#accept-grants-from-a-trusted-publisher)
add a second check after the upload.
Start worker processes before the first lookup. Stop all workers before
restoring a backup. For multiple hosts, use [external grants](#accept-grants-from-a-trusted-publisher)
and a shared budget store.

- **Minute limits.** Each worker has its own counters by default. Set
  `client_limits_db` to a dedicated SQLite file to share rolling limits
  on one host. Across hosts, use `valkey_limits_namespace` for fixed UTC
  minutes. Choose one store.
- **Stored Responses and managed Files and Batches.** Create a new spend
  ledger with `python -m forgebench_gateway.gateway_core.provision_budget --db /absolute/private/spend.db`.
  Set `budget_db` and use the printed `budget_ledger_id` in the policy. Set
  client or team budgets and `model_prices` in the same monetary units.
  For stored Responses, map each alias under `stored_responses` to an object
  with a `cached_input_per_token` rate and set a private Fernet key in
  `FORGEBENCH_STORED_RESPONSES_KEY`. Send `"store": true` to `/v1/responses`.
  For managed Files and Batches, map each batch alias to `"chat"` or
  `"embeddings"` under `managed_batches` and set a separate private Fernet key
  in `FORGEBENCH_BATCH_STORAGE_KEY`. This enables `/v1/files` and `/v1/batches`.
  Both features require supported single direct OpenAI targets and client
  grants for the routes used.
- **Valkey.** Use the same primary and namespaces across replicas. Set
  `valkey_limits_namespace` for minute limits, `valkey_concurrency_namespace`
  for concurrent requests, `valkey_idempotency_namespace` for idempotency, or
  `valkey_budget_namespace` for spend. Use the spend namespace in place of
  `budget_db` and `budget_ledger_id`. Valkey spend requires budgets,
  `model_prices`, and a durable, non-evicting primary. Provision each UTC spend
  month before use with `python -m forgebench_gateway.gateway_core.valkey_policy provision --namespace NAME --month YYYY-MM`.
  Use the SQLite spend ledger for stored Responses and managed Files and Batches.
  For busy deployments, see how to [reduce Valkey round trips](budgets.md#reduce-valkey-round-trips).
  With a `rediss://` URL, the gateway checks both the issuer of the server's
  certificate and that it names the host in the URL. Otherwise every call that
  needs Valkey gets a 503. If the URL has an IP address or another name, do one
  of these before you upgrade from 1.0.0rc4 or earlier:
  - Use a host name from the certificate in the URL. If it doesn't resolve,
    add it to your DNS or to `/etc/hosts`.
  - Issue a certificate whose subject alternative names include the name in the
    URL, or an `IP` entry for an address. The common name doesn't count.

  Set `SSL_CERT_FILE` for a private authority. The check can't be turned off.
  To try a name first, run
  `openssl s_client -connect HOST:PORT -verify_hostname HOST -verify_return_error </dev/null`,
  or `-verify_ip` for an address, with `-CAfile` for a private authority.

When `team_budgets` is set, every ID in `client_budgets` must appear in
`client_teams`. Remove obsolete entries or correct mismatched IDs before
starting the gateway. A team member without a personal cap shares only
the team's budget.

A hold is the most that a call can cost, so parallel calls can never spend more
than the budget. [Budgets](budgets.md#strict-and-relaxed-holds) explains how it is
computed, what it means for calls near the limit and how to turn it off for a
model with `"reserve_max_output": false`. Prices are integers per token.

```json
{"input_per_token": 2, "output_per_token": 7, "max_output_tokens": 32768}
```

For Chat, send one positive limit, either `max_tokens` or `max_completion_tokens`.
The hold covers all `n` choices. Messages uses `max_tokens` and Responses
uses `max_output_tokens`. The gateway checks the limit after adapter
normalization. Some adapters merge the two Chat fields. Claude Chat on
Anthropic or Vertex can fill in a large default if you omit the limit.
Set it explicitly to control the reservation. Holds above `2^53 - 1` units
return HTTP 429.
Without a limit, the hold covers the model's longest reply: `max_output_tokens`
from the price, or the gateway's own list for OpenAI, Anthropic and Gemini
models. If neither is known, the request gets HTTP 400.
Verified final usage replaces the hold at once. Token rate limits and cost
estimates keep using the estimated size, not the hold.

For priced text and embedding requests, a local validation error (HTTP 400)
releases the hold when the gateway can verify that it never sent the request.
A provider's 400 alone cannot release a hold. Without confirmed usage, the
estimate stays pending for reconciliation.

For streamed Chat, the gateway can verify final usage for OpenAI, Azure
OpenAI, Gemini, native Vertex Gemini, Vertex Express, Anthropic and Bedrock
when a supported stream ends correctly. Other Chat providers, including
Vertex partner models, leave the hold pending even if the client receives
token counts. Use buffered Chat or [reconcile the hold](#recover-a-pending-spend-reservation).

For streamed Responses on OpenRouter, xAI and Bedrock Mantle, plan to
reconcile pending holds. The gateway cannot verify final usage on these
streams.

### Accept grants from a trusted publisher

An embedded service can refresh key permissions without a local key database.
Set `"key_source": "external"` in the version 1 policy, omit `key_db`, and
leave `FORGEBENCH_GATEWAY_TOKEN` unset. Your ASGI factory supplies the
registry. The host authenticates the publisher and delivers updates to
every worker. A policy file alone cannot connect a dashboard.

```python
from forgebench_gateway.embedding import ClientAccess, LeasedClientKeys, from_environment

keys = LeasedClientKeys(max_age_seconds=7)
gateway = from_environment(client_keys=keys)


def apply_snapshot(snapshot):
    """The host has authenticated the full snapshot for this deployment."""
    grants = {
        bytes.fromhex(item["digest"]): ClientAccess(
            client_id=item["client_id"],
            models=frozenset(item["models"]),
            operations=frozenset(item["operations"]),
            expires_at=item.get("expires_at"),
        )
        for item in snapshot["grants"]
    }
    return keys.publish(
        grants, revision=snapshot["revision"], issued_at=snapshot["issued_at"]
    )
```

Set `FORGEBENCH_GATEWAY_POLICY` to the policy file before creating the app.
The publisher can use `registration_digest(key).hex()` from the same module
to identify each key. Send a complete snapshot with unique digests to each
worker. Validate its origin, destination, revision and contents in the host
before calling `apply_snapshot`. Each 32-byte digest maps to a `ClientAccess` record.
Give each record explicit operation paths and a stable client identifier.
Increment the revision on every fresh read, even if grants did not change.
Use the time of that read in whole Unix seconds. Workers reject future
timestamps and ignore older or repeated revisions. On restart, fetch the
current snapshot from the trusted publisher before accepting traffic.
Check its age before publishing. A newer revision can already be too old
to serve. Gate traffic in the host until the first fresh snapshot arrives.
`/health/readiness` checks application startup and does not attest to grant
freshness.

Omitting a key revokes it on the next lookup on each updated worker. A
worker that misses an update can use its previous grants until the lease
expires. Revisions live in memory, so the host must prevent replay across
worker restarts. When given
`LeasedClientKeys` directly, the gateway checks the grant again after an
inference upload, before replay or dispatch. A changed grant requires a new
request. Use the snapshot lease to refresh access and keep each key's
`expires_at` fixed unless the key's own expiry changes. Already admitted
requests can finish.

Without a fresh snapshot, authenticated requests
fail with HTTP 503 seven seconds after the publisher's read in this example.
Team membership, limits and prices still come from the policy loaded at
startup. Configure budgets there if the deployment must cap spending.
If you require a team mapping or a per-client limit for every caller,
add new client IDs to that policy before publishing their grants.
Only accept `client_id` values assigned to this publisher. Each one selects
the personal and team limits charged on a call. Follow the
[budget change procedure](budgets.md#change-a-budget) to update a used cap.
Stored Responses and managed batches require the local SQLite registry.

### Read shared spending

Run the report in a separate process with read access to the Valkey primary.
Set `FORGEBENCH_GATEWAY_VALKEY_URL` there. Use the policy's
`valkey_budget_namespace` and prefix client and team IDs as shown.

```python
from forgebench_gateway.gateway_core.valkey_policy import primary
from forgebench_gateway.gateway_core.valkey_report import read_calendar_report


async def read_spending(namespace, utc_day):
    scopes = ("client:alex", "team:design")
    async with primary() as client:
        return await read_calendar_report(
            client, namespace, utc_day, daily=scopes, monthly=scopes
        )
```

Pass a UTC `datetime.date` for a provisioned month. The report reads up to
2,048 counters in one transaction. Its `observed_at` comes from the primary.
Each balance includes the limit, committed spend, held amount and remaining
amount in the policy's units. A missing counter (`None`) can mean an unused
limit, an unknown ID or no cap for that period. An uncapped client can spend
against a team limit without a personal counter. Show its personal spend as
unknown. `pending_attempts` covers the whole month, regardless of selection.

Keep the last successful read time visible when reporting fails. Never use
a report to authorize a request or charge the same cost again.

### Recover a pending spend reservation

Stop all writers and back up the ledger first. A request that is still running
can look like an abandoned reservation. Keep input and output private. Provider
request IDs help locate evidence, but do not prove a charge.

For SQLite, list ordinary policy reservations by sending the absolute path on
standard input.

```sh
printf '%s\n' '{"path":"/absolute/private/spend.db"}' |
  python -m forgebench_gateway.gateway_core.reconcile_policy pending
```

Each record gives one `attempt` and its `estimate`, even if the reservation
covers several budgets. Repeat with the returned `cursor` alongside `path`
until it is null, even if a page is empty. Each page examines up to 100 groups.
A positive `conflicts` count means some groups on that page failed validation.
Leave those funds reserved and investigate the ledger separately.
The list excludes older entries without a group binding and reservations owned by managed operations.
For stored Responses, run `python -m forgebench_gateway.gateway_core.reconcile_stored --help`.
For batches, run `python -m forgebench_gateway.reconcile_batches --help`.

Add `path` to a returned record and pass it to the same module with `inspect`.
To settle it, pass that input to `apply` with `actual` in the original integer
units, an opaque `reference` for your evidence, and `evidence` set to
`exact_spend` for positive charges or `confirmed_non_spend` for verified zero
spend. Keep the supporting evidence and reference in your own audit log.
If the outcome is uncertain, leave the reservation pending.

For Valkey, use `python -m forgebench_gateway.gateway_core.reconcile_valkey_policy pending`
with `{"namespace":"NAME","month":"YYYY-MM"}` for the original UTC month.
Pass each returned cursor back as a string until it is `"0"`. Pages can be
empty or repeat records. Keep each complete record, including private client
and team limits, for `inspect` and `apply`. Use the same evidence fields as for
SQLite. A record with `"allowance": true` covers many calls. See
[how to reconcile an allowance](budgets.md#reconcile-an-allowance).

### Compact a text conversation

Use a single direct OpenAI alias with a priced spend budget. Grant the key
both `--operation /v1/responses/compact` and `--operation /v1/responses`.
The shared gateway token and `--all-operations` do not grant compaction.

Send the complete text history to `POST /v1/responses/compact`. Preserve the
returned `output` items in order, including the opaque compaction item. Append
the next turn and pass that list as `input` to `POST /v1/responses` with
`"store": false`. Use the same alias. You can compact that history again.
Tool calls, stored conversation IDs and deployment pools are unsupported.

Compaction is a separate billable request. The gateway rejects marked SDK
retries and idempotency keys on this endpoint. If the connection breaks,
check the ledger before submitting a new request. A missing or invalid usage
report leaves the estimated charge on hold.

## Check startup offline

Run this Python snippet in a fresh process with the dependencies installed.
The two placeholder values satisfy startup validation. HTTPX calls the ASGI
app directly, so the check opens no listener and sends no provider request.

```python
import asyncio

import httpx
from forgebench_gateway.standalone import create_app

settings = {
    "FORGEBENCH_GATEWAY_MODELS": '{"chat":"openai/gpt-4o-mini"}',
    "FORGEBENCH_GATEWAY_TOKEN": "offline-only-gateway-token",
    "OPENAI_API_KEY": "offline-only-provider-placeholder",
}


async def main():
    app = create_app(environ=settings)
    async with app.router.lifespan_context(app):
        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://gateway"
        ) as client:
            response = await client.get("/healthz")
            response.raise_for_status()
            assert response.json() == {"status": "ok"}
            print(response.text)


asyncio.run(main())
```

Expect `{"status":"ok"}`. This endpoint is unauthenticated and checks local
startup only.

To embed multiple gateways, give each app its own string-to-string mapping.
The factory copies it at startup. Omitted application settings stay unset even
when the process has values for them. Use `from_environment(environ=settings)`
to load a `FORGEBENCH_GATEWAY_POLICY` file and its grants. Omitting `environ`
reads the process environment.

Each app selects its provider HTTP transport at startup. If you pass a mapping,
include `FORGEBENCH_GATEWAY_HTTP_TRANSPORT=aiohttp` there to use the optional
transport. An omitted value selects `httpx` even when the process sets
`aiohttp`. Pinned connections always use `httpx`.

Shared provider code uses process-wide settings for
`FORGEBENCH_GATEWAY_JSON_DECODER`,
`FORGEBENCH_GATEWAY_TEXT_COUNTER`, `GATEWAY_RESPONSE_CONTRACT`,
`VOICE_MAX_UPLOAD_BYTES` and `VOICE_MAX_AUDIO_SECONDS`. HTTP proxy variables
and TLS trust paths (`SSL_CERT_FILE`, `SSL_CERT_DIR`) also apply process-wide.
Set these before launching Python. An app cannot override them.

### Provider connections over HTTPS

Provider certificates and host names are always verified. For a private CA, set
`SSL_CERT_FILE` to a bundle that contains it. There is no switch to turn
verification off.

A new HTTPS connection costs two extra network round trips, and long prompts
then wait for TCP to speed up. The `aiohttp` transport keeps up to 500
connections for each provider in each worker and reuses the newest first. An
idle one is not reused after 120 seconds. Allow about 220 KiB of memory for
each idle connection, and enough file descriptors (`ulimit -n`) for 500
connections per provider and worker, plus clients.

On Linux, set `net.ipv4.tcp_slow_start_after_idle=0` for the gateway, for
example with `docker run --sysctl net.ipv4.tcp_slow_start_after_idle=0`. By
default the kernel slows a connection down again while it waits for a long
answer. In a test with a 40 ms round trip, this setting cut the time to send a
66 kB prompt on an idle connection by 80 ms, and a 1 MB prompt by 160 ms.

## Configure one model

Set these variables in the environment that starts your Python app or
Uvicorn. Use a dedicated environment with these gateway settings.

| Variable | Value |
| --- | --- |
| `FORGEBENCH_GATEWAY_MODELS` | `{"chat":"openai/gpt-4o-mini"}` maps the client-visible alias `chat` to an OpenAI model. |
| `FORGEBENCH_GATEWAY_TOKEN` | A generated secret for your gateway clients. |
| `OPENAI_API_KEY` | A separate provider key with access to the configured model. |

Supply the two secrets through the process environment, for example from a
secret store. Keep them out of source files and command arguments. Give
clients only the gateway token. This setup uses one shared gateway token.
Inference sends prompts to the configured provider and may incur provider charges.

For direct Z.ai Chat requests such as `{"chat":"zai/glm-5.3"}`, set
`ZAI_API_KEY`. The gateway translates the OpenAI client's
`max_completion_tokens` to [Z.ai's `max_tokens`](https://docs.z.ai/api-reference/llm/chat-completion).
If you supply both, the explicit `max_tokens` value wins. LiteLLM 1.105.1
drops `max_completion_tokens` on this route, so a request using only that
field can have a different output limit after migration.

## Connect your own gateway

To use an existing OpenAI-compatible server, set `OPENAI_COMPATIBLE_HOST`
to its DNS name and `OPENAI_COMPATIBLE_API_KEY` to a dedicated upstream key.
Keep `FORGEBENCH_GATEWAY_TOKEN` separate. Set `FORGEBENCH_GATEWAY_MODELS`
to a JSON object with an alias for each operation your server offers.

```json
{
  "chat": "openai_compatible/team/chat",
  "vector": "openai_compatible_embeddings/team/embed",
  "answer": "openai_compatible_responses/team/text"
}
```

These aliases use HTTPS on port 443. The Chat endpoint supports streaming.
To limit its function calls, see [tool permissions on your own server](#tool-permissions-on-your-own-server).
The embeddings endpoint accepts text and returns float or base64 vectors.
For Responses, send inline text to `/v1/responses` with `"store": false`.
Add `"stream": true` for server-sent events. The gateway forwards text
deltas as they arrive and checks the final usage before completing the stream.
This destination requires the versioned path and rejects query parameters,
idempotency keys and retried requests. Set the client retry limit to zero.
Each alias is independent. Only requests for these aliases go through your server.

**Spending limits for Chat.** If you set a [budget](budgets.md), put the
upstream model ID under `model_prices.openai_compatible`. For example,
the `chat` alias above uses the price for `team/chat`. The gateway reserves
funds before sending. A buffered reply with valid usage can settle the
reservation. For a streamed `openai_compatible/` reply, the reservation
stays pending even when the server returns usage and `[DONE]`. The gateway
cannot verify that the server reported the final bill. Use buffered Chat
for automatic settlement on this route, or [reconcile pending reservations](#recover-a-pending-spend-reservation)
against the upstream bill.

For an Anthropic-compatible gateway, set `ANTHROPIC_COMPATIBLE_HOST` to its
DNS name and `ANTHROPIC_COMPATIBLE_API_KEY` to a separate key. Add an alias
such as `"writer": "anthropic_compatible/team/claude"` to the same model map.
Send text to `POST /v1/messages` with `"model": "writer"` and a positive
`max_tokens`. Both buffered and streaming calls use one HTTPS attempt.
Set SDK retries to zero. Tools, files, saved state and beta headers are
unsupported on this route.

## Use the Anthropic Messages client with an OpenAI model

Set `FORGEBENCH_GATEWAY_MODELS` to `{"writer":"openai/gpt-4o-mini"}` and
configure `OPENAI_API_KEY` on the gateway. Add `"messages_via_chat": ["writer"]`
to your policy or use `create_app(messages_via_chat=["writer"])`. Point the
Anthropic SDK at the gateway base URL without `/v1` and send a Messages request
for `writer` with a positive `max_tokens`. The setting is off by default.

The client and team must be allowed to call both `/v1/messages` and
`/v1/chat/completions`. OpenAI receives the prompt. The configured Chat
limits and prices apply. The bridge uses a direct OpenAI text model, either a
single target or a [pool of equivalent replicas](#balance-traffic-between-equivalent-replicas),
and does not cache responses. An alias's [tool allowlist](#limit-which-functions-an-alias-can-call)
also applies to its translated requests, both buffered and streaming.

Text, system prompts, custom tools, tool results and streaming are supported.
A failed tool result is marked in the text sent to Chat. Only run tools when
the completed message has `stop_reason="tool_use"`. A token limit can leave
an incomplete tool argument in a stream. The gateway refuses unsupported
instructions such as stop sequences, extended thinking, prompt caching,
attachments, nonempty user metadata and beta features before dispatch.
The translation does not add a token-count endpoint.

In a pool, the alias's Chat and Messages requests share replicas, limits,
latency history and cooldowns. The gateway translates and checks each request
before selecting a replica, so an unsupported one consumes no turn or capacity.
Failover follows the pool's retry rules and can only happen before a stream
starts. A reply that is blocked or cannot be translated is still charged. It is
not retried and does not start a cooldown.

## List models from an SDK

`GET /v1/models` lists the caller's visible aliases without contacting any
provider. It returns OpenAI format by default. The `anthropic-version` header
selects Anthropic format there and on `GET /v1/models/{alias}`. To call
`client.models.list()` or `client.models.retrieve(alias)` with the Anthropic
Python SDK, set `base_url` to the gateway address without `/v1` and `api_key`
to the gateway token.

- Both formats respect key and team grants and `healthy_only=true`.
- The list includes aliases that do not support `/v1/messages`. Use aliases
  for `anthropic/`, `anthropic_compatible/` or the OpenAI text aliases listed
  in `messages_via_chat`.
- In Anthropic format, `limit` (1–1000), `after_id` and `before_id` page through
  the list. Each page defaults to 20 aliases. Invalid
  values, both cursors together or a cursor outside the caller's grants return
  400. OpenAI format ignores these parameters.
- The Anthropic `lifecycle` filter applies to gateway aliases. Configured aliases
  are active. The gateway has no catalog of retired aliases and does not track
  the lifecycle of the upstream model. The `created_at` field uses the Unix
  epoch and token limits are null.
- Retrieving an unknown alias or one outside the caller's grants returns the
  same 404 in the format the caller requested.

OpenAI-format lists and lookups include a `mode` such as `embedding` or
`rerank` when all destinations identify the same non-Chat operation.
LiteLLM's `lite opencode` and `lite codex` use this field to filter their
Chat model pickers. `GET /v1/model_group/info` reports the same operation.

A missing `mode` means Chat or unknown. For example, Azure deployment names
are operator-defined, so the gateway can't infer the operation from the name.
Discovery metadata grants no access and leaves routing unchanged.

### Show token rates to LiteLLM clients

`GET /v1/model/info` and `GET /v1/model_group/info` can include
`input_cost_per_token` and `output_cost_per_token` in USD, the fields that
`lite models info` and `lite model-groups list` read. Set
`cost_estimate_units_per_usd` in a managed policy that has budgets and text
`model_prices`. Embedded apps can pass `cost_estimate_rates` to `create_app`.

- The rates are the ones you configured. The gateway never fills in a
  provider's list price, and an alias without a configured rate has no rate
  fields.
- A client sees rates only for its own aliases, and only when it could also
  request a quote from `POST /v1/cost/estimate`. That requires the
  `/v1/chat/completions` grant as well as `/v1/models`.
- Model info also includes `cache_read_input_token_cost` and
  `cache_creation_input_token_cost` when those rates are known.

## Handle gateway errors from an SDK

When the gateway refuses a request itself, for example over a bad key, a missing
grant or an unsupported field, the body has the `error` object that the OpenAI
and Anthropic SDKs parse.

- **OpenAI SDK.** `e.code` is `model_not_found` for an unknown alias or one
  outside the caller's grants, and `invalid_api_key` for a rejected key. It is
  `None` for most other refusals, so use `e.type` or the status.
- **Anthropic SDK.** On Messages routes, and whenever a request sends
  `anthropic-version`, `e.type` is a standard value such as
  `authentication_error` or `permission_error`.
- **Existing clients.** Read the top-level `detail` string.

Budget, rate and capacity refusals use the same formats, without `detail`. Both
SDKs report `rate_limit_error` for all these 429s, so use the code to tell them apart.
It is `e.code` in the OpenAI SDK and `e.body["error"].get("code")` in the Anthropic SDK.

| Code | Meaning |
| --- | --- |
| `insufficient_quota` | The request would exceed the available budget. |
| `rate_limit_exceeded` | A minute or concurrency limit is full. |
| `deployments_*` | No deployment of the alias can take the request now. |

The code is missing or null when a limit isn't configured for the caller or its
storage is unavailable, and when your own admission hook refuses the request.

A provider can bill a request even if the gateway cannot return its answer.
If it got a success status and then fails for any reason, such as an answer it
cannot decode or a policy that blocks it, the error has `x-should-retry: false`.
An error that the provider reports in place of an answer can be retried as usual,
unless the provider itself sends `x-should-retry: false`. The gateway passes that on
and then doesn't repeat the request either, even with `retry_on_429`. It never passes
on `true`.
Clients that honor this header avoid automatically repeating the call. For
streams this advice is only possible before response headers are sent.

Errors after a provider's answer also have its own request ID as
`x-upstream-request-id`, if it has at most 128 letters, digits and `.`, `_`, `:` or `-`.
A warning in the log has this ID next to the gateway's `x-request-id`. Quote it to the
provider's support.

Provider errors keep the supported provider fields. Errors on `/v1/messages` have
Anthropic's envelope with `"type": "error"`. Stored Responses and
batch routes keep their own codes. Requests to `/v1beta` get Google's error format.

## Continue a Chat Completions conversation

With the OpenAI SDK, append `response.choices[0].message` to your `messages`
list, then add the tool results or next user message. This works after
`create()`, `parse()` and `stream()`, and when the next turn uses an alias for
another provider that supports the same content.

The gateway drops unset SDK fields, empty `annotations` and parsed copies
from assistant messages. It keeps the original text and argument strings.
On direct `openai/` Chat routes it also drops an assistant's
`provider_specific_fields` if the value is `{}` or `{"refusal": null}`.
Older proxies can add these to plain text replies. Other metadata still
has to meet the target model's requirements. `openai_compatible/` aliases
receive messages unchanged.

For native Chat aliases, the gateway treats a top-level `null` for an optional
SDK field such as `temperature`, `max_tokens` or `stream` as omitted. It leaves
nulls inside tool schemas and arguments alone. Operator and tool permissions
still apply to the original request. This rule excludes `openai_compatible/`
aliases.

When you continue a signed Gemini reply on an OpenAI, Azure OpenAI, Anthropic
or Mistral alias, the gateway removes Gemini thought signatures and private
reasoning. It shortens the tool call IDs and their matching result IDs
together. Keep the original reply if you might switch back to Gemini.
Signed history on a Gemini alias still requires a single deployment.

For Mistral, the gateway preserves nine-character alphanumeric IDs and
assigns a unique ID in that format to each other tool call and its results.
This changes only the request sent to Mistral.

## Continue an OpenAI Responses conversation

With the OpenAI SDK and a direct `openai/` or `azure/` alias, add
`response.output` to your `input` list, then add the function results or next
user message. This works after `create()`, `parse()` and `stream()`, without
storing the response.

- For stateless calls on a direct `openai/` alias, you can send a string
  `prompt_cache_key` alongside `store=False`. The gateway passes that key
  to OpenAI. It doesn't enable local caching or accept
  `prompt_cache_retention` on this route.
- Stateless calls on a direct `openai/` alias also accept a `tool_choice` of
  type `allowed_tools`, which limits a turn to some of the functions in `tools`
  without changing that list. Use mode `auto` or `required` and
  `{"type": "function", "name": "..."}` entries. The gateway rejects a function
  missing from `tools` with HTTP 400. OpenAI enforces the choice.
- For OpenAI reasoning models, pass `include=["reasoning.encrypted_content"]` on every
  turn. The gateway rejects reasoning items missing their encrypted content
  with HTTP 400 before contacting OpenAI.
- The gateway removes message and function call IDs, null fields and the SDK's
  parsed copies. It keeps text and arguments. OpenAI aliases also keep refusals
  and encrypted reasoning.
- Use a single deployment for encrypted reasoning. The gateway estimates one
  token per byte of encrypted content and summary text for admission. It
  suppresses provider error messages that might quote the encrypted input.
- Azure aliases replay only completed text and function calls. The gateway
  rejects reasoning, refusals, citations, message phases and truncated items
  with HTTP 400 before contacting Azure.

## Send images and PDFs to Claude

On a direct `anthropic/` alias, user messages in `/v1/chat/completions` can mix
text with OpenAI `image_url` parts. A `tool` message can also return a chart
or screenshot in the same format. The image stays with its `tool_call_id`
even when parallel tools finish out of order. This works for buffered and
streaming requests.

- Send a base64 data URL (`data:image/png;base64,...`) in JPEG, PNG, GIF or WebP
  format, or an `https://` URL. Anthropic fetches remote images. Each inline
  image may contain up to 10 MiB of base64 data. See [Claude vision limits](https://platform.claude.com/docs/en/build-with-claude/vision).
- For a PDF in a user message, send
  `{"type":"file","file":{"filename":"notes.pdf","file_data":"data:application/pdf;base64,..."}}`.
  The file must start with `%PDF-` and fit in 10 MiB of base64 data. The optional
  filename stays local. Chat rejects remote documents, file IDs and PDF tool results.
- Claude has no `detail` setting. Leave it out or use `auto`. Other values return
  HTTP 400, as do `http://` URLs, URLs containing credentials and images in
  system, developer or assistant messages.
- Aliases with `model_prices` budgets, and pools that set `tpm` or
  `max_input_tokens`, accept only text. They refuse images and PDFs before
  contacting Anthropic.
- Client and team token limits reserve up to 4,784 input tokens per Claude
  image. The same limits cover images in native Messages and tool results.
  Both APIs estimate inline PDFs from size and visible page markers. If
  compression hides the page count, only size contributes above the 1,500-token
  minimum. Native Messages also accepts remote PDFs and file IDs, estimated at
  1,500 tokens. These estimates can differ from the usage Anthropic returns.

## Get structured output from Claude

For a direct `anthropic/` alias such as `writer`, check that
`GET /v1/utils/supported_openai_params?model=writer` lists `response_format`.
The OpenAI Python SDK can then pass a Pydantic model to
`client.chat.completions.parse()`.

For buffered or streaming Chat Completions, use `type: "json_schema"` and
provide `name`, `strict: true` and `schema` in `json_schema`. A top-level
schema description or `json_object` mode returns HTTP 400. Use an object
schema with `additionalProperties: false`. The gateway forwards the schema
unchanged, so follow [Claude's schema rules](https://platform.claude.com/docs/en/build-with-claude/structured-outputs/schema-rules).

On the same models you can also use `openai.pydantic_function_tool()` for
strict tool arguments. Pass the assistant message from `.parse()` or
`.stream()` back with the tool results. The gateway sends the original text
and argument strings to Claude and ignores the SDK's parsed copies.

Direct Claude Chat Completions return visible text and tool calls. The gateway
discards thinking blocks and signatures in buffered and streaming replies.
Output token counts still include reasoning. For conversations that require
replaying signed blocks between turns, use the native Messages API.

## Get structured output from Gemini

For a Gemini alias on `gemini/`, `vertex/` or `vertex_express/`, pass a
Pydantic model to `client.chat.completions.parse()` or `.stream()`. The
gateway accepts nested models, lists, enums and optional values alongside
system messages and earlier turns.

- Use `type: "json_schema"` with `name`, `strict: true` and `schema`. The schema
  must be an object with `additionalProperties: false`. The gateway forwards it
  unchanged. Validate the result, as `.parse()` does, because Gemini supports
  [a subset of JSON Schema](https://ai.google.dev/gemini-api/docs/structured-output).
- The gateway accepts schemas for `gemini-2.5-flash`, `gemini-2.5-flash-lite`,
  `gemini-2.5-pro`, `gemini-3-flash-preview`, `gemini-3.1-flash-lite`,
  `gemini-3.1-flash-lite-preview`, `gemini-3.1-pro-preview`,
  `gemini-3.1-pro-preview-customtools`, `gemini-3.5-flash`,
  `gemini-3.5-flash-lite`, `gemini-3.6-flash`, `gemini-3.7-flash`,
  `gemini-3.8-flash` and `gemini-3.8-flash-cyber`. A schema for any other
  Gemini model, including the `-latest` aliases, returns HTTP 400.
- You can pass the assistant message from `.parse()` or `.stream()` back with
  tool results. The gateway ignores the SDK's parsed copies.
- The gateway forwards a schema and tools together. Whether Gemini accepts both
  in one request depends on the model.
- The gateway does not ask Gemini to enforce `strict` on function tools.
  Validate tool arguments before using them.

## Balance traffic between equivalent replicas

Use a pool for interchangeable credentials that serve the same provider and
model. Give each credential its own environment variable. For example, set
`FORGEBENCH_GATEWAY_MODELS` to the following JSON.

```json
{
  "chat": {
    "model": "openai/gpt-4.1",
    "strategy": "latency_based",
    "cooldown_seconds": 30,
    "allowed_fails": 2,
    "deployments": [
      {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_EAST", "max_parallel_requests": 16, "rpm": 120, "tpm": 60000},
      {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_WEST", "max_parallel_requests": 16, "rpm": 120, "tpm": 30000, "timeout": 12.5}
    ]
  }
}
```

Choose `round_robin` for weighted distribution, `least_busy` for the fewest
active calls per unit of weight, or `latency_based` to account for recent
response times and current load. Latency routing periodically samples slower
replicas and makes one transport attempt per request. For replicas with
different rate limits, use `usage_based` and set a positive `rpm` on every
deployment. Omit weights for this strategy. It chooses the lowest fraction
of RPM used in the last 60 seconds.

Choose `simple_shuffle` for weighted random selection with one upstream
attempt per request. For each request it considers eligible replicas in the
request's pool and active order group. It checks for an explicit `weight`
first, then `rpm`, then `tpm`, and uses the first field present on any of
those replicas.
An explicit `weight` of 1 counts. A replica missing the selected field has
zero chance in that draw, even though an omitted limit leaves its quota
open. If none of the eligible replicas has any of these fields, each has an
equal chance. The choice uses configured limits as weights. Remaining
capacity determines eligibility, and callers cannot supply weights.

Set an optional integer `order` on each deployment that needs a priority. The
strategy chooses among available deployments with the lowest explicit order.
Deployments without an order are eligible only when every ordered deployment
is cooling down, busy, or lacks capacity for this request. If any deployment
has an `order`, `rpm`, or `tpm`, the whole pool makes at most one upstream
attempt per request.

Set an optional `timeout` on a deployment to shorten its upstream request
deadline. Use a positive finite JSON number in seconds. The effective value
is capped at `FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S` (300 seconds by default).
Omit `timeout` to inherit that gateway setting. The deadline applies to the
buffered response or to the first response from a stream. After streaming
starts, the provider read window defaults to the deployment's effective
timeout and can be configured with `FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S`.

On inference requests, `x-litellm-timeout` can shorten the deadline. Send a
single positive number of seconds. Streams prefer a valid
`x-litellm-stream-timeout` and fall back to `x-litellm-timeout`. Neither changes
the idle window. If you set these headers on an entire client, they also apply
to Messages, Responses and embeddings. Responses compaction and input token counts, stored Responses and
managed Files and Batches reject `x-litellm-*` headers.

Send `x-litellm-num-retries: 0` to limit an inference request to one provider
attempt. This disables connection retries, failover, the Messages resend after
an invalid thinking signature, and `retry_on_429`.

- **Only zero has an effect.** Positive, invalid and repeated values are ignored
  and the operator's settings apply, including `FORGEBENCH_GATEWAY_MAX_ATTEMPTS`.
- **Client retries are separate.** Set your SDK's own retry limit to zero as well.
- **Idempotency is unchanged.** The gateway can replay a completed response
  for the same `Idempotency-Key` even if the retry header changes.

Set `rpm` (requests) and `tpm` (estimated tokens) independently on each
deployment. Each takes a positive integer and applies over the preceding 60
seconds. Omit a field to leave that limit open. A selection must fit both
limits. TPM filters candidates for every strategy, including `usage_based`,
which still ranks eligible replicas by RPM utilization.

With `tpm` on any replica, use the alias only for supported text Chat,
Messages and stateless Responses requests, including streams. The gateway
uses the same estimated prompt plus estimated completion tokens as request
admission. Non-text inputs, audio output and other provider operations
(including embeddings and upstream token counts) return HTTP 400 for that
alias, even when a peer has no TPM cap. Use a separate alias for those
operations. Discovery and local estimates leave the pool untouched.

For stateless Responses, the gateway validates and encodes the request
before selecting a replica. A rejected payload consumes no turn or capacity.
The selected replica keeps its charge until expiry, including on later
admission refusal, provider failure or cancellation. Actual usage does not
adjust it. Replays and requests refused before selection spend no capacity.
If the estimate exceeds every replica's entire TPM allowance, reduce the
request (HTTP 400, `deployment_request_too_large`). Temporary exhaustion
returns HTTP 429, `deployments_rate_limited`, with `Retry-After` in seconds
until a free replica outside cooldown would fit the request.

Set an optional `max_input_tokens` on a deployment to skip it when a request's
estimated input is larger. Use a positive integer. Omit it to leave that
replica's input size open. This is a fixed ceiling per request, separate from
the `tpm` window. It applies before every strategy and `order`, and a skipped
replica spends no turn, RPM, TPM or capacity. Only the operator can set it.

- **What is compared.** The gateway's own estimate of the full input,
  including instructions, tools, earlier assistant turns, tool calls and tool
  results. It is not the provider's token count, so leave headroom below the
  real context window. `tpm` and spend reservations use a smaller estimate
  that can leave out earlier assistant turns, tool calls and reasoning. This
  setting does not change them.
- **Refusals.** If the input fits no replica in the request's pool, the gateway
  returns HTTP 400, `deployment_input_too_large`, without calling a provider.
  If a replica that fits is cooling down, busy or rate limited, the usual 503
  or 429 applies, and the request never goes to a replica that is too small.
- **Supported requests.** With the field on any replica, the alias accepts only
  the text requests listed above for `tpm`. Retry behavior is unchanged.

Set `allowed_fails` on an alias to tolerate that many qualifying failures
per replica in a rolling 60-second window. Use an integer from 0 to 100
and set `cooldown_seconds` to a positive integer from 1 to 3600. For example,
with `allowed_fails: 2`, a third failure inside the window puts that
replica in cooldown. A failure expires 60 seconds after it is recorded,
including across successful calls and short cooldowns. Omitting
`allowed_fails` starts any configured cooldown on the first qualifying
failure.

Qualifying failures include upstream HTTP 429 and 5xx responses and
provider connection failures, excluding caller-shortened connect timeouts.
A valid upstream `Retry-After` on a qualifying failure starts cooldown
immediately, using the greater of the configured cooldown and the
provider delay, capped at 3600 seconds. Each request on an alias with
`allowed_fails` makes at most one upstream attempt. If every replica that
could serve the request is cooling down, the gateway returns HTTP 503,
`deployments_cooling`, with `Retry-After` for the earliest cooldown expiry.

Each worker tracks its own limits, observations, failure history and
cooldowns per alias. Split shared provider quotas across workers and
aliases. Use a single deployment for requests that reference provider-side
state.

### Retry a rate-limited request on another replica

Set `"retry_on_429": true` on an OpenAI or Anthropic alias to resend a
rate-limited request once on a different replica. It is off by default and
applies to `/v1/chat/completions` and `/v1/messages`, including streams. This
is the only exception to the single-attempt rules in this guide. It also turns
off `FORGEBENCH_GATEWAY_MAX_ATTEMPTS` for these requests, so one request
reaches a provider at most twice. A client can opt out of the retry with
`x-litellm-num-retries: 0`.

- **When it retries.** Only after the provider answers HTTP 429 with a complete
  JSON error that reports no usage. The gateway's own 429s, other failures,
  unclear replies and errors inside a stream are returned as they are.
- **Where it goes.** The other replica must be in the same tag group and pass
  the same `max_input_tokens`, `rpm`, `tpm`, capacity and cooldown checks. The
  first replica keeps its charges and is counted as a failure.
- **Time.** Both attempts share the first attempt's deadline.
- **Client limits and budgets.** The retry is admitted as a separate send. It
  spends client and team RPM and TPM again and reserves its own budget hold.
  It keeps the same concurrency slot. The hold of the first send is released
  at once, because a complete 429 without usage means that nothing was done.
  Retried responses omit `x-litellm-response-cost`.
- **If it cannot retry.** When no replica is eligible, a limit or budget refuses
  the second send, or the connection fails before sending, the client gets the
  original 429 and its `Retry-After`.

### Restrict replicas by team

With managed client keys, add a `routing_tag` to every deployment of an
alias to divide its pool into groups. For example, set
`FORGEBENCH_GATEWAY_MODELS` to this JSON and supply three separate credentials.

```json
{
  "chat": {
    "model": "openai/gpt-4.1",
    "strategy": "least_busy",
    "cooldown_seconds": 30,
    "deployments": [
      {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_EAST_A", "routing_tag": "east", "tpm": 60000},
      {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_WEST", "routing_tag": "west", "tpm": 30000},
      {"key_env": "FORGEBENCH_DEPLOYMENT_KEY_EAST_B", "routing_tag": "east", "tpm": 60000}
    ]
  }
}
```

Set `FORGEBENCH_GATEWAY_POLICY` to the path of a policy like this one.
Use client IDs from your key registry and unset `FORGEBENCH_GATEWAY_TOKEN`.

```json
{
  "version": 1,
  "key_db": "/srv/gateway/keys.db",
  "client_teams": {"client-a": "support", "client-b": "sales", "client-c": "research"},
  "team_deployment_tags": {
    "support": {"chat": "east"},
    "sales": {"chat": "east"},
    "research": {"chat": "west"}
  }
}
```

Support and sales share the two east replicas, including their capacity,
selection history, failure history and cooldowns. Research can use only
the west replica.
Each request makes at most one upstream attempt. The TPM rules above apply
within each group. If a group is exhausted, the gateway reports that
group's error without trying another tag.
`GET /v1/models?healthy_only=true` checks cooldowns within the granted group.

- Use one exact, case-sensitive tag per team and tagged alias. Tags are 1–64
  ASCII characters, starting with a letter or digit and continuing with
  letters, digits, dots, underscores or hyphens. Wildcards are invalid.
- Include every team in `client_teams` in the grant map. Omit an alias to hide
  and deny it for that team. An empty object denies all tagged aliases.
  Untagged aliases keep their existing rules. Key, model and operation
  restrictions still apply. Request headers and metadata cannot grant access.
- Restart all workers with the same settings. Changing a client's tag makes
  reuse of a prior idempotency key for that alias return HTTP 409. Pooled
  requests bypass local Chat and embedding caches.

### Limit which functions an alias can call

For buffered Chat Completions, a version 1 policy can restrict the function
names available on a native OpenAI, Anthropic or Gemini alias. An Azure OpenAI or
`openai_compatible/` alias also needs [`checked_chat_streams`](#stream-chat-with-tool-permissions).
For example, add this field to the policy alongside `version` and `key_db`.

```json
{
  "tool_allowlists": {
    "support": ["lookup_order", "track_shipment"],
    "summarizer": []
  }
}
```

The embedded `create_app` factory accepts the same `tool_allowlists` mapping.
An empty list disables tools. Aliases left out of the mapping retain their
existing behavior. Grant clients only the aliases they should be able to use.

The gateway checks declarations, named choices and prior calls before charging.
Each tool result must reference a matching assistant call. A provider may
return only a permitted function offered for that turn, subject to
`tool_choice`. The application executing the function still has to authorize
its arguments and the requested action.

A buffered OpenAI or Azure OpenAI reply passes on only the fields in the
providers' API references, including Azure's filter annotations. The gateway
drops any other field, since it could hold an unchecked call, and logs its name
once. A text field that holds anything but text blocks the reply.
[reply_members.py](../forgebench_gateway/providers/reply_members.py) lists the fields.

Protected aliases accept buffered Chat by default. Each of these settings adds
one more operation, and you can use them independently.

| Setting | Adds | Provider |
| --- | --- | --- |
| `checked_chat_streams` | [Streaming Chat](#stream-chat-with-tool-permissions) | OpenAI, Azure OpenAI or `openai_compatible/` |
| `checked_messages` | [Native Messages](#use-native-anthropic-messages-with-tool-permissions), buffered and streaming, and token counts | Anthropic |
| `messages_via_chat` | [Translated Messages](#use-the-anthropic-messages-client-with-an-openai-model), buffered and streaming | OpenAI |

Responses and batch execution are unavailable on these aliases.
Chat caching is disabled for them. Shared batch credentials cannot be used
with these rules. After a provider has answered, a blocked buffered reply returns
HTTP 502 with `x-should-retry: false`. Provider usage is still charged. Reusing
the same idempotency key cannot cause another dispatch while its marker lives.

Translated Messages requests follow the same rules, with these differences.

- A stream checks each function name before sending any part of that call. A
  blocked call ends the stream with an `error` event and no `message_stop`.
  Text and permitted calls sent before it cannot be recalled, so only run
  tools once the message completes with `stop_reason="tool_use"`.
- Adding or removing an alias's allowlist makes reuse of an earlier Messages
  idempotency key for that alias return HTTP 409. Changing the names in the
  list does not, but each repeated request is checked against the current list.

#### Stream Chat with tool permissions

List each streaming alias in both settings. Each must resolve to one direct
OpenAI text model or one Azure OpenAI deployment name, either a single target or a
[pool of equivalent replicas](#balance-traffic-between-equivalent-replicas). An
ordered list of Azure resources also works. Azure AI Foundry (`azureai/`) does not.
A single [`openai_compatible/` target](#tool-permissions-on-your-own-server) works with extra limits.

```json
{
  "tool_allowlists": {"support": ["lookup_order", "track_shipment"]},
  "checked_chat_streams": ["support"]
}
```

Text arrives as the provider generates it. The gateway holds all tool calls
until the provider stream ends, then releases them together if every call is
permitted and the finish reason is `tool_calls`. When `tool_choice` names a
function, the gateway also accepts `stop` for a single call to that function
with a complete JSON object as its arguments. It preserves the finish reason.

Allow for a pause while the provider generates arguments. Wait for the
successful end of the stream and validate arguments locally before executing
a call.

Blocked calls end the stream with an error code of `tool_response_blocked`.
Malformed streams or truncated calls end it with `upstream_stream_failed`. Neither
error sends `[DONE]`. Previously streamed text remains visible. The gateway
charges reported usage and retains the hold if final usage is missing. Each
reply can hold up to 128 calls and 4 MiB of tool data.
Requests for log probabilities or more than one choice return HTTP 400.

The gateway checks Azure content filter annotations before releasing tool
calls. It omits the annotations from the stream because they can quote a held
call. If the filter reports an error or flags content without a
`content_filter` finish reason, the stream ends with `upstream_stream_failed`.
An annotation after final usage leaves the budget hold in place. Buffered
replies keep their annotations.

In a pool, a stream stays on its selected replica and holds that replica's
capacity until it closes. Failover follows the pool's retry rules and can only
happen before streaming starts. After that, a blocked or malformed reply ends
the stream without trying another replica or starting a cooldown.

#### Tool permissions on your own server

An `openai_compatible/` Chat alias needs both settings, even for buffered
requests. The rules above apply, with these differences.

- Requests for multiple choices or log probabilities fail before dispatch.
  Buffered replies follow the stream's rules for tool calls and finish reasons.
  A reply must have one choice. A nonempty message or choice
  field outside the standard text, refusal and function call fields blocks the
  reply. This includes reasoning text and `provider_specific_fields`, so turn
  those off on your server. Other top-level fields are dropped.
- The gateway cannot confirm streamed usage from your server, so every stream
  leaves its budget hold in place, as on an unrestricted alias. Verified
  buffered usage is charged, even if the reply is blocked.
- Adding or removing the allowlist makes reuse of an earlier idempotency key
  for that alias return HTTP 409.

The gateway verifies function names in each reply. It forwards the contents of
tool declarations and messages to your server. Only connect to servers you
trust, since the gateway cannot stop them from running tools themselves.

#### Use native Anthropic Messages with tool permissions

List the alias in both settings. It must resolve to a direct `anthropic/` model,
either a single target or a [pool of equivalent replicas](#balance-traffic-between-equivalent-replicas).
Embedded apps can pass `checked_messages` to `create_app`.

```json
{
  "tool_allowlists": {"support": ["lookup_order", "track_shipment"]},
  "checked_messages": ["support"]
}
```

`POST /v1/messages` then accepts buffered and streaming requests that use text,
images, documents, search results, thinking, prompt caching and custom tools.
Use function names of 1–64 letters, digits, underscores or hyphens. The gateway
checks tool permissions before reserving capacity or budget.

- HTTP 403 covers unlisted functions, built-in tools such as web search, deferred
  tools, tools callable from code execution and fields such as `mcp_servers`,
  `container` and `context_management`. Use text for the system prompt and
  custom tools that the client runs directly.
- HTTP 400 covers an `anthropic-beta` header, query parameters, another API
  version, duplicate JSON keys or sending earlier thinking blocks to a pool.
  Use `client.messages` and a single target for tool loops with thinking.

On a single target with retries enabled, a provider refusal for an invalid
thinking signature can cause a retry without the thinking blocks. Both
attempts enforce the same tool permissions.

A reply can hold only text, thinking and calls to functions offered for that turn.
As in [buffered Chat](#limit-which-functions-an-alias-can-call), fields outside
Anthropic's API reference are dropped, in streams too. A stream with something other
than text in a text field ends with `upstream_stream_failed`.
The gateway accepts up to 128 calls per reply with unique IDs of up to 1,024
characters. It holds at most 128 final stream events totaling at most 4 MiB
until the upstream closes.

- **Buffered.** A blocked reply returns HTTP 502 with the code
  `tool_response_blocked` and `x-should-retry: false`.
- **Streaming.** Text and permitted calls arrive as the provider generates them.
  The gateway checks each function name before sending any part of that call. A
  blocked call ends the stream with an `error` event coded `tool_response_blocked`.
  A malformed or interrupted stream uses `upstream_stream_failed`. Neither sends
  `message_stop`, and what arrived earlier cannot be recalled.

Only run tools once the message completes with `stop_reason="tool_use"`. A
`max_tokens` stop can leave the last call's arguments incomplete, as it does when
you call Anthropic directly. The gateway checks function names, not arguments,
and does not search text or thinking for them.

Blocked replies are charged. They are not retried and do not start a cooldown. If
a stream is blocked before the provider reports final usage, the budget hold is
retained. Repeating an idempotency key checks a stored buffered reply against the
current list before returning it.

`POST /v1/messages/count_tokens` is also available on the alias, under the same
request rules. Restricted keys and teams need a grant for that path as well.

- The gateway asks Anthropic for the count and returns only `input_tokens`. A
  reply without a valid count returns HTTP 502, `tool_response_blocked`.
- A count uses one request and its estimated input tokens from your minute limits.
- Counting takes no money from a budget. In pools that set `tpm` or
  `max_input_tokens` it returns HTTP 400.

## Call from Python

`from_environment()` loads the configured policy or single-token setup.
When a policy file is set, calling `create_app()` directly raises an error
so the policy cannot be silently ignored. This example uses a single token.

```python
import asyncio
import os

import httpx
from forgebench_gateway.embedding import from_environment


async def main():
    app = from_environment()
    async with app.router.lifespan_context(app):
        async with httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://gateway"
        ) as client:
            response = await client.post(
                "/v1/chat/completions",
                headers={"Authorization": f"Bearer {os.environ['FORGEBENCH_GATEWAY_TOKEN']}"},
                json={"model": "chat", "messages": [{"role": "user", "content": "Say hello."}]},
            )
            response.raise_for_status()
            print(response.json()["choices"][0]["message"]["content"])


asyncio.run(main())
```

## Run as a local service

These commands work with a shared token or local keys. For
[external grants](#accept-grants-from-a-trusted-publisher), check and run
your own ASGI factory. Neither the installed command nor the Uvicorn
factory below supplies a registry.

After you [configure a model](#configure-one-model), check the settings
before starting the installed gateway.

```sh
forgebench-gateway --check
forgebench-gateway
```

`--check` builds the same application and exits before opening a port or
calling a provider. It exits with status 1 if configuration fails. A managed
policy can initialize local storage just as it would on startup. A successful
check leaves provider credentials and external store connectivity untested.

To start the service with a specific Python interpreter, use
`python -m forgebench_gateway.standalone`. The same module accepts `--check`.

The server listens on `http://127.0.0.1:8000` with access logging disabled.
If configuration fails, the command exits before opening the port. For
other addresses, ports or server options, run Uvicorn directly. It loads
the same settings and policy.

```sh
python -m uvicorn forgebench_gateway.standalone:from_environment --factory --host 127.0.0.1 --port 8000
```

These commands bind to loopback. For the same chat request over HTTP, use
`httpx.AsyncClient(base_url="http://127.0.0.1:8000")` in a separate client
process and send the same request body and bearer token.

### Use several worker processes

One process uses one CPU. To use more, start one worker per CPU:

```sh
python -m forgebench_gateway.workers --workers 4 --host 127.0.0.1 --port 8000
```

The workers share one port, and requests move to a worker that has time for
them. TLS connections stay with their first worker. `--help` lists the options
for TLS, timeouts and proxies.

- **Shared limits.** Each worker is a separate process. The rules in
  [storage and policy](#managed-storage-and-shared-policy-state) apply.
- **Stop.** `SIGTERM` closes the port. Open requests and streams have
  `--graceful-timeout` seconds to finish (20 by default). The rest are
  cancelled and have `--settle-timeout` seconds to settle their budgets (5 by
  default). Give your service manager at least 30 seconds.
- **Failures.** A worker that ends is replaced, with a growing delay if it
  keeps failing. A worker that stops responding for `--stuck-timeout` seconds
  (60 by default) is killed and replaced. Its open requests are lost. If no
  worker can start, the command exits with status 1.
- **Replace one worker.** Send `SIGTERM` to a worker process. It finishes its
  requests, passes its connections to the other workers and a new one starts.
  TLS connections are closed instead.
- **Metrics.** `GET /metrics` reaches any one worker and reports only that
  worker. Successive scrapes can go backwards, so don't use them for totals.
  To scrape each worker, run single-process servers on separate ports.
- **Load balancers.** Set `--keep-alive` above the idle timeout of the load
  balancer. Otherwise it can send a request on a connection that is closing.

### Limit the memory of request bodies

Each worker process counts the bodies of its open requests, from before the
first byte is read until the request ends. A request that doesn't fit is
refused before it is read, reserved or charged.

| Variable | Default | A request beyond it gets |
| --- | --- | --- |
| `FORGEBENCH_GATEWAY_MAX_BODY_BYTES` | 64 MiB for one body | 413 |
| `FORGEBENCH_GATEWAY_MAX_CLIENT_BODY_MEMORY` | A quarter of the total for one client, at least one longest body | 429, `rate_limit_exceeded` and `Retry-After: 1` |
| `FORGEBENCH_GATEWAY_MAX_BODY_MEMORY` | A quarter of the memory for all clients, at least two longest bodies | 503 and `Retry-After: 1` |

All values are bytes. Only requests up to 1 MiB can use the last eighth of the
total. With a shared gateway token there is one client, who can use all of it.

**The limits hold for each worker, not for the host.** The default total is a
quarter of the memory of the machine or container, divided by `--workers`. If
you start workers another way, such as `uvicorn --workers`, set
`FORGEBENCH_GATEWAY_WORKERS` to their number, or the total yourself. While the gateway waits for the provider it can hold three copies of
a body: as received, parsed and as sent. So plan for three times the total in
each worker. On small hosts, lower `FORGEBENCH_GATEWAY_MAX_BODY_BYTES` too,
because the defaults always leave room for two of the longest bodies.

A body made of very many small values counts by its number of values instead of
its bytes, because their objects take more memory than the text.

JSON can nest up to 512 levels, whichever decoder you use. Deeper requests get 400.

A body also has 30 seconds to arrive, and one more for each 16 KiB received.
Then the gateway answers 408. If an upload takes a second or more, the gateway
checks the client's key again before it sends anything to the provider.

### Correlating requests with LiteLLM clients

Every response has a fresh `x-request-id`. Set
`FORGEBENCH_GATEWAY_LITELLM_CORRELATION=1` to return it as
`x-litellm-call-id` too. The standalone gateway generates this value
locally, including on replays. It ignores caller and provider IDs and
doesn't store a spend log under the ID.

For model calls that pass authentication and model access checks, the
gateway returns both the call ID and `x-litellm-model-group` on successful
responses, streams and errors. The group is the requested public alias.
The gateway omits it if the alias exceeds 512 characters, contains
nonprintable or non-ASCII characters, or has surrounding whitespace.
Discovery, local estimates, stored
object retrieval, files and batches keep their usual response headers.
