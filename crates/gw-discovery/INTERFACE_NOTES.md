# Notes for other packages

## For P13: `LocalReplies` in gw-attempts can't carry these caches yet

1. **`done(reply)` needs the provider's headers and raw body.** With only the client's body, a cache can't see `cache-control: no-store` or `set-cookie` from the provider, a repeated JSON key, or a reply from another model. Python checks all four before it stores. Please pass what `Filled` holds.
2. **`acquire(deadline)` needs the prepared upstream body.** Python checks it too, because an adapter can rename or drop fields. `ChatReuse::acquire` takes it, with the upstream model and the name of the reply contract.
3. **A third answer is missing.** `Reused::Bypass` sends without cache headers. Now every request with a cache gets `x-forgebench-cache: miss`.
4. If a request is cancelled while it waits, settle with `CACHE_WAIT_ABANDONED`. The hold is then released and no tokens count.
5. Call `done` only after settlement. If settlement fails, drop the request.

## For P14

- Check the operation grant first. The model detail routes need the grant of `/v1/models`, the two estimate routes that of `/v1/chat/completions` (`_GRANT_PATHS` in `standalone_auth.py`).
- `anthropic` is true if the request has an `anthropic-version` header, whatever its value. It also selects the dialect of refusals.
- `cooling` for `Discovery::list` is `DeploymentGroups::all_cooling` for this caller. An error there can't happen for a granted alias.
- `check_usage` returns the client. Read only its personal caps, never the team's.
- Estimates take a slot after the plan. A count charges the tokens, a quote charges one request with zero tokens, and neither touches a budget. Stop reading the body at `Estimate::max_bytes` and answer with `too_large`.
- Bind a cache only if `cacheable_target` returns a target. Pass `restricted` if the alias has a tool allowlist.
- Create one `Metrics` per process. Start `watch` before authentication, call `sent` after each write returns, and drop it at the very end. Give it `exchange.route()`, not the raw path. Call `interrupted` if the client left after the last write began.
- Starlette redirects `/v1/models/` to `/v1/models`. That stays with your redirects.

## For P17 to P21

`supported_params` is a table taken from Python's adapters. A test that sends each listed parameter through the native `prepare` would show if one of them drifts.

## For gw-types

- `GatewayError` has no place for extra headers, such as `retry-after` on a 429 with `detail`. `Refusal` adds them here.
- `Caps` in gw-policy-config loses the order of `daily` and `monthly`.
