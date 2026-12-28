# Budgets

What this gateway does with a budget that the Python gateway doesn't do in the same way. The rest is in Python's `docs/budgets.md`.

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

## When a client leaves a stream

A user presses Esc, or a client times out. The gateway charges what the provider had sent by then and gives the rest of the hold back at once.

| Situation | Charge |
| --- | --- |
| Before the first event | The input |
| In the middle | The input and the output that had arrived. The provider's own counts win. Without them, the input is the estimate made before the call, and the output is all text, reasoning and tool arguments, with at least one token for each event that carried any |
| The provider's final usage had arrived | That usage |
| Bedrock Chat | Bedrock keeps generating after a disconnect. The gateway reads its stream to the end in the background and charges the real usage. At most 100 streams at once and 10 minutes each. Past that, what arrived |
| The provider broke the stream off, or sent an error in it | Unknown, so the hold stays |
| The gateway stops | Unknown, so the hold stays |

For Messages and Responses the gateway closes the connection to the provider at once, so that the provider can stop too. Minute limits follow the charge. A buffered call runs to its end without its client and is charged as usual.

Each estimated charge leaves a line in the log, with the provider's request ID:

    Attempt ID: estimated after interruption, 812 input and 96 output tokens, charge 1204, openai request req_...

**Reasoning that the stream doesn't show can't be charged.** The provider bills it all the same. The line then ends with `Reasoning not counted, at most N output tokens`. N is the output limit of the request minus what was counted, so the real gap is usually far smaller. If Anthropic sends the encrypted copy of its reasoning, its length is counted.
