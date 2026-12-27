# gw-policy-rules

The gateway's local rules (package P12). Pure functions and in-process counters, no I/O.

| Module | Replaces | What it decides |
| --- | --- | --- |
| `pool` | `gateway_core/deployment_pool.py` | Which replica serves a request: five strategies, cooldown, RPM, TPM, concurrency, input size, order |
| `groups` | `standalone_deployments.py`, `DeploymentConfig.bind_pools` | Which tagged replicas a team may use |
| `state` | `gateway_core/deployment_state.py` | Whether a request is tied to one provider account and must not use a pool |
| `tools` | `gateway_core/tool_permissions.py` | Which tools a Chat request may name and a reply may call |
| `price` | `text_pricing.py`, `embeddings_pricing.py`, the speech part of `budget_policy.py` | Holds and charges in whole ledger units |
| `evidence` | `gateway_core/budget_evidence.py` | Which provider request ID belongs to a pending hold |
| `estimate` | `gateway_core/cost_estimate.py` | USD quotes for given token counts |

`types` re-exports what it uses from `gw-types`. [INTERFACE_NOTES.md](INTERFACE_NOTES.md) lists what other
packages need to know.

## Money

Amounts are `u128` and every operation is checked. If a hold does not fit, the call is refused with the
usual 429 `insufficient_quota`. If a charge does not fit, or its evidence is incomplete, the hold stays pending.

## Dependencies

Only `gw-types`. Exact decimals for quotes need one multiplication and one addition, so a big-number crate
wasn't worth it. Tests use `serde_json` to read cases, with number text preserved.

## Tests

`tests/reference.py` generates random cases and answers them with the Python gateway. `tests/reference.rs`
replays them. Python 3.12 and the gateway source are required: without them the tests fail, they don't skip.
Run them in the `fb-rust` image with `PYTHONPATH=/p/src`:

```sh
cargo test --release
GW_SEED=2 GW_CASES=5 cargo test --release pool_schedules
```

`src/unprintable.rs` comes from `tests/unprintable.py` (Unicode 15.0, as in Python 3.12).
