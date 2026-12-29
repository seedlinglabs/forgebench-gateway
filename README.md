# ForgeBench Gateway

A self-hosted gateway for AI providers, in one binary. Your applications use the OpenAI, Anthropic or Gemini SDK
they already have, with the gateway's address and a gateway key. The gateway checks what the key may do, holds
money for the call, sends it to the provider with the provider's own key, and charges what the reply proves.

- **Aliases.** Clients ask for `chat`. You decide which provider and model that is, and can balance it over several keys.
- **Access per client and team.** Models, operations, tools, requests and tokens per minute, open requests.
- **Budgets per day and month.** The most that a call can cost is held before it is sent. If nobody can tell what it cost, the money stays held until you look.
- **Storage you choose.** Nothing, SQLite on one host, or Valkey for several.

It serves Chat Completions, Responses, Messages, Gemini, embeddings, rerank, moderation, OCR, images, speech and
transcription for 28 providers, and for servers of your own that speak the OpenAI or Anthropic format.

## Try it without a provider

You need Rust 1.93, a C compiler and CMake.

```sh
cargo run -- demo
```

This sends one Chat request without a key, one with it, and one stream to a fake provider inside the process. It
needs no account and no network.

## Run it

Take a binary from the [releases](https://github.com/seedlinglabs/forgebench-gateway/releases) (Linux, arm64 or
x86-64), or build it with `cargo build --release`. [Install](docs/install.md) has the details, also for containers.

```sh
export FORGEBENCH_GATEWAY_MODELS='{"chat":"openai/gpt-4o-mini"}'
export FORGEBENCH_GATEWAY_TOKEN="$(openssl rand -hex 32)"
export OPENAI_API_KEY=...
forgebench-gateway check
forgebench-gateway serve
```

```sh
curl http://127.0.0.1:8000/v1/chat/completions -H "Authorization: Bearer $FORGEBENCH_GATEWAY_TOKEN" \
  -H 'Content-Type: application/json' -d '{"model":"chat","messages":[{"role":"user","content":"Hello"}]}'
```

With one shared token there are no limits per client. For client keys, teams and budgets, write a
[policy file](docs/configuration.md#policy-file).

## Use it with Claude Code, Codex and SDKs

Give the models the names that the tools ask for. Claude Code also uses a small model for background work:

```sh
export FORGEBENCH_GATEWAY_MODELS='{"claude-sonnet-5-6":"anthropic/claude-sonnet-5-6","claude-haiku-5-5":"anthropic/claude-haiku-5-5","gpt-6.2-sol":"openai/gpt-6.2-sol"}'
```

**Claude Code**

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8000
export ANTHROPIC_AUTH_TOKEN=<gateway key>
export ANTHROPIC_MODEL=claude-sonnet-5-6
claude
```

**Codex**, in `~/.codex/config.toml`

```toml
model = "gpt-6.2-sol"
model_provider = "gateway"

[model_providers.gateway]
name = "gateway"
base_url = "http://127.0.0.1:8000/v1"
env_key = "GATEWAY_KEY"
wire_api = "responses"
```

**SDKs:** OpenAI's take `base_url="http://127.0.0.1:8000/v1"`, Anthropic's `base_url="http://127.0.0.1:8000"`, both with the gateway
key as `api_key`. LangChain, the Vercel AI SDK and LiteLLM work the same way.

## Safe by default, faster if you choose

The defaults keep money and records exact. A few settings in the [policy file](docs/configuration.md#policy-file) trade
some of that for speed or for fewer refused calls. All of them are for the operator. No client can set them.

| Setting | Default | If you change it | What you give up |
| --- | --- | --- | --- |
| `reserve_max_output` | `true`: holds the most a call can cost | `false` holds an estimate, so small budgets refuse fewer calls | Many calls at once can pass a budget |
| `limit_output_tokens` | Not set | Lowers the output limit of requests, so each call holds less | A long answer ends at that limit |
| `valkey_budget_allowances` | `false`: every call goes to Valkey | `true` takes budget in portions. Busy clients save trips to Valkey, about 0.3 ms for a short reply in our tests | The ledger is up to about 6 seconds behind, and single calls have no entry of their own |
| `budget_db` or `valkey_budget_namespace` | Neither: no budgets, nothing to ask | SQLite for one host, Valkey for several | Without a store, nothing limits spending |

[Budgets](docs/budgets.md) explains each of them.

## How fast it is

Measured on 29 December 2026 on one AWS machine (c8g.xlarge, 3 CPUs for the gateway), with a stand-in for the provider,
one client key and one monthly budget for every gateway. Time to the first content, typical request:

| Request | No gateway | This gateway | Bifrost 2.9.2 |
| --- | --- | --- | --- |
| Chat, 4 kB | 0.9 ms | 1.3 ms | 1.7 ms |
| Messages, 66 kB with 18 tools | 1.0 ms | 1.6 ms | 3.3 ms |
| Messages, 1 MB | 3.4 ms | 4.5 ms | 15.0 ms |
| Highest load, Messages with 66 kB | | 2,078/s or more | 511/s |

[Benchmarks](docs/benchmarks.md) has the setup, the settings and more results.

## Read more

- [Migrate from LiteLLM](docs/migrate-from-litellm.md)
- [Configuration](docs/configuration.md): every variable and policy field
- [Install](docs/install.md), [operate](docs/operations.md), [limits](docs/limits.md) and [what is in the binary](docs/supply-chain.md)
- [Coming from the Python gateway](docs/switch.md)
- [Architecture](docs/architecture.md): the way of a request, the crates and the rules for money
- [Contributing](CONTRIBUTING.md), [reporting a vulnerability](SECURITY.md) and the [changelog](CHANGELOG.md)

## Licence

[Apache License 2.0](LICENSE). Parts that come from other projects are named in the `NOTICE` files of their crates.
