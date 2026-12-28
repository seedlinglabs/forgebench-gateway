<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/brand/wordmark-dark.png">
    <img src="docs/brand/wordmark.png" alt="ForgeBench" width="176" align="absmiddle">
  </picture> Gateway
</h1>

<p align="center"><strong>Keep your SDK. Choose the model and set the budget on your own server.</strong></p>

<p align="center">
  <a href="#try-it-offline">Quickstart</a> ·
  <a href="docs/providers.md">Providers</a> ·
  <a href="docs/clients.md">SDKs</a> ·
  <a href="docs/budgets.md">Budgets</a> ·
  <a href="docs/benchmarks.md">Benchmarks</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

ForgeBench Gateway is a self-hosted AI gateway. Point an OpenAI or Anthropic
client at one URL and give it a gateway key. Your app requests an alias like
`chat`. The gateway checks access, resolves the model and sends the request
with the provider key it keeps on the server.

- **Route Chat through one alias.** Choose OpenAI, Anthropic, Gemini,
  Amazon Bedrock, Azure, Mistral, DeepSeek or another supported provider.
  Check the [provider matrix](docs/providers.md) for supported Chat options,
  Responses, Messages, embeddings, reranking, images and audio.
- **Give each client its own limits.** Restrict models and operations, set
  request rates and reserve spend against [client and team budgets](docs/budgets.md).
- **Limit tools by model alias.** Choose the function names each alias accepts.
- **Choose how to deploy.** Run the HTTP service or [embed the ASGI app](docs/guide.md#call-from-python).
  On one host, store keys and spend in SQLite. Across hosts, share spend
  through Valkey. [Your grant publisher](docs/guide.md#accept-grants-from-a-trusted-publisher)
  can update key permissions while the gateway runs. Set budgets in the
  policy file.

## Benchmarks

**Short Chat at 5,000 requests/s.** With one SQLite client key and daily
and monthly Valkey limits for both client and team, full responses took
**3.44–4.04 ms p90**. Across three 90-second runs all 1,350,000 calls
succeeded and balances reconciled. With a shared token and no budget
checks on the same input, p90 was **0.57–0.62 ms**.

RC3 ran four workers on four gateway vCPUs in an ARM64 Linux VM on an
Apple M4 Pro. The [benchmark configuration](docs/benchmarks.md#test-environment)
uses aiohttp, msgspec, uvloop and httptools. The default command starts one
worker. The local mock added no delay. Valkey persistence was off.
A separate ten-minute run at 5,000 requests/s used the original short
prompt and one shared bearer token. It skipped client key lookups and
budget checks and measured **0.583 ms p90**.
[See payloads, p99 and commands](docs/benchmarks.md).

**Valkey persistence at 5,000 requests/s.** On the same short Chat workload,
the median p90 across three runs per setting was **3.16 ms** with persistence
off, **3.58 ms** with the append-only file synced every second and **9.41 ms**
with it synced on every write. [See disk setup and restart checks](docs/benchmarks.md#valkey-persistence).

**Streaming a 338 kB conversation at 49–50 requests/s.** We tested
standalone RC2 on AWS with 300 clients on one team. The gateway checked
daily and monthly limits for each client and the team. We timed the first
nonempty response body at the gateway. After subtracting the 400 ms mock
delay, p90 was
**10.99 ms for Messages and 9.88 ms for Chat** with the mock in the same
availability zone. Across zones in the same region, p90 was **14.96–14.97 ms
for Messages and 13.41 ms for Chat**. The ForgeBench control plane was
outside the request path. [See the distributed setup](docs/benchmarks.md#streaming-with-shared-budgets).

## Try it offline

From the repository root with Python 3.12 or 3.13 installed, run

```sh
python -m venv .venv
. .venv/bin/activate
python -m pip install .
python -m forgebench_gateway.standalone_demo
```

Installation downloads dependencies. The demo runs in memory with no API
key, network calls or open ports. It rejects an unauthenticated request,
then returns the same reply in one piece and as a stream.

```text
Without a token 401
Buffered reply Echo from gpt-4o-mini: Say hello.
Streamed reply Echo from gpt-4o-mini: Say hello.
```

## Serve a model

Set `OPENAI_API_KEY` in the server environment. The example maps `chat` to
one upstream model and creates a separate shared token for development.
A shared token has no per-client limits. Changing the base URL does not
import keys, limits or prior spend. If you need those controls, configure
[a client policy](docs/budgets.md) and reconcile balances before switching
traffic.

```sh
export FORGEBENCH_GATEWAY_MODELS='{"chat":"openai/gpt-4o-mini"}'
export FORGEBENCH_GATEWAY_TOKEN="$(python -c 'import secrets; print(secrets.token_urlsafe(32))')"
forgebench-gateway --check
forgebench-gateway
```

The check validates configuration offline. The server listens on
`127.0.0.1:8000`. In a second terminal, check readiness.

```sh
curl -fsS http://127.0.0.1:8000/health/readiness
```

## Connect an app

Give your app the gateway token, the alias and the URL for its SDK.

| SDK | Base URL | Example operation |
| --- | --- | --- |
| OpenAI | `http://127.0.0.1:8000/v1` | Chat Completions |
| Anthropic | `http://127.0.0.1:8000` | Messages with a [Messages alias](docs/clients.md) |

With the OpenAI Python SDK installed and `FORGEBENCH_GATEWAY_TOKEN` set in
the client environment, this request calls the configured provider and can
incur charges.

```python
import os
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8000/v1",
    api_key=os.environ["FORGEBENCH_GATEWAY_TOKEN"],
)
reply = client.chat.completions.create(
    model="chat",
    messages=[{"role": "user", "content": "Say hello."}],
    max_tokens=64,
)
print(reply.choices[0].message.content)
```

To switch this alias to Gemini, set `GEMINI_API_KEY` on the server, change
the mapping to `{"chat":"gemini/gemini-2.5-flash"}` and restart the gateway.
The client still asks for `chat`. Check [model support](docs/providers.md)
before using provider-specific options.

## Guides

- [Connect existing clients and manage access](docs/clients.md)
- [Configure a compatible endpoint](docs/guide.md#connect-your-own-gateway)
- [Share limits across replicas](docs/guide.md#managed-storage-and-shared-policy-state)
- [Balance traffic across replicas](docs/guide.md#balance-traffic-between-equivalent-replicas)
- [Refresh client grants from a trusted publisher](docs/guide.md#accept-grants-from-a-trusted-publisher)
- [Handle SDK errors](docs/guide.md#handle-gateway-errors-from-an-sdk)

[Changelog](CHANGELOG.md) · [Contributor guide](CONTRIBUTING.md) · [Third-party notices](THIRD_PARTY_NOTICES.md)
