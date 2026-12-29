# Budgets

How the gateway holds and charges money, and the settings that change it.

## What is held before a call

By default the most that the call can cost, so that no burst can pass a budget. `"reserve_max_output": false` turns that off, in a `text` price for that price or next to the prices of a model for all of them. At the start, one line in the log names the mode of every model. A second one warns if strict and relaxed models spend from the same budgets, because the relaxed ones can push them over.

**What we don't know is refused.** Under a budget, a tool, an option or a kind of content passes only if it is known to cost nothing beyond its tokens. Everything else gets a 400, also when a provider adds it later. That covers other tools that the provider runs, web search without a price, faster or regional tiers, PDFs and audio. Python passes unknown options on.

**An image is held at its largest size**, even with `"detail": "low"`. On some OpenAI models `low` costs more than `high`.

### Smaller holds for small budgets

Claude Code asks for up to 32,000 tokens of output and more, and each call holds that much until it ends. `limit_output_tokens` in a `text` price lowers the limit in the request itself:

```json
"text": {"input_per_token": 200, "output_per_token": 1000, "limit_output_tokens": 16000}
```

The provider enforces it, so the smaller hold is still the most that a call can cost. A request with a lower limit keeps it, one without any gets this one. A fixed thinking budget in Messages is lowered with it. **An answer that reaches the limit ends early**, with `max_tokens` or `length` as its reason. The setting is off unless you write it. It doesn't apply to batches, stored responses and compaction.

### Fewer trips to Valkey

`"valkey_budget_allowances": true` in a policy with `valkey_budget_namespace`. The default is `false`. The gateway then
takes a small portion of budget for each busy client and admits whole text and embeddings calls from it, without
asking Valkey each time. Streams, speech and clients with only a few calls a second still ask for each call.

- A portion is an ordinary hold of at most 1% of the smallest remaining limit, so all gateways together still keep to every limit.
- The ledger's spent amount is up to about six seconds behind, longer if Valkey is away. Close to a limit, a call can be
  refused while an unused portion is on its way back.
- Calls from a portion have no entry of their own in the ledger, except those whose cost stays unknown.
- Keep the clocks of gateways and Valkey within 30 seconds of each other.

You can turn it on and off with a rolling restart. Gateways with and without it can share a ledger.

## Cached input and long prompts

A provider charges less for input that it reads from its cache, more for input that it writes there, and on some models more for a very long prompt. The gateway charges what the provider's usage report says about each part. Python charges the full input price for all of it, so its balances are higher than the invoice for clients like Claude Code and Codex.

**For OpenAI and Anthropic you have to set nothing.** The gateway knows the published ratios to the input price, by exact model name or dated version. At the start, one line in the log names each model and where its prices come from. A model that isn't in the list, and every other provider, pays the full input price for cached input.

**If such a model charges extra for cache writes or long prompts, set those prices.** Examples are Claude at Bedrock and OpenAI's special versions, such as `gpt-6.2-cyber`. Without them the balance is lower than the invoice, and a strict budget can be passed by the difference.

To set your own, add these to a `text` price. All are units per token:

| Setting | Meaning |
| --- | --- |
| `cache_read_per_token` | Input read from the cache. At most `input_per_token` |
| `cache_write_short_per_token` | Input written for the shorter time: 5 minutes at Anthropic, 30 minutes at OpenAI |
| `cache_write_long_per_token` | Input written for the longer time: an hour at Anthropic, 12 hours at OpenAI |
| `long_prompt_tokens`, `long_prompt_input_per_token`, `long_prompt_output_per_token` | Above so many input tokens, cached ones included, the whole request has these prices. Set all three together. Cached input keeps its ratio to the input price |

- **Units:** a cached token often costs a tenth of an input token. A setting takes whole units only, so leave the field out or use more units per dollar if the real price has a fraction. The published ratios are exact, and only the sum of a call is rounded up.
- **The hold** uses the dearest price that the request can cause: that of a cache write if it asks for one or if the provider writes unasked, as OpenAI does from GPT-5.6 on, and the price of a long prompt as soon as the input can be that long. Text that a web search can find counts too.
- **If the provider's numbers don't add up**, or parts of them are missing, that part has the dearest price that the request can cause. Writes that the report shows are charged even if the request asked for none.
- With web search, OpenAI and Anthropic report the input of all steps as one sum. If the sum is above the limit for long prompts, the call has the higher price, although each step may have been shorter.

## When a client leaves a stream

A user presses Esc, or a client times out. The gateway charges what the provider had sent by then and gives the rest of the hold back at once.

| Situation | Charge |
| --- | --- |
| Before the first event | The input |
| In the middle | The input and the output that had arrived. The provider's own counts win. Without them, the input is the estimate made before the call, and the output is all text, reasoning and tool arguments, with at least one token for each event that carried any |
| The provider's final usage had arrived | That usage |
| The provider's count can't be true, such as more input than the model can read | Unknown, so the hold stays |
| Bedrock Chat | Bedrock keeps generating after a disconnect. The gateway reads its stream to the end in the background and charges the real usage. At most 100 streams at once and 10 minutes each. Past that, what arrived |
| The provider broke the stream off, or sent an error in it | Unknown, so the hold stays |
| The gateway stops | Unknown, so the hold stays |

For Messages and Responses the gateway closes the connection to the provider at once, so that the provider can stop too. Minute limits follow the charge. A buffered call runs to its end without its client and is charged as usual.

Each estimated charge leaves a line in the log, with the provider's request ID:

    Attempt ID: estimated after interruption, 812 input and 96 output tokens, charge 1204, openai request req_...

**Reasoning that the stream doesn't show can't be charged.** The provider bills it all the same. The line then ends with `Reasoning not counted, at most N output tokens`. N is the output limit of the request minus what was counted, so the real gap is usually far smaller. If Anthropic sends the encrypted copy of its reasoning, its length is counted.

## Web search

OpenAI (Responses) and Anthropic (Messages) run web searches and charge for each. With a budget they need a price. In a model's `text` price:

| Setting | Meaning |
| --- | --- |
| `web_search_per_call` | Units per search. The default is the list price of both, $10 for 1,000, if the policy sets `cost_estimate_units_per_usd`. Without a price, a request that offers search gets HTTP 400 |
| `max_web_searches` | The limit for requests that set none, 10 by default. The gateway adds it to the request: `max_tool_calls` for OpenAI, `max_uses` for Anthropic |

- The hold has the price of all searches that may run and 128,000 input tokens for what they find. For `gpt-4o-mini` and `gpt-4.1-mini` it has another 8,000 input tokens for each search, which OpenAI bills as a fixed block.
- The charge uses the number of searches in the provider's answer. If it reports none, the hold stays. The fixed block is added only if the reported input is too small to contain it.
- **Found text can pass a budget.** No provider limits what it bills for it, and the hold has 128,000 tokens of it. What goes beyond is charged when the call ends. Until then the ledger doesn't show it, and calls that run at the same time add up. The most that one call can bill as input is the model's context window, once more for each search: 11 million tokens for ten searches with a window of a million. A lower `max_web_searches` lowers that too.
- If a stream breaks after searches, they can have cost more than the hold has. The gateway then holds the difference too, as a second attempt, as far as the budget has room. The log names both attempts. Settle or release them together.
- If the client leaves after searches, each search that began is charged, and the text it found as far as the stream shows it. OpenAI doesn't show it.
- Anthropic's other tools that run at the provider, such as code execution and web fetch, get HTTP 400 with a budget.

## Forbid web search

    "web_search_forbidden": {"clients": ["alice"], "aliases": ["gpt"]}

Both lists are optional, but one of them must have a name. An unknown alias stops the start. An unknown client doesn't, so check the ID. The setting works with and without a budget. **Python doesn't know it and refuses to start with such a policy file.** Use it only where this gateway runs alone.

**The gateway changes requests for this.** Codex with older models offers web search in every request, so a refusal would stop it altogether. Therefore:

| The request | What happens |
| --- | --- |
| Offers web search beside other tools | The search tool is taken out, also from a namespace or an `additional_tools` item. The rest goes to the provider. The response has the header `x-removed-tools: web_search`, and the log gets a line. The model can't search and may say so |
| Offers nothing but web search, forces it, or names a model that always searches | HTTP 400. The text names the way to turn it off in Codex. Claude Code's WebSearch sends such requests, and it shows the text |

Nothing is held or charged for a search that was taken out. A function of the client's own that is called `web_search` stays. So do tools that fetch a page by its address.
