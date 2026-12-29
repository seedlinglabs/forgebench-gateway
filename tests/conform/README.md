# Black-box suite

441 checks of access, budgets, forwarding, streams and shutdown, against any binary: real sockets, a real Valkey, and
a scripted provider. It knows nothing about the code. `release/conform.sh` runs it in a container without a network.

```sh
cargo build --release -p gw-server --features lab
export PYTHONPATH=/path/to/python-gateway   # reads the ledger and creates it
python3 tests/conform/conform.py --slow --cmd 'target/release/forgebench-gateway {config}'
```

`--list` shows the checks, `--only 2,3.1` picks some, `--json FILE` saves the result. It needs `valkey-server` and the
Python packages of the Python gateway. `FAIL` fails the run. `DIFFERS` is a rule that this gateway breaks on purpose; `DIFFERENCES` in
`conform.py` has the reason. If one of those stops showing, the summary says so in `differences_not_seen`.

## Config

The command gets the path of a file like this. A build with the feature `lab` reads it. For a release binary,
`release/tests/conform_gate.py` turns it into the environment and the policy file of an operator.

```json
{"listen": "0.0.0.0:8080", "upstream": "http://HOST:PORT", "workers": 4, "provider_key": "synthetic-provider",
 "models": {"ALIAS": {"family": "openai", "model": "UPSTREAM_MODEL"}},
 "keys": [{"sha256": "hex of the client's token", "client": "demo", "models": ["ALIAS"], "operations": ["/v1/chat/completions"], "expires_at": null}],
 "team": {"demo": "team"},
 "limits": {"client:demo": {"daily": 100, "monthly": 100}, "team:team": {"daily": 100, "monthly": 100}},
 "price": {"input_per_token": 2, "output_per_token": 8},
 "valkey": "127.0.0.1:6379", "namespace": "test"}
```

## Rules

The first part of a check's number is its rule.

| Rule | What |
| --- | --- |
| 1 | One credential. None, a wrong or an expired one is 401, a missing grant 403. It is never logged or forwarded |
| 2 | The whole body, up to 16 MiB. Ambiguous framing is 400 and closes |
| 3 | Strict JSON: no repeated keys, no trailing data, at most 512 levels |
| 4, 5 | The most that the call can cost is held for client and team, day and month, in one step. No room is 429, no store is 503, and nothing is sent |
| 6 | The request goes out once, with the provider's key and no client headers |
| 7 | A buffered reply is settled before it is sent |
| 8 | Each event goes out as it arrives. A stream is settled before its end is |
| 9 | What each ending does to the hold. See [architecture.md](../../docs/architecture.md) |
| 10 | Every response has its own request ID. Provider errors keep their status |
| 11, 12, 13 | Connections, shutdown, and the state after the whole run |
