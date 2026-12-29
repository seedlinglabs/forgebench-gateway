# gw-server

The binary `forgebench-gateway`: routes, access, checks and dispatch. The order of the checks is a contract. It is in `src/app.rs`.

## When things break

`./system.sh all [COMMIT]` builds a commit and tests money and access under failure on it: restarts, a frozen or lost
store, a full disk, a provider that breaks off, faults put into the code, Python to native and back, and a long mix.
It needs Docker, the image of `release/Dockerfile.tests` and a checkout of the Python gateway in `PYTHON_GATEWAY`.
Each part takes less than ten minutes once its dependencies are compiled, runs alone with `./system.sh PART`, and can
run beside the others.

## By hand

These start real processes. They need the Python gateway on `PYTHONPATH`, `valkey-server`, and a gateway in `BINARY`,
built with `cargo build -p gw-server --features lab` for the first two.

| Script | Compares or checks |
| --- | --- |
| `tests/py/order.py` | Two faults in one request: the same error wins as in Python. A revoked key stops at once |
| `tests/py/sdk.py` | The Python gateway's tests with the OpenAI, Anthropic and Google SDKs, against this gateway |
| `tests/py/objects.py` | Stored responses, files, batches and caches, side by side with Python |
