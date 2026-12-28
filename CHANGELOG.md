# Changelog

## Unreleased

### Check before you upgrade

- **Budgets are strict by default.** A call now holds the most it can cost, so a
  burst can't pass the budget. Near the limit fewer calls run at once. A policy
  without `reserve_max_output` changes its behaviour. Set it to `false` for a model
  to keep the old one, and `max_output_tokens` if the gateway doesn't know the model.
  See [strict and relaxed holds](docs/budgets.md#strict-and-relaxed-holds).
- **Extra charges are refused under a budget.** Priority tiers, code execution and
  other extras ran without a price before.
- **Web searches count.** They use the list price if the policy sets
  `cost_estimate_units_per_usd`, or your own `web_search_per_call`. Without either they
  are refused. Requests without a limit get one of 10 searches.
- A missing price is now HTTP 400 instead of 503, which clients repeat.

### Clients

- Codex CLI works. Images work under a budget, also in Responses. New OpenAI text
  models work in Chat.
- A spent budget answers with `x-should-retry: false`, and the provider's own
  `x-should-retry: false` reaches the client.
- Token counting and moderation need no price.
- A hold is released at once if the provider was too busy to start.

## 1.0.0rc5

### Check before you upgrade

- **Valkey over TLS.** The gateway now checks that the server's certificate
  names the host in a `rediss://` URL. If your URL has an IP address or another
  name, [fix the URL or the certificate](docs/guide.md#managed-storage-and-shared-policy-state)
  first. Otherwise every call that needs Valkey gets a 503.
- **Request bodies have limits.** One body can have up to 64 MiB, and all open
  bodies of a worker share a quarter of the memory. Requests beyond that get
  413, 429 or 503 before they are read. A body that arrives too slowly gets 408.
  JSON can nest up to 512 levels with every decoder. Deeper requests get 400.
  See [the settings](docs/guide.md#limit-the-memory-of-request-bodies).
- **Proxy settings.** The gateway doesn't start if `httpx` can't use the proxy
  variables, for example with an IPv6 range in `NO_PROXY`. Before, it started
  and every provider request failed.

### Budgets

- Usage that can't be true for a request is no longer charged. The reply is
  delivered, [the hold stays pending](docs/budgets.md#what-happens-on-a-call) and a
  warning names it. On Valkey, such a reply was lost with a 503 that SDKs retry.
- A paid reply is delivered even if its settlement is late. The settlement
  repeats in the background.
- SQLite writes the waiting charges of a worker in one transaction, and
  workers take turns.
- `valkey_budget_allowances` and `valkey_pipeline` reduce round trips to Valkey.
  Both are off by default.

- Impossible usage doesn't count towards minute limits either.
- A stream's charge and content depend on the order of its events, no longer on
  how the network grouped them. Usage counts if it came before the event that
  broke the stream.
- With `aiohttp`, a reply that ends in a connection reset is a failure and its
  hold stays pending. Before, it could pass for a complete reply and be charged.

### Safety

- An error after a provider's 2xx answer always has `x-should-retry: false`, so
  that SDKs don't pay twice. This now also covers embeddings, images, audio,
  reranking, moderation, OCR, Responses and failures of the gateway itself.
- A provider's own `x-should-retry: false` on an error reaches the client on every
  route, and the gateway's own retries follow it. `true` is never passed on.
- Errors have the provider's request ID as `x-upstream-request-id`. A warning in the
  log names it together with the gateway's `x-request-id`.
- Provider errors on `/v1/messages` keep Anthropic's `"type": "error"` envelope.
- Checked aliases pass only known members of a buffered reply, a Messages reply
  and a stored reply, so that a tool call can't hide in an unknown one.
- If an upload takes a second or more, the client's key is checked again before
  anything is sent to the provider.
- Idempotency claims and key revocations survive a power failure.
- Error texts also hide keys that follow a JSON escape such as `\n`.

### Performance

- `python -m forgebench_gateway.workers` serves one port from several processes.
- The optional C extension can read, check and write whole requests. See
  [the settings](docs/guide.md#speed-up-large-requests).
- Provider connections are reused more, and streams, tools and long
  conversations need less CPU.

### Fixes

- A web search on `gpt-4o-mini` and `gpt-4.1-mini` is charged its fixed 8,000 input
  tokens once, and the hold also covers found text.
- With `aiohttp`, events that arrive just before a malformed chunk always count.
- Lists, objects and infinite numbers where a role, a type, `choices` or a token
  count belongs no longer cause a 500.
- With `aiohttp`, a reply with broken chunks fails at once. Before, the client could
  wait until the request timeout.
- An emoji written as a JSON escape no longer limits a request to 253 levels.
- An error event whose name is written with escapes ends a Chat stream as an error.
- A client that is cancelled while it takes a slot or minute in Valkey gives it back.
- A WebM upload with an impossible length gets 413 instead of 500.
- A batch submission without a usable answer is logged with its budget hold.
