# Switch from Python, and back

Only the command changes. The environment, `policy.json`, databases and Valkey stay as they are.

| Python | Native |
| --- | --- |
| `forgebench-gateway` | `forgebench-gateway` |
| `forgebench-gateway --check` | the same, or `forgebench-gateway check` |
| `python -m forgebench_gateway.workers --workers 4 --host 0.0.0.0 --port 8000 ...` | `forgebench-gateway serve` with the same options |
| `python -m uvicorn forgebench_gateway.standalone:from_environment --factory --host H --port P` | `forgebench-gateway serve --host H --port P` |
| `python -m forgebench_gateway.gateway_core.manage_keys ...` | `forgebench-gateway keys ...` |
| `python -m forgebench_gateway.gateway_core.provision_budget ...` | `forgebench-gateway ledger provision ...` |
| `python -m forgebench_gateway.gateway_core.valkey_policy provision ...` | `forgebench-gateway ledger month provision ...` |
| The `reconcile_*` modules | `forgebench-gateway ledger ...`, same JSON |

A service that starts Python by a full path, for example in a virtual environment, needs the new path. Both programs have the same name, so check with `forgebench-gateway --version`. Python doesn't know that option.

## Steps

1. Read [differences.md](differences.md). Look for the entries marked **Check first**.
2. As the gateway's user and with its environment, on the machine that has Python:
   ```sh
   forgebench-gateway check --against-python --python /path/to/venv/bin/python
   ```
   It loads the setup with both and compares aliases, models and the fingerprints of shared limits. It must end with `Python reads this configuration the same way.`
3. Back up the state directory while no gateway runs, or your Valkey as usual.
4. Stop Python with `SIGTERM` and wait for its end. Start native with the same options.
5. Look at `/health/readiness`, the log and the first requests.

With Valkey for all limits, both can run at the same time and you can move traffic step by step. With SQLite they can too, on one host and as one user. With limits in memory each counts alone, so together they allow twice as much. Managed batches must run on one side only.

## Back

Stop native with `SIGTERM`, start the Python command again. Nothing has to be converted: spend, keys, idempotency keys, stored responses, files and batches carry over in both directions. Native-only options (`--max-body-bytes` and the like) must go from the command.

Never change a limit, price, namespace or team in the same step as the switch.

## What was tested

`release/tests/switch.py` makes a setup with the Python tools, compares 41 requests on the same starting state, then runs Python, native, Python and so on over one state. On SQLite and on Valkey, every answer was the same except for two listed differences, spend was exact, replays never reached the provider again, and each side read the other's keys. On SQLite, that includes stored responses, files and batches.
