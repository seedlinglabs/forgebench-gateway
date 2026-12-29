# Cursor manual check

Cursor IDE can override the OpenAI base URL. The Cursor agent CLI cannot. Record each step. A missing record stays blocked.

Gateway URL for the local mock suite is `http://127.0.0.1:<port>/v1`. Use the gateway token from the suite process, never a provider key.

## Setup

1. Open Cursor Settings, then Models.
2. Enable the OpenAI API key and paste the gateway token.
3. Enable Override OpenAI Base URL and set it to the gateway `/v1` URL.
4. Add a custom model named `chat`.
5. Select `chat` in the chat panel.

## Chat

Send `Reply with exactly: hello gateway`.

Expected: the reply contains `hello gateway`.

Evidence:

## Stream

Send the same prompt and watch tokens arrive before the reply finishes.

Expected: streamed text contains `hello gateway`.

Evidence:

## Tools

Ask the agent to call a tool or apply a small edit that needs a tool.

Expected: the tool round-trip finishes, or record the exact error Cursor shows.

Evidence:

## Errors

Replace the key with `wrong-token` and send the chat prompt again.

Expected: Cursor shows an authentication error.

Evidence:

## Restore

Put the real gateway token back, or turn the override off.
