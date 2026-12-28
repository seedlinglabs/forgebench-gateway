# Set a spending limit

Use this example for **one machine**. It gives a client named `reports` a
$5 daily budget and a $50 monthly budget. Its team has $20 a day and $100
a month. The estimated cost of each call must fit all four limits. The client
can also read its own balance.

The standalone gateway reads its limits from the JSON policy at startup.
Changing a budget in the ForgeBench console does not update this file.
A grant publisher can refresh key permissions while the gateway runs.
In this example, keys and spend live in separate SQLite files.

## Create a client and ledger

Start in a shell with the [gateway installed](../README.md#try-it-offline).
These commands create a new private directory under your home directory.
Keep that directory across restarts. Repeating setup gives the same client
ID a new credential, a new registry and an empty ledger. Earlier spend
stays in the original ledger.

```sh
umask 077
state="$(mktemp -d "$HOME/.forgebench-budget.XXXXXX")"
printf 'Save this state directory for restarts\n%s\n' "$state"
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

Use the same shell. Prices and limits must be whole numbers in the same
unit. Choose the unit before creating the ledger. This example uses
**100 million units per dollar**. A rate of $0.15 per million input tokens
becomes 15 units per token, and a $5 limit becomes 500 million units.

These are example prices. Use the rates for your deployment. Put the
upstream model ID in the price entry. Clients use the alias `chat`.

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
  "client_budgets": {"reports": {"daily": 500000000, "monthly": 5000000000}},
  "client_teams": {"reports": "finance"},
  "team_budgets": {"finance": {"daily": 2000000000, "monthly": 10000000000}},
  "model_prices": {
    "openai": {
      "gpt-4o-mini": {
        "text": {"input_per_token": 15, "output_per_token": 60}
      }
    }
  },
  "self_usage_clients": ["reports"]
}
JSON
OPENAI_API_KEY=offline-placeholder forgebench-gateway --check
```

`--check` loads the configuration. It does not send a request or check
every client, alias and operation against the budget rules. When adding a
model, configure its price and try a small request with a budgeted key.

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

Before the first call, expect `cap` and `remaining` to both be `500000000`,
with `committed` and `pending` at zero. The endpoint only exposes the client's
own budgets. A team can run out while the client still has a balance.
A budget refusal does not say which limit was reached.

## Strict and relaxed holds

By default a hold is a ceiling for the cost of its call:

| Part | What is held |
| --- | --- |
| Output | The request's output limit times the number of choices. Thinking counts toward that limit. Without a limit, the model's longest reply |
| Text, tools, history | One token for each byte of the request, plus 1,280 tokens. No tokenizer makes more tokens than bytes. Usual text needs about a quarter of that |
| Images | The largest size that the provider's own rules allow. For OpenAI images with a known size, the cost of that size |
| Embeddings | One token for each byte |
| Speech | The exact number of characters |

Only a margin covers the instructions that a provider adds for tools and output
formats, because just Anthropic publishes their size (up to 804 tokens, or 974 for
its text editor). If a server behind `openai_compatible` adds a long prompt of its
own, its usage can pass the hold. Such a charge isn't made. The hold stays pending
for you to settle, as with any usage that can't be true.

The ledger counts your flat price per token. If the provider charges more, for
example for cache writes or long prompts, enter the higher price.

**What users notice.** Near the end of a budget fewer calls run at the same time,
and a call is refused although its real cost would have fit. A Claude Code request
with a limit of 32,000 tokens and 300 KB of context holds about 332,000 tokens for
a few seconds. A daily budget should be several times the largest hold.

**Turn it off for a model** with `"reserve_max_output": false` in its text price, or
next to the prices for all of them. The hold is then the estimated input and half
of it as output, as before this became the default. More calls run in parallel, and a burst
can spend many times the budget. At start, one log line names the mode of each model.

A budget covers tokens at the normal price and web searches. The gateway refuses with
HTTP 400 what else costs extra: other tools that the provider runs, plugins, fallback models, remote MCP
servers, server-side compaction, priority and fast tiers, US-only inference, audio
and PDFs.

## Web search

Codex and Claude Code search with tools that OpenAI and Anthropic run and charge for.
Under a budget they need a price per search.

| Setting in the `text` price | Meaning |
| --- | --- |
| `web_search_per_call` | Units per search. For models of `openai` and `anthropic` the default is their list price, $10 for 1,000 searches ([OpenAI](https://developers.openai.com/api/docs/pricing), [Anthropic](https://platform.claude.com/docs/en/about-claude/pricing#web-search-tool)). The gateway can only convert it if the policy sets `cost_estimate_units_per_usd`. Without a price, a request that offers search gets HTTP 400 |
| `max_web_searches` | The limit for requests that set none, 10 by default. The gateway adds it as `max_tool_calls` for OpenAI, where it counts every built-in call, and as `max_uses` for Anthropic. A client's own limit stays as it is |

The hold covers the highest number of searches. The charge uses the number that the
provider reports. If it reports none, the hold stays pending. At start, a log line says
for each model where its search price comes from.

**Found text can pass a strict budget.** Providers bill the text of found pages as input
and publish no limit for it. The hold includes 128,000 tokens for it. What a request
finds beyond that is charged too, so the budget can be passed by that difference.

For `gpt-4o-mini` and `gpt-4.1-mini` OpenAI bills 8,000 input tokens per search. Its
documents don't say whether the reported usage contains them. The gateway adds them only
if the reported input is smaller than the searches alone would be. The hold has both the
8,000 for each allowed search and the 128,000 for found text.

Other tools that a provider runs stay unavailable with a budget. Each would need a
price, a limit that the provider enforces and a count in the reply:

| Tool | What is missing |
| --- | --- |
| Code interpreter, code execution | A price per container and minute. No request field limits the time |
| File search | A price per call, and one for storage, which no request pays |
| Image generation | A price per image size and quality, and a limit on the number of images |
| Web fetch, tool search | No extra charge, but no limit for the text they bring in unless the request sets one |
| Hosted computer use, remote MCP | No published limit for the calls and their results |

## What happens on a call

When you enable budgets, every inference call needs a client or team budget
and a price for the selected model and operation. The gateway returns HTTP
403 if the client has no applicable budget and HTTP 400 if the model has no
price for the operation. Calls that the provider doesn't charge for need no price
and take no money: Anthropic's token counting
([free to use](https://platform.claude.com/docs/en/build-with-claude/token-counting))
and OpenAI's moderation
([free to use](https://developers.openai.com/api/docs/guides/moderation)).
OpenAI's guide says nothing about the price of counting input tokens, so that
stays unavailable with a budget.

- The gateway reserves the most that the call can cost before sending. If that
  doesn't fit, the client gets HTTP 429 with `insufficient_quota` and
  `x-should-retry: false`, which stops Claude Code, Codex and most SDKs at once.
- The gateway charges verified usage and releases the rest at once.
- If the provider was too busy to start, the whole hold is released at once: HTTP
  429 or 529, or OpenAI's 503 with the code `server_is_overloaded`, as a complete
  error without usage. A warning names the attempt and the provider's request.
- An interrupted stream or missing usage can leave a pending hold.
- Usage that can't be true for the request isn't charged. The client gets its
  reply, the hold stays pending and a warning names the attempt and the reported
  counts, so that you can [settle it](guide.md#recover-a-pending-spend-reservation)
  with the provider's invoice. This applies above twice the output limit plus
  131,072 tokens, and for text above two input tokens per body byte plus 131,072.
  Images, files, hosted tools and searches can add input that isn't in the
  body, so those requests are only checked against 16,777,216 tokens. So is
  output without a limit.
- If the ledger is locked, full or unreachable once the provider has answered,
  the client still gets its reply, after at most about two seconds. See
  [late settlements](#late-settlements).
- Text budgets use the configured input and output rates. Messages cache
  reads and writes count at the input rate. Long prompts use the same rates
  as short ones. Compare these settings with your provider's invoice.
- Daily and monthly periods follow UTC. Keep the same ledger when restarting.
  For multiple hosts, configure [shared Valkey storage](guide.md#managed-storage-and-shared-policy-state)
  in place of `budget_db` and `budget_ledger_id`. Point every replica at the
  same primary and budget namespace. Switching stores does not transfer
  balances or pending holds. The SQLite key registry is local to one host.
  To manage grants across hosts, [connect a trusted publisher](guide.md#accept-grants-from-a-trusted-publisher).
- With SQLite, each worker writes the reservations and charges that are waiting
  in one transaction, and workers take turns. Each call needs two commits, so
  keep the ledger on a local disk with fast syncs. Leave its journal mode as it is.

## Late settlements

A reservation is on disk before a request is sent. If the final charge cannot
be written when the reply is ready, the gateway delivers the reply and repeats
the settlement until the store accepts it. This applies to SQLite and Valkey,
and to buffered replies and streams. Until then:

- The whole estimate stays reserved, so no limit can be passed. `pending`
  includes it and `committed` does not.
- The reply has no `x-litellm-response-cost` header.
- Repeating its idempotency key returns the stored reply.

The `forgebench_gateway.gateway_core.settlement` logger warns before the reply
goes out, with the attempt ID and the known spend, and reports at `INFO` when
the attempt settles. At shutdown it has five seconds to finish and logs an
`ERROR` for each attempt that is left. After that, or if the process is killed
first, the reservation stays pending. Use the logged spend to
[settle it](guide.md#recover-a-pending-spend-reservation).

New calls still need a reservation, so they return HTTP 503 while the ledger is
unavailable. The call also fails if the store answers but its record contradicts
the reservation, for example after someone replaced the ledger. Creating a stored
response fails too, because its handle only becomes valid in the transaction that
settles it.

## Restart without resetting spend

Set `state` to the directory printed during setup. Restore
`FORGEBENCH_GATEWAY_MODELS` and your provider credential, then point
the gateway at the saved policy. Keep the same pricing unit.

```sh
unset FORGEBENCH_GATEWAY_TOKEN
export FORGEBENCH_GATEWAY_POLICY="${state:?Set state to the saved directory}/policy.json"
forgebench-gateway --check && forgebench-gateway
```

## Change a budget

The gateway reads the policy at startup. The first successful reservation
fixes the cap for that client or team for the UTC day or month, even if the
charge later settles to zero. A different value for a used cap makes new
reservations return HTTP 503. Restore the original value and restart all
workers to recover. Keep the same ledger and identifiers.

To change an active cap, schedule the change for the next UTC day or month.
If both periods change, use the month boundary. Changing the pricing unit
affects every cap and every price. Reconcile outstanding holds in the old
unit first. If any cap is monthly, switch units at the UTC month boundary.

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

## Reduce Valkey round trips

Set `"valkey_budget_allowances": true` in a policy that uses
`valkey_budget_namespace`. The default is `false`. Each worker then reserves
a small allowance for each busy client and admits buffered text and
embeddings calls from it. Streams, speech and clients with fewer than about
four calls a second per worker still reserve each call.

- Every allowance is an ordinary reservation of at most 1% of the smallest
  remaining limit, so estimates still fit every limit across workers.
- `committed` lags by up to about six seconds, or longer during a Valkey
  outage. `pending` includes idle allowances. Close to a limit, a call can be
  refused while that idle money is on its way back.
- If calls cost more than their allowance holds, the worker reports the
  overrun at once, as it does without allowances. It also gives every
  unfinished call a hold of its own in the same step, even with no money left.
- Calls settled from an allowance have no record of their own in the ledger.
  Calls with unknown usage get one, with any provider request ID. So do calls
  that finish more than about five seconds after their allowance closes.
- Keep worker clocks within 30 seconds of the primary. Calls reserve
  individually during the last 30 seconds of each UTC day.

You can turn this on or off with a rolling restart. Workers with and without
allowances, including older versions, can share a ledger. Allow at least
five seconds after the last call for a worker to stop.

If a worker cannot open an allowance, calls reserve individually. The
`forgebench_gateway.gateway_core.valkey_allowance` logger warns once per
client and outage, and reports recovery at `INFO`. It also logs any hold that
stays unsettled for several seconds.

### Reconcile an allowance

A worker that crashes, or stops while Valkey is unreachable, leaves its
allowances pending. The money stays reserved, so the client can spend less but
never more. An unresolved allowance also prevents sealing the month.

[`reconcile_valkey_policy pending`](guide.md#recover-a-pending-spend-reservation)
marks these records with `"allowance": true`. The last part of their attempt
IDs starts with `a110ca7e`. One allowance covers many calls of one client,
so no single provider request explains it.

1. Stop all writers and back up the ledger. Settle every other pending record
   for that client and day first.
2. Search the worker logs for the allowance ID. After a failed shutdown they
   show its known spend, and list each call that this amount does not include.
   Add the verified cost of those calls. A call with its own record in the
   ledger is not part of the allowance.
3. After a crash there is no such log. If you keep complete usage records,
   price the client's calls for that UTC day and subtract the client's daily
   `committed` balance. The rest belongs to its pending allowances. With more
   than one, apply it all to one of them and `confirmed_non_spend` to the others.
4. If you cannot establish the exact amount, leave the allowance pending.

### Share one Valkey connection

Set `"valkey_pipeline": true` with any Valkey namespace to send all of a
worker's budget, limit, concurrency and idempotency operations over one
connection per event loop. Operations that arrive together leave in one write.
This needs `hiredis`, which `requirements-valkey.txt` installs. Startup fails
if it is missing.

The default is `false`, which uses a pool of up to 128 connections. With one
connection, a lost or late reply fails every operation in flight on that worker
instead of one. The setting does not change the data in Valkey, so you can also
change it with a rolling restart.

## Size and close a Valkey month

Each reservation adds a record to a monthly hash. Settlement updates that
record and keeps it for replay checks. Saving a provider request ID adds
index entries. Estimate capacity from the number of reservations across
all clients, including retries that create new attempts.

Measure memory growth with representative traffic. Include earlier months
you still retain, the append-only log on disk and room for background
rewrites. Use a durable primary with eviction disabled and no expiry on
ledger keys. Alert before memory or disk space runs out. A failed write can
block a new call or leave an existing hold pending. Restore capacity before
[reconciling holds](guide.md#recover-a-pending-spend-reservation).
Never delete or re-provision an active ledger to make room.

After the UTC month ends, drain its requests and back up the ledger.
Reconcile holds using the original client and team scopes and limits.
To seal the month before archiving it, use the same Valkey connection
environment variable as the gateway and pass its budget namespace.

```sh
python -m forgebench_gateway.gateway_core.valkey_policy seal --namespace NAME --month YYYY-MM
```

Sealing requires zero pending holds. It leaves the hash in place.
