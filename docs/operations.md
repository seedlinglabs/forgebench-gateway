# Run it

## Check before you start

`forgebench-gateway check` loads the settings, opens every store and prints each problem as `Gateway not started: ...`. Exit code 0 means that `serve` will start, 1 a problem, 2 wrong options. It never prints a value of a setting.

It finds everything that Python's `--check` finds, and more: whether Valkey answers and accepts the sign-in, whether this month's budget exists, whether saved limits differ from the policy, whether the keys in `FORGEBENCH_STORED_RESPONSES_KEY` and `FORGEBENCH_BATCH_STORAGE_KEY` are the ones the ledger was first used with, and whether the CA file, proxy addresses and vocabularies are usable. To check the options of `serve` too, such as a certificate, use `forgebench-gateway serve --check ...`.

Like Python, it creates a first budget or minute database if the policy names one that doesn't exist. It changes nothing in Valkey. It sends nothing to a provider, so it can't find a wrong provider key.

## Log

Lines of plain text on standard error, without a time or level: your container platform or journald adds the time. `--log-file PATH` writes them to a file too, with Unix time in front. The file only grows. To rotate it, restart.

There is no access log, as in Python by default. No line has a prompt, a reply, a key or a client's data. Python's lines start with `INFO:`, `WARNING:` or `ERROR:`. These don't, so a filter on those words finds nothing. The lines to watch for:

| Line | Meaning |
| --- | --- |
| `Serving on ADDRESS` | Ready |
| `Budget hold ID may still be pending (REASON). Known spend: N` | Money stays reserved. Settle it with `forgebench-gateway ledger ... pending` and `apply` |
| `Some calls were still open at the end. Their holds stay pending.` | The same, after a stop |
| `Attempt ID: estimated after interruption, ...` | A client left a stream, and what had arrived was charged. Nothing to do. `Reasoning not counted` means that the provider may bill more, see [budgets.md](budgets.md) |
| `Attempt ID broke off after N web searches, ...` | The provider's stream broke, and its cost is unknown. The two attempts in the line belong to one call. Settle or release both together, by the provider's bill |
| `Took a forbidden web search out of a request for ALIAS` | `web_search_forbidden` did its work |
| `stopped with N connections cut, ...` | Requests were still open after `--graceful-timeout`. Their money may be pending too |
| `new connections have to wait: ...` | The process has no free file descriptors |
| `Stopping. Open requests have N seconds.`, `Stopped` | A normal end |

## Metrics

Set `FORGEBENCH_GATEWAY_METRICS_TOKEN` and read `GET /metrics` with it. Names, labels and buckets are Python's: `forgebench_gateway_requests_total`, `_active_requests`, `_time_to_first_body_seconds` and `_request_duration_seconds`, with the labels `operation` and `outcome`. One process has one set of numbers, so totals are right now. In Python each scrape reached any one worker.

## Stop

`SIGTERM` or `SIGINT`: the port closes at once. Open requests have 20 s (`--graceful-timeout`). What is still open is cut off and has 5 s to settle (`--settle-timeout`). Then the last late settlements have what is left. The process ends within both times plus 4 s, so 29 s by default, below the usual 30 s of Kubernetes. With a `preStop` pause, shorten `--graceful-timeout` by as much. A second signal skips the 20 s. The exit code is 0.

`SIGKILL` and a crash leave the holds of open requests pending, as in Python.

## SIGHUP and changed settings

`SIGHUP` changes nothing, and the log says so. Settings, the policy file and certificates are read only at the start. To change them, check the new ones and restart. Only the key database is read all the time: new, blocked and revoked keys count at once.

## Health

`/health/readiness`, `/health/liveliness`, `/health/liveness` and `/healthz` answer 200 while the gateway serves. They don't ask the stores or the provider.
