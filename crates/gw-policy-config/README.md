# gw-policy-config

Loads the gateway's configuration (package P06): environment, policy file, model catalog, deployments and access rules.

```rust
let config = gw_policy_config::load_process()?; // or load(&|name| ...)
for line in &config.notices { /* log once */ }
```

- `load` accepts and refuses what the Python gateway does and gives the same message. A message names the setting and never contains a configured value.
- `load_with(env, true)` is for a process that supplies client keys itself (`"key_source": "external"`).
- `AccessPolicy` decides on operations and models. `catalog()` is the bundled model catalog.
- Loading creates and changes nothing. It reads the policy file and checks the owner, mode and identity of the state files.

## What the stores still check

Python opens its databases while it loads. Here P08 to P11 do that afterwards. They find a damaged key database, a wrong ledger identity, and minute or slot limits that differ from the saved ones. `messages` holds Python's texts for these. So `check` must open the stores too before it reports success.

## Differences from Python

| Setting | Python | Here |
| --- | --- | --- |
| Counts of 2^64 or more, money of 2^127 or more, `order` outside 64 bits | Accepted | Refused by name |
| Alias or upstream model with an unpaired surrogate | Sometimes accepted, but no client can send it | Refused |
| Timeout above ten years | Accepted | Stored as ten years |
| Database number of 2^64 or more in the Valkey address | Accepted, then refused by the server | Stored as the largest number, then refused by the server |
| `FORGEBENCH_GATEWAY_HTTP_TRANSPORT`, `_JSON_DECODER`, `_TEXT_COUNTER`, `_REQUEST_ENGINE` | Choose an implementation, and may need extra packages | No effect and a notice. Unknown names are still refused. `aiohttp` with a proxy is accepted |
| `valkey_pipeline` in the policy | Turns pipelining on or off | Same checks, then no effect and a notice. The native client always pipelines |
| `VOICE_MAX_*` that isn't an integer | Uploads fail | Default limit and a notice |
| Unknown `GATEWAY_RESPONSE_CONTRACT` | Chat fails | `enforce` and a notice |
| A setting that isn't UTF-8 | Depends on the setting | Refused by name |

## Tests

`cargo test` in the build image. The image has no `cryptography`, `prometheus_client` or `gateway_accel`, so the Python side runs with stand-ins. None affects a decision. The reference is `../wt-rc5`, or the checkout in `GW_REFERENCE`. `tests/differential.rs` generates cases with `tests/oracle.py`, loads them here, loads them in Python, and compares the decision, message, whole configuration and 20 access decisions per accepted case. `GW_CASES` and `GW_SEED` change the sample. `GW_SKIP_DIFFERENTIAL=1` skips it on a machine without Python.

If the Python lists change, copy `routing/provider_catalog.json` to `data/` and run `PYTHONPATH=REFERENCE python3 tests/tables.py > data/tables.json`. A test fails until both match.

## Dependencies

| Crate | Reason |
| --- | --- |
| `gw-types` | Shared types |
| `rustix` | The effective user ID, for the owner check on state files. The standard library needs unsafe code for it. Not on the list in INTERFACES.md |
| `sha2` | Digests of reserved credentials |
| `serde_json` | Tests only |

The JSON reader is private. It copies Python's leniency and error positions, which `gw-json` rightly doesn't.
