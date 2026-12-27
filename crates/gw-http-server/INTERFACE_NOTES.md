# Interface notes from P03

Shared types come from `gw-types` (`HttpRequest`, `ResponseWriter`, `Handler`, `Gone`, `BoxFuture`). These points did not fit:

1. **`Handler` gets the whole body with the request.** INTERFACES.md section 11 authenticates (step 2) before it reads the body (step 5). With `Handler` alone, anyone could make the server store 64 MiB per connection without a key. This crate therefore serves a `Service`: `call(req, &mut dyn Exchange)`. `Exchange` extends `ResponseWriter` with `read_body(limit)`, `next_body()`, `body_length()`, `route()`, `request_id()`, `granted_alias()` and `relay()`. `WholeBody { handler, limit }` still serves a `Handler`. **P14 should implement `Service`.** I suggest moving `Service`, `Exchange` and `BodyError` to `gw-types`.
2. **`route()` against `HttpRequest::path`.** The path stays as sent, because the bridge needs it. Match routes on `exchange.route()`: percent-decoded as in Python, and with `/v1` added for unversioned aliases.
3. **`Fallback::forward` takes a `ResponseWriter`, which can't relay.** Python's replies carry their own length and headers. `Bridge::forward(&req, &mut dyn Exchange)` has the same meaning. Change the trait's parameter to `Exchange`.
4. **`gone()` also resolves when a graceful stop runs out of time** (after 20 s). Handlers then have 5 s to settle. This replaces Python's task cancellation.
5. **Clients that leave.** The handler runs on unless it watches `gone()`. That fits ruling 9.3: a buffered call finishes and settles. A client that closes only its sending side counts as gone, as with Uvicorn.
6. **Response header values are Latin-1**, one byte per character up to U+00FF. Anything else, and any line break, becomes a 500.
7. **The server owns** `content-length`, `transfer-encoding`, `connection`, `date`, `x-request-id`, `request-id` and the two LiteLLM headers. It also adds `x-should-retry: false` to errors on the compact route.

## Not here

- The hybrid's `plan`, `grant` and `conclude` messages. They need reservations, so they belong to P13. The bridge only sends whole requests, with `x-forgebench-front-client`.
- `/healthz/` with a trailing slash. Starlette redirects it with 307 like every other route. P14 decides about redirects for all routes at once.
- `--proxy-headers` and `--forwarded-allow-ips`. No Python code in the package reads the client address, so P29 can accept both flags and do nothing.
- `--stuck-timeout`, `--loop`, `--http`. They have no meaning without worker processes.
