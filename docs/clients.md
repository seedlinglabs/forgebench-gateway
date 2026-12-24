# Connect clients

## Point a client at the gateway

Start with the [local service](../README.md#serve-a-model). Give each client
the gateway address, its gateway credential and a permitted model alias. Keep
provider credentials on the server. Use HTTPS outside the loopback examples.

| Library | Base URL for the local service | Model |
| --- | --- | --- |
| OpenAI | `http://127.0.0.1:8000/v1` | A Chat or Responses alias |
| Anthropic | `http://127.0.0.1:8000` | A Messages alias |

The OpenAI client appends the operation to the base URL. The Anthropic
client supplies the `/v1` prefix itself. With the OpenAI Python library
installed, the following sends a billable request using the README's
`chat` alias.

```python
import os

from openai import OpenAI

with OpenAI(
    api_key=os.environ["FORGEBENCH_GATEWAY_TOKEN"],
    base_url="http://127.0.0.1:8000/v1",
    max_retries=0,
) as client:
    for chunk in client.chat.completions.create(
        model="chat",
        messages=[{"role": "user", "content": "Say hello."}],
        max_tokens=32,
        stream=True,
    ):
        for choice in chunk.choices:
            print(choice.delta.content or "", end="")
```

For Messages, use a [native Anthropic model](guide.md#use-native-anthropic-messages-with-tool-permissions)
or explicitly [enable translation to Chat](guide.md#use-the-anthropic-messages-client-with-an-openai-model).
For offline examples of both client libraries, see the
[client checks](../tests/sdk/test_clients.py).

## Choose who manages access

| Deployment | Credential source |
| --- | --- |
| Local development | One gateway token |
| Independent service | Local key registry and policy |
| Embedded service | A trusted application refreshes short-lived grants |

An embedded service needs a publisher supplied by the host. This release
has no built-in console pairing. Stored Responses and managed Files and
Batches require the local SQLite key registry.

The host authenticates the publisher, validates its
policy and [publishes grants](guide.md#accept-grants-from-a-trusted-publisher)
to each worker. The gateway checks the local grant on every request. A
missing or expired snapshot returns 503. A token absent from a fresh
snapshot returns 401. Keep the client ID stable when rotating a token so
the same limits follow the client.

A grant's `client_id` selects which budget pays. Accept only client IDs,
models and operations assigned to that publisher. With budgets enabled,
a client without an applicable budget gets HTTP 403 on priced inference.
Grant refreshes leave prices, caps and provider credentials unchanged.
Changing a used cap before its UTC day or month ends can cause HTTP 503.
[Drain workers and change the policy at the boundary](budgets.md#change-a-budget).

## Keep existing clients working

Use `/health/readiness` to check the new gateway before routing traffic.
Verify each client’s model calls and any management endpoints it uses.

1. Keep existing workspaces on their current path. Start with isolated
   credentials, synthetic requests and a dedicated budget.
2. If an ingress shares an address with other services, forward only
   approved inference paths for the new deployment. Preserve the method,
   path, authentication headers and streaming response. Keep identity,
   health discovery and management routes with the services that own them.
3. Check the same aliases, operations, tool permissions, error responses,
   stream termination and usage with each client. Reject a configuration
   if a required control cannot be represented. Valkey resets minute limits
   at UTC minute boundaries. The in-process and SQLite limiters use rolling
   windows, so they can admit a different number of calls near a boundary.
4. Give a budget one spending authority. Share its counters across all
   replicas and [read live balances](guide.md#read-shared-spending) for
   reporting. Do not add team and client spend together. They can describe
   the same call. Track pending holds separately from committed spend.
5. Before switching ledgers in either direction, stop new admissions, drain
   active calls, reconcile outstanding holds and verify balances. Never
   retry a failed request automatically through a second gateway that can
   spend the same budget.
