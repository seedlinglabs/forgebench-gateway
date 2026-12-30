# ForgeBench Gateway

[![CI](https://github.com/seedlinglabs/forgebench-gateway/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/seedlinglabs/forgebench-gateway/actions/workflows/ci.yml)
[![License: Apache 2.0](https://img.shields.io/badge/license-Apache_2.0-blue)](LICENSE)
[![Rust 1.93](https://img.shields.io/badge/rust-1.93-orange)](Cargo.toml)

**A fast, self-hosted AI gateway in one Rust binary.** One address for 28 providers, with keys, budgets and limits for
each client. Your applications keep the OpenAI, Anthropic or Gemini SDK that they already use.

[Quick start](#quick-start) · [Benchmarks](#benchmarks) · [Providers](#providers) · [Configuration](docs/configuration.md) · [Docs](#documentation)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/benchmarks-dark.svg">
  <img alt="Time to the first content and highest load: ForgeBench Gateway against Bifrost 2.9.2. The numbers are in the table under Benchmarks." src="docs/assets/benchmarks-light.svg">
</picture>

<sub>AWS c8g.xlarge, 3 CPUs for the gateway, a stand-in for the provider. [How we measured](docs/benchmarks.md)</sub>

## Quick start

**1. Get the binary** for Linux from the [releases](https://github.com/seedlinglabs/forgebench-gateway/releases)
(arm64 or x86-64), or build it with Rust 1.93, a C compiler and CMake: `cargo build --release`.

**2. Start it**

```sh
export FORGEBENCH_GATEWAY_MODELS='{"chat":"openai/gpt-4o-mini"}'
export FORGEBENCH_GATEWAY_TOKEN="$(openssl rand -hex 32)"
export OPENAI_API_KEY=...
forgebench-gateway serve
```

**3. Send a request**

```sh
curl http://127.0.0.1:8000/v1/chat/completions \
  -H "Authorization: Bearer $FORGEBENCH_GATEWAY_TOKEN" \
  -H "Content-Type: application/json" \
  -d '{"model":"chat","messages":[{"role":"user","content":"Hello"}]}'
```

No provider account at hand? `cargo run -- demo` sends requests to a fake provider inside the process, without network.

[Install](docs/install.md) covers containers, Kubernetes and checking the download.

## Features

| | |
| --- | --- |
| **One API for all** | Chat Completions, Responses, Messages and Gemini, streamed or not. Also embeddings, rerank, moderation, OCR, images, speech and transcription |
| **Aliases** | Clients ask for `chat`. You decide which provider and model that is |
| **Load balancing** | Several keys for one model: round robin, least busy, latency or usage based, with cooldown |
| **Keys and access** | A key for each client. Models and operations for each client and team, allowed tools for each alias |
| **Limits** | Requests and tokens per minute, open requests |
| **Budgets** | Per day and month. The cost is held before a call is sent, and settled from the usage in the reply |
| **Storage** | None, SQLite on one host, or Valkey for several |
| **Operations** | Prometheus metrics, health checks, clean shutdown, one process without other services |

## Use it with your tools

**OpenAI SDK**

```python
from openai import OpenAI

client = OpenAI(base_url="http://127.0.0.1:8000/v1", api_key="<gateway key>")
```

**Anthropic SDK**

```python
from anthropic import Anthropic

client = Anthropic(base_url="http://127.0.0.1:8000", api_key="<gateway key>")
```

<details>
<summary><b>Claude Code</b></summary>

Give the models the names that Claude Code asks for. It also uses a small model for background work:

```sh
export FORGEBENCH_GATEWAY_MODELS='{"claude-sonnet-5-6":"anthropic/claude-sonnet-5-6","claude-haiku-5-5":"anthropic/claude-haiku-5-5"}'
```

Then, where Claude Code runs:

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8000
export ANTHROPIC_AUTH_TOKEN=<gateway key>
export ANTHROPIC_MODEL=claude-sonnet-5-6
claude
```

</details>

<details>
<summary><b>Codex</b></summary>

```sh
export FORGEBENCH_GATEWAY_MODELS='{"gpt-6.2-sol":"openai/gpt-6.2-sol"}'
```

In `~/.codex/config.toml`:

```toml
model = "gpt-6.2-sol"
model_provider = "gateway"

[model_providers.gateway]
name = "gateway"
base_url = "http://127.0.0.1:8000/v1"
env_key = "GATEWAY_KEY"
wire_api = "responses"
```

</details>

LangChain, the Vercel AI SDK and LiteLLM take the same address and key. The gateway calls providers with API keys, not
with the login of a Claude or ChatGPT subscription.

## Providers

| | |
| --- | --- |
| **Chat and more** | OpenAI, Anthropic, Google Gemini, Vertex AI, Azure OpenAI, Azure AI, Amazon Bedrock, OpenRouter, Mistral, Groq, DeepSeek, xAI, Cohere, Together AI, Moonshot, MiniMax, NVIDIA, Sarvam, Vultr, Z.ai |
| **Embeddings and rerank** | Voyage, Jina, Fireworks AI, DeepInfra |
| **Speech** | ElevenLabs, Deepgram |
| **Your own servers** | Anything that speaks the OpenAI or Anthropic format |

[Which operation works with which provider](docs/configuration.md#providers)

## Benchmarks

Measured on 29 December 2026 on one AWS c8g.xlarge with 3 CPUs for the gateway. Every gateway checked one client key,
enforced one monthly budget and streamed over HTTPS, at 50 requests/s (1 MB: 10).

| Time to the first content, p50 | No gateway | **ForgeBench Gateway** | Bifrost 2.9.2 |
| --- | --- | --- | --- |
| Chat, 4 kB | 0.9 ms | **1.3 ms** | 1.7 ms |
| Messages, 66 kB with 18 tools | 1.0 ms | **1.6 ms** | 3.3 ms |
| Messages, 1 MB | 3.4 ms | **4.5 ms** | 15.0 ms |

| At the same load | **ForgeBench Gateway** | Bifrost 2.9.2 |
| --- | --- | --- |
| CPU per request, Messages 66 kB | **1.6 ms** | 5.5 ms |
| Memory, Messages 66 kB | **64 MiB** | 458 MiB |
| Highest load, Messages 66 kB | **2,078/s or more** | 511/s |

[Benchmarks](docs/benchmarks.md) has the setup, more request sizes, one CPU, and LiteLLM.

## Safe by default

The defaults keep money and records exact. These settings in the [policy file](docs/configuration.md#policy-file)
trade some of that for speed or for fewer refused calls. Only the operator can set them.

| Setting | Default | If you change it |
| --- | --- | --- |
| `reserve_max_output` | `true`: holds the most a call can cost | `false` holds an estimate. Small budgets refuse fewer calls, but many calls at once can pass a budget |
| `limit_output_tokens` | Not set | Lowers the output limit of requests, so each call holds less. Long answers end there |
| `valkey_budget_allowances` | `false`: every call asks Valkey | `true` takes budget in portions and saves trips. The ledger is up to about 6 seconds behind, without an entry for each call |
| `budget_db`, `valkey_budget_namespace` | Neither: no budgets | SQLite for one host, Valkey for several |

[Budgets](docs/budgets.md) explains each of them.

## Documentation

| | |
| --- | --- |
| [Install](docs/install.md) | Binary, container, Kubernetes, build |
| [Configuration](docs/configuration.md) | Every variable and policy field |
| [Budgets](docs/budgets.md) | How money is held and settled |
| [Operate](docs/operations.md) | Logs, metrics, shutdown |
| [Limits](docs/limits.md) | Sizes, times and connections |
| [Architecture](docs/architecture.md) | The way of a request, and the rules for money |
| [Supply chain](docs/supply-chain.md) | What is in the binary |
| [Coming from the Python gateway](docs/switch.md) | What changes |

## Contributing

Issues and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) shows how to build and test, and
[SECURITY.md](SECURITY.md) how to report a vulnerability. Changes are in the [changelog](CHANGELOG.md).

## License

[Apache License 2.0](LICENSE). Parts that come from other projects are named in the `NOTICE` files of their crates.
