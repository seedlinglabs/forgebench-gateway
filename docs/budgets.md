# Set a spending limit

Use this example for **one machine**. It gives a client named `reports` a
$5 daily budget and a $50 monthly budget. Its team has $20 a day and $100
a month. Every call must fit all four limits. The client can also read its
own balance.

The gateway reads the rules from JSON at startup. It keeps keys and spend in
separate SQLite files.

## Create a client and ledger

Start in a shell with the [gateway installed](../README.md#try-it-offline).
These commands create a new private directory under your home directory.
Keep that directory across restarts. Repeating setup gives the same client
ID a new credential, a new registry and an empty ledger. Earlier spend
stays in the original ledger.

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

When you enable budgets, every inference call needs a client or team budget
and a price for the selected model and operation. The gateway returns HTTP
403 if the client has no applicable budget and HTTP 503 if pricing is
unavailable.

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
  The SQLite key registry is local to one host. To manage grants across
  hosts, [connect a trusted publisher](guide.md#accept-grants-from-a-trusted-publisher).

## Change a budget

The gateway reads the policy at startup. The first successful reservation
fixes the cap for that client or team for the UTC day or month, even if the
charge later settles to zero. A different value for a used cap makes new
reservations return HTTP 503. Restore the original value and restart all
workers to recover. Keep the same ledger and identifiers.

To change an active cap, schedule the change for the next UTC day or month.
If both periods change, use the month boundary.

1. Prepare the policy and [provision the next Valkey month](guide.md#managed-storage-and-shared-policy-state)
   if needed.
2. Pause new calls before the boundary. Drain the workers, check pending
   holds and stop every worker using the old policy.
3. Start all workers with the new policy after the boundary. Check readiness
   and confirm the new limits before reopening traffic.

SQLite starts each new period automatically. Valkey starts each new day
within a provisioned month. Provision every UTC month before it begins,
even when the caps stay the same. A missing month causes HTTP 503 on
budgeted calls. The readiness endpoint checks neither the stores nor
the next month. Verify provisioning separately.

Adding a cap partway through a period misses earlier spend. Removing a cap
stops tracking that balance. A new namespace would also disconnect the
gateway from its existing holds.
