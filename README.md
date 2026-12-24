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
- **Give each client its own limits.** Restrict models and tools, set request
  rates and reserve spend against [client and team budgets](docs/budgets.md).
- **Choose how to deploy.** Run the HTTP service or [embed the ASGI app](docs/guide.md#call-from-python).
  Store keys and spend in SQLite on one host, or share spending limits across
  replicas with Valkey.

## Benchmarks

These synthetic runs measure different parts of a request.

| Check | Local Chat | Streaming |
| --- | --- | --- |
| Authentication | One shared token | 300 client keys in SQLite |
| Access | Configured model alias | Per-key model permissions |
| Spend | Off | Daily and monthly limits for both client and team |
| Timing | Client to last byte | Gateway to first body chunk |

Rate limits, per-tool restrictions, PII scanning and trace redaction were off in both.

### Local Chat · 5,000 requests/s on four vCPUs

All **3,000,000 requests** succeeded in ten minutes. The client measured
the full response, including the local mock. Each request was about 514 bytes
and each reply was about 359 bytes. Shared budgets were off.

| Duration | p50 | p90 | p99 |
| --- | ---: | ---: | ---: |
| 10 minutes | 0.53 ms | 4.65 ms | 25.86 ms |
| 2 minutes, two runs | 0.44 ms | 0.635–0.661 ms | 0.97–1.13 ms |

### Streaming with four shared limits · 49.3–49.5 requests/s

We ran the gateway and mock on separate nodes in Mumbai, first across
availability zones and then in the same zone. Across 300 clients, each
request sent a 338 kB conversation with 18 tools and received 150 streamed
tokens.
The gateway reserved spend before calling the mock and settled the charge
using its reported usage. The rate reflects client pauses between streams.

| Mock placement | API | First body p90 | Fixed mock delay | p90 excluding that delay |
| --- | --- | ---: | ---: | ---: |
| Cross-zone | Messages | 415.68 ms | 403 ms | 12.68 ms |
| Cross-zone | Chat Completions | 414.17 ms | 402 ms | 12.17 ms |
| Same zone | Messages | 411.51 ms | 403 ms | 8.51 ms |
| Same zone | Chat Completions | 410.60 ms | 402 ms | 8.60 ms |

The timer starts at gateway ingress and includes the network trip to the mock.
[See the workloads, percentiles and measurement method](docs/benchmarks.md).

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
