# Run it

## Check before you start

`forgebench-gateway check` loads the settings, opens every store and prints each problem as `Gateway not started: ...`. Exit code 0 means that `serve` will start, 1 a problem, 2 wrong options. It never prints a value of a setting.

It finds everything that Python's `--check` finds, and more: whether Valkey answers and accepts the sign-in, whether this month's budget exists, whether saved limits differ from the policy, whether the keys in `FORGEBENCH_STORED_RESPONSES_KEY` and `FORGEBENCH_BATCH_STORAGE_KEY` are the ones the ledger was first used with, and whether the CA file, proxy addresses and vocabularies are usable. To check the options of `serve` too, such as a certificate, use `forgebench-gateway serve --check ...`.

Like Python, it creates a first budget or minute database if the policy names one that doesn't exist. It changes nothing in Valkey. It sends nothing to a provider, so it can't find a wrong provider key.

## Log

Lines of plain text on standard error, without a time or level: your container platform or journald adds the time. `--log-file PATH` writes them to a file too, with Unix time in front. The file only grows. To rotate it, restart.

There is no access log, as in Python by default, but every failed call has a line. No line has a prompt, a reply, a key or a client's data. Python's lines start with `INFO:`, `WARNING:` or `ERROR:`. These don't, so a filter on those words finds nothing. The lines to watch for:

| Line | Meaning |
| --- | --- |
| `Serving on ADDRESS` | Ready |
| `Budget hold ID may still be pending (REASON). Known spend: N` | Money stays reserved. Settle it with `forgebench-gateway ledger ... pending` and `apply` |
| `Some calls were still open at the end. Their holds stay pending.` | The same, after a stop |
| `Attempt ID: estimated after interruption, ...` | A client left a stream, and what had arrived was charged. Nothing to do. `Reasoning not counted` means that the provider may bill more, see [budgets.md](budgets.md) |
| `Attempt ID broke off after N web searches, ...` | The provider's stream broke, and its cost is unknown. The two attempts in the line belong to one call. Settle or release both together, by the provider's bill |
| `Took a forbidden web search out of a request for ALIAS` | `web_search_forbidden` did its work |
| `stopped with N connections cut, ...` | Requests were still open after `--graceful-timeout`. Their money may be pending too |
| `Failed: ROUTE for ALIAS, status N, request ID ID, provider's request ID ID` | See below |
| `A provider's reply was waiting unread. The gateway found it and goes on` | A fault in the gateway or its runtime, healed after 5 s. Please report it. `forgebench_gateway_lost_events_total` counts them |
| `new connections have to wait: ...` | The process has no free file descriptors |
| `Stopping. Open requests have N seconds.`, `Stopped` | A normal end |

### Find a failed call

Every answer has our ID in `x-request-id`, on Messages also in `request-id`. An error that came after a request to a provider has the provider's ID in `x-upstream-request-id`, if the provider sent one. Ask the user for the first, look for it in the log, and give the second to the provider's support:

    Failed: /v1/messages for claude, status 529, request ID 6f0c..., provider's request ID req_011C...

- `none` instead of the provider's ID: nothing was sent, there was no answer, or it had no ID that is fit to show.
- `for ALIAS` is there only if the key may use the model.
- `status 200, broken off`: the stream failed after its start.
- A refused key or a full budget is a failed call too, so a client that keeps asking fills the log. Lists of models and unknown paths have no line, and neither has a client that leaves.

## Budgets: what a refused client is told

| Why there is no room | Answer |
| --- | --- |
| Running requests hold the rest | 429 `budget_busy`, with `retry-after` of 5 to 10 seconds. It says so if the client's own requests are enough of a reason |
| The money of this day or month is spent | 429 `insufficient_quota` and `x-should-retry: false` |
| The request alone may cost more than the whole budget | The same, with both amounts |

With several budgets the most final reason counts. A hold that nobody will free counts as spent:

- **Its cost stayed unknown**, for example after a provider error: at once. With SQLite, other processes on the same file notice it 10 minutes after the request began.
- **Its gateway crashed, or it is Python's:** Valkey after 5 to 10 minutes in which requests were refused for it. SQLite 10 minutes after the request began, or for Python's after the first refusal.

A reply that streams for more than 10 minutes in another process on the same SQLite file counts as spent from then on, and so do long requests of a Python gateway (Valkey: 5 to 10 minutes). A client may then be told to stop although the money comes back. Requests of this process, and with Valkey those of every native gateway, are known to run however long they take.

With Valkey the gateways share what they run in `NAMESPACE:waits:YYYY-MM` and `NAMESPACE:waits:YYYY-MM:recent`. Allow these keys if the Valkey user is limited to some keys. Without them, or if they are lost, no money is at risk: every hold counts as a running request then. They expire by themselves, after 40 days and 1 day. Python and the ledger tools never read them, and the ledger itself is unchanged.

## Metrics

Set `FORGEBENCH_GATEWAY_METRICS_TOKEN` and read `GET /metrics` with it. Names, labels and buckets are Python's: `forgebench_gateway_requests_total`, `_active_requests`, `_time_to_first_body_seconds` and `_request_duration_seconds`, with the labels `operation` and `outcome`. One process has one set of numbers, so totals are right now. In Python each scrape reached any one worker.

## Stop

`SIGTERM` or `SIGINT`: the port closes at once. Open requests have 20 s (`--graceful-timeout`). What is still open is cut off and has 5 s to settle (`--settle-timeout`). Then the last late settlements have what is left. The process ends within both times plus 4 s, so 29 s by default, below the usual 30 s of Kubernetes. With a `preStop` pause, shorten `--graceful-timeout` by as much. A second signal skips the 20 s. The exit code is 0.

`SIGKILL` and a crash leave the holds of open requests pending, as in Python.

## SIGHUP and changed settings

`SIGHUP` changes nothing, and the log says so. Settings, the policy file and certificates are read only at the start. To change them, check the new ones and restart. Only the key database is read all the time: new, blocked and revoked keys count at once.

## Health

`/health/readiness`, `/health/liveliness`, `/health/liveness` and `/healthz` answer 200 while the gateway serves. They don't ask the stores or the provider.
