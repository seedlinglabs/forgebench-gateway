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

- **Switch providers without changing application code.** Route Chat to
  OpenAI, Anthropic, Gemini, Amazon Bedrock, Azure, Mistral, DeepSeek and
  others. Stream Chat replies. Check the [provider matrix](docs/providers.md)
  for Responses, Messages, embeddings, reranking, images and audio.
- **Give each client its own limits.** Restrict models and operations, set
  request rates and reserve spend against [client and team budgets](docs/budgets.md).
  Choose which tools each model alias accepts.
- **Choose how to deploy.** Run the HTTP service or [embed the ASGI app](docs/guide.md#call-from-python).
  On one host, store keys and spend in SQLite. Across hosts, share spend
  through Valkey and supply [grants from a trusted publisher](docs/guide.md#accept-grants-from-a-trusted-publisher).

## Benchmarks

**Local Chat on four gateway vCPUs.** Four workers with the optional
transport and JSON libraries handled 5,000 requests/s for ten minutes.
Full-response p90 was **0.614 ms** with a shared token and no budgets.
This includes the local mock and a 514-byte request.

**With a SQLite client key and four Valkey spending limits**, p90 was
**0.913–0.914 ms at 1,000 requests/s** and **5.439–12.124 ms at
5,000 requests/s**. Each rate ran twice for 30 seconds with 529-byte
requests. A 90-second run at 5,000 requests/s reached **6.29 ms p90
and 17.14 ms p99**. Valkey persistence was off. All four balances
reconciled. See the [load limits and variability](docs/benchmarks.md#sustained-load-with-four-limits)
before sizing a deployment.

**Streaming across availability zones.** In a separate earlier run, 300
clients sent 338 kB conversations with 18 tools at 49.3 requests/s combined.
With four shared limits, p90 from gateway ingress to the first response
body was **12.68 ms for Messages and 12.17 ms for Chat** after subtracting
the fixed mock delays of 403 and 402 ms. Both zones were in Mumbai.

[Compare workloads, raw timings and policy settings](docs/benchmarks.md)
or [run the local benchmark](docs/benchmarks.md#reproduce-the-local-runs).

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
For per-client keys, start with the [budget walkthrough](docs/budgets.md)
instead.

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

[Contributor guide](CONTRIBUTING.md) · [Third-party notices](THIRD_PARTY_NOTICES.md)
