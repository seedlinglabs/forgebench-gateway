# Working on the gateway

## Local development

Use Python 3.12 or 3.13. Activate a virtual environment at the project root.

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

## Keep the runtime portable

Some hosts embed the runtime under another package name on Python 3.11.
Use relative imports inside `forgebench_gateway/` and keep shared modules
compatible with Python 3.11 syntax and standard library APIs. The standalone
package and examples target Python 3.12 and 3.13. CI also imports the
shared source and runs its core tests directly on Python 3.11.

## Embed the gateway

Use [`forgebench_gateway.embedding`](forgebench_gateway/embedding.py) for
the supported Python interface. It exposes `from_environment`, `ClientAccess`,
`LeasedClientKeys` and `registration_digest`. Preserve these imports and the
[version 1 policy format](docs/guide.md#accept-grants-from-a-trusted-publisher)
when refactoring. The lower-level `create_app` hooks and internal modules may
change between versions.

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

Pick a provider, operation and model ID. Start by recording the request
that should reach the provider and the response the client should see.
Use a synthetic example based on the provider's documented API.

- **OpenAI-compatible Chat.** If the existing compatible endpoint supports
  the request, [configure it](docs/guide.md#connect-your-own-gateway).
  For a new built-in direct family, add its endpoint to `FAMILIES` and its
  verified model IDs to `MODELS` in [direct_chat.py](forgebench_gateway/providers/direct_chat.py).
  A catalog entry alone cannot enable a direct model.
- **A different wire format.** Keep the conversion in
  [providers/](forgebench_gateway/providers/). Register the operation in
  `HANDLERS` in [native.py](forgebench_gateway/providers/native.py).
  For translated Chat, follow [Cohere](forgebench_gateway/providers/cohere.py)
  and use `_translated` so the shared request checks still apply.

Check credential lookup and destination validation in
[cloud_config.py](forgebench_gateway/providers/cloud_config.py). Verify
that `_builder` in [parameter discovery](forgebench_gateway/providers/chat_parameters.py)
accepts the same Chat options as the adapter. For other operations check
[model discovery](forgebench_gateway/standalone_discovery.py). Update the
[provider matrix](docs/providers.md). The [model catalog](forgebench_gateway/routing/provider_catalog.json)
is a pinned snapshot for OpenAI, Anthropic and Gemini. Operators configure
their own prices.

### Check the response and the balance

[The Cohere tests](tests/test_adapter.py) show how to inspect the outgoing
request, check a translated reply, verify a reservation and prove a rejected
request never leaves the gateway.

A stream can report usage to the client while its charge remains pending.
For example, the Cohere adapter forwards the final counts, but the gateway
keeps the reservation because it cannot certify those counts for settlement.
Follow `usage_final` in [execution.py](forgebench_gateway/providers/execution.py)
and `NativeUsageEvidence` in [streams.py](forgebench_gateway/providers/streams.py).
Add a provider to the streamed Chat settlement allowlist in `execution.py`
only when its terminal event proves the final billable usage.
Test both committed and held amounts with `MemoryBudget`. When changing
stream handling, also check cancellation and a missing terminal event.

The optional [C extension](gateway_accel/) accelerates prompt estimates and the
JSON of large requests. The Python implementation must still work on its own.
The JSON functions return `NotImplemented` for any value that needs a decision,
so the existing codec reports every error. The
[request engine](forgebench_gateway/providers/prepared_request.py) declines such requests
in the same way. If you change request validation, sizing or the body sent to OpenAI
or Anthropic, change [its C pass](gateway_accel/request_prep.c) too.
[Its tests](tests/test_request_engine.py) compare both paths.

## Prepare a source release

Use a new version for each archive. Set the same version in
[the gateway](pyproject.toml) and [the optional accelerator](gateway_accel/pyproject.toml).
Check out the reviewed commit on the remote default branch or a retained
release branch. If the change was squash-merged, use the resulting commit.
Run these commands from the repository root with Python 3.12 or 3.13.

```sh
(
  set -eu
  commit="$(git rev-parse HEAD)"
  version="$(git show "$commit:pyproject.toml" | python -c 'import sys,tomllib; print(tomllib.loads(sys.stdin.read())["project"]["version"])')"
  prefix="forgebench-gateway-$version"
  mkdir "$prefix"
  git archive --format=zip --prefix="$prefix/" -o "$prefix/$prefix.zip" "$commit"
  cd "$prefix"
  shasum -a 256 "$prefix.zip" > SHA256SUMS
  shasum -a 256 -c SHA256SUMS
  echo "$commit"
)
```

Attach the ZIP and `SHA256SUMS` from the new directory to the draft
GitHub release. Record the full commit ID in the release notes.
A host needs the original ZIP to verify the import. Regenerating it with
another Git version or using an automatic source download can change the
checksum.

## Before opening a pull request

1. Keep the change focused. Describe the client-visible behavior, supported
   model IDs and any new settings. Link the provider specification for
   wire-format changes. Retain attribution for reused material.
2. Run the unit tests above. Run the SDK checks when changing client-visible
   behavior. Run `ruff check --target-version py311 .` with Ruff installed.
3. Include the results and the Python version. For a performance change,
   describe the workload, sample count, timer boundaries and error rate.
4. Update the relevant guide and include a small example with fake credentials.
   Keep customer payloads, local configuration and load-test output out of Git.
