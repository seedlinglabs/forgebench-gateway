# ForgeBench Gateway

Serve multiple model providers through one HTTP endpoint or embed the gateway
in a Python application. Clients use a model alias and a gateway token.
The gateway resolves the alias, applies the client's limits and sends the
provider its own credential. You can run it without a ForgeBench account,
a control plane or an external database.

## Try it offline

Use Python 3.12 or newer. From this directory, run

```sh
python -m venv .venv
. .venv/bin/activate
python -m pip install .
python -m forgebench_gateway.standalone_demo
```

The demo sends three requests in memory. It uses placeholder keys, opens no
port and makes no provider calls. Expect

```text
Without a token 401
Buffered reply Echo from gpt-4o-mini: Say hello.
Streamed reply Echo from gpt-4o-mini: Say hello.
```

[Inspect the outgoing request](docs/guide.md#inspect-the-provider-request)
to see what the provider receives.

## Serve a model

Set `OPENAI_API_KEY` through your secret manager or process environment.
Generate a separate gateway token for the client. In the same shell, run

```sh
export FORGEBENCH_GATEWAY_MODELS='{"chat":"openai/gpt-4o-mini"}'
export FORGEBENCH_GATEWAY_TOKEN="$(python -c 'import secrets; print(secrets.token_urlsafe(32))')"
forgebench-gateway --check
forgebench-gateway
```

The check validates configuration offline. The server listens on
`127.0.0.1:8000`. Check readiness from a second terminal.

```sh
curl -fsS http://127.0.0.1:8000/health/readiness
```

Give the client only the gateway token. With that token in the client's
environment, this request calls the configured provider and can incur charges.

```python
import os

import httpx

response = httpx.post(
    "http://127.0.0.1:8000/v1/chat/completions",
    headers={"Authorization": "Bearer " + os.environ["FORGEBENCH_GATEWAY_TOKEN"]},
    json={"model": "chat", "messages": [{"role": "user", "content": "Say hello."}]},
    timeout=60,
)
response.raise_for_status()
print(response.json()["choices"][0]["message"]["content"])
```

## Where to go next

- [Connect clients and choose where access and spending are managed](docs/clients.md).
- [Choose a provider and find its required settings](docs/providers.md).
- [Embed the ASGI app](docs/guide.md#call-from-python) or [run Uvicorn](docs/guide.md#run-as-a-local-service).
- [Connect a custom endpoint](docs/guide.md#connect-your-own-gateway) or [use the Messages API](docs/guide.md#use-the-anthropic-messages-client-with-an-openai-model).
- [Refresh key permissions from a trusted publisher](docs/guide.md#accept-grants-from-a-trusted-publisher).
- [Configure shared limits](docs/guide.md#managed-storage-and-shared-policy-state) and [control tool access](docs/guide.md#limit-which-functions-an-alias-can-call).
- [Balance requests across replicas](docs/guide.md#balance-traffic-between-equivalent-replicas) and [handle errors](docs/guide.md#handle-gateway-errors-from-an-sdk).
- [Find the implementation and run the tests](CONTRIBUTING.md) or [review third-party notices](THIRD_PARTY_NOTICES.md).
