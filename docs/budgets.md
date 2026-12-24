# Set a spending limit

Use this example for **one machine**. It gives a client named `reports` a
$5 daily budget and a $50 monthly budget. Its team has $20 a day and $100
a month. Every call must fit all four limits. The client can also read its
own balance.

The gateway reads the rules from JSON at startup. It keeps keys and spend in
separate SQLite files. No ForgeBench account or admin service is required.

## Create a client and ledger

Start in a shell with the [gateway installed](../README.md#try-it-offline).
These commands create a new private directory under your home directory.
Keep that directory across restarts. Repeating setup creates a different
client and an empty ledger.

```sh
umask 077
state="$(mktemp -d "$HOME/.forgebench-budget.XXXXXX")"
python -m forgebench_gateway.gateway_core.manage_keys --db "$state/keys.db" \
  create --client-id reports --model chat --no-expiry \
  --operation /v1/chat/completions --operation /v1/usage/self \
  --out "$state/reports.key"
ledger="$(python -m forgebench_gateway.gateway_core.provision_budget --db "$state/spend.db")"
```

Only the client needs the contents of `reports.key`. This example key
doesn't expire. Use `--expires-at` with a Unix timestamp in seconds for a
time-limited grant.

## Write the policy

Use the same shell. The example uses **one million units per dollar**.
An input token costs two units and an output token costs eight. These are
example prices. Replace them with rates for your deployment before sending
real traffic. The price entry uses the upstream model ID. Clients use `chat`.

```sh
unset FORGEBENCH_GATEWAY_TOKEN
export FORGEBENCH_GATEWAY_MODELS='{"chat":"openai/gpt-4o-mini"}'
export FORGEBENCH_GATEWAY_POLICY="$state/policy.json"
cat > "$FORGEBENCH_GATEWAY_POLICY" <<JSON
{
  "version": 1,
  "key_db": "$state/keys.db",
  "budget_db": "$state/spend.db",
  "budget_ledger_id": "$ledger",
  "client_budgets": {"reports": {"daily": 5000000, "monthly": 50000000}},
  "client_teams": {"reports": "finance"},
  "team_budgets": {"finance": {"daily": 20000000, "monthly": 100000000}},
  "model_prices": {
    "openai": {
      "gpt-4o-mini": {
        "text": {"input_per_token": 2, "output_per_token": 8, "reserve_max_output": true}
      }
    }
  },
  "self_usage_clients": ["reports"]
}
JSON
OPENAI_API_KEY=offline-placeholder forgebench-gateway --check
```

The placeholder applies only to the offline check. Before starting
`forgebench-gateway`, supply `OPENAI_API_KEY` to the server through your
secret manager. Share the server URL, the `chat` alias and the generated
client credential with the client. Keep the provider credential on the server.

## Read the balance

With the server running, run this in a client shell where `REPORTS_KEY`
contains the client credential. Reading a balance sends no inference request.

```python
import os
import httpx

response = httpx.get(
    "http://127.0.0.1:8000/v1/usage/self",
    headers={"Authorization": "Bearer " + os.environ["REPORTS_KEY"]},
)
response.raise_for_status()
print(response.json()["budgets"]["daily"])
```

Before the first call, expect `cap` and `remaining` to both be `5000000`,
with `committed` and `pending` at zero. The endpoint only exposes the client's
own budgets. A team can run out while the client still has a balance.

## What happens on a call

- Include `max_tokens` or `max_completion_tokens` in the Chat request. With
  `reserve_max_output` enabled, the gateway reserves estimated input plus
  the requested output maximum before sending. An unaffordable reservation
  returns `insufficient_quota` before the provider receives a request.
- The gateway charges verified usage and releases any unused reservation.
  An interrupted stream or missing usage can leave a pending hold. An input
  underestimate can make the final charge exceed the reservation.
- Daily and monthly periods follow UTC. Keep the same ledger when restarting.
  For multiple hosts, configure [shared Valkey storage](guide.md#managed-storage-and-shared-policy-state)
  and point every replica at the same primary and budget namespace.
