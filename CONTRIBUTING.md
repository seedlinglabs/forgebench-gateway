# Working on the gateway

## Local development

Activate a Python 3.12 or newer virtual environment at the project root.

```sh
python -m pip install -e .
python -m unittest discover -s tests -v
```

The tests use an in-memory ASGI client and a fake provider. Keep credentials,
captured prompts and live endpoints out of fixtures. To try an optional
feature, install its [extra](docs/guide.md#optional-dependencies) in the same
environment.

To check the OpenAI and Anthropic client libraries against both local and
externally managed keys, run

```sh
python -m pip install -r requirements-test.txt
python -m unittest discover -s tests/sdk -v
```

These checks also run offline. The client libraries are optional and are
excluded from the gateway's runtime dependencies.

## Follow a request

Start with [the demo](forgebench_gateway/standalone_demo.py). Its `reply`
function receives the HTTP request a provider would see. The same
`create_app` factory builds the service and the embedded application.

| Concern | Entry point |
| --- | --- |
| Assemble the ASGI app and manage pool lifetime | [standalone.py](forgebench_gateway/standalone.py) |
| Resolve aliases, provider credentials and endpoint settings | [standalone_config.py](forgebench_gateway/standalone_config.py) |
| Authenticate a caller and check model and tool grants | [standalone_auth.py](forgebench_gateway/standalone_auth.py) and [gateway_core/access_policy.py](forgebench_gateway/gateway_core/access_policy.py) |
| Apply request and spend limits | [standalone_admission.py](forgebench_gateway/standalone_admission.py) and [gateway_core/](forgebench_gateway/gateway_core/) |
| Select a deployment and handle a retry | [standalone_attempt.py](forgebench_gateway/standalone_attempt.py) |
| Choose the adapter for the request | [standalone_dispatch.py](forgebench_gateway/standalone_dispatch.py) and [providers/native.py](forgebench_gateway/providers/native.py) |
| Observe stream usage and settle a call | [providers/execution.py](forgebench_gateway/providers/execution.py) |
| Send HTTP requests and release connections | [providers/transport.py](forgebench_gateway/providers/transport.py) |

## Change an adapter

Use the closest existing adapter in [providers/](forgebench_gateway/providers/)
as a starting point. Keep wire-format conversion there and keep authorization
and accounting shared. Check the model's advertised capabilities against the
requests the adapter accepts. The [model catalog](forgebench_gateway/routing/provider_catalog.json)
provides API modes for discovery and controls which models accept OpenAI
Chat and Gemini-format requests. Check the mode when adding a model.
Operators configure their own rates.

Use a fake provider to check both sides of a request. Assert what leaves
the gateway, then check what the client sees. For a stream, include the last
usage event and close the iterator on cancellation. For changes to access
or limits, verify a denied request never reaches the provider.

The optional [character counter](gateway_accel/) accelerates prompt estimates.
The gateway must still work with the Python implementation alone.
