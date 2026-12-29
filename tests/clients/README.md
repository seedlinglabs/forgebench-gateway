# Client end-to-end suite

One command starts a gateway, drives each named client, and writes a pass, fail, or blocked report.

```sh
python -m pip install -r requirements-test.txt -r tests/clients/requirements.txt
npm ci --prefix tests/clients
python tests/clients/run.py --mode mock
```

Mock mode uses a local fake provider. Live mode starts a local gateway only when `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, and `FORGEBENCH_GATEWAY_MODELS` are already in the environment. Set `FORGEBENCH_GATEWAY_URL` to point the same clients at another host. That host must serve the aliases `chat` and `writer`.

Missing client binaries are blocked. They are never a pass.

The existing SDK checks in `tests/sdk/test_clients.py` stay the fast in-process gate.
