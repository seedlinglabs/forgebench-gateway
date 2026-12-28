# Interrupted replies

What this gateway does with a budget that the Python gateway doesn't do in the same way. The rest is in Python's `docs/budgets.md`.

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
