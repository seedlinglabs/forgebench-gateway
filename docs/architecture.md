# Architecture

One process, one binary. Every crate is in `crates/`.

## The way of a request

1. **Read.** `gw-http-server` parses the request strictly and limits its size and time.
2. **Who and what.** `gw-server` finds the client by its key, checks the model and operation, and looks up the alias.
3. **Prepare.** A translator turns the request into the provider's. It refuses here what the provider can't do, before any money is held.
4. **Hold.** `gw-size` gives the most tokens the call can use. `gw-attempts` takes a slot, a place in the minute, and the money for that size.
5. **Send.** `gw-http-client` adds the provider's key and sends once.
6. **Answer.** The translator turns the reply, or each event of a stream, into the client's format. An observer in `gw-wire` reads the usage beside it.
7. **Settle.** The hold becomes the real cost, zero, or stays pending.

## Rules

1. **Translators do no I/O.** Bytes in, bytes out. That is why recorded cases are enough to test them.
2. **A lost hold stays pending.** `Reservation` is finished once. Nothing returns money by default, not even a crash.
3. **Only proof changes money.** Zero only if no byte can have reached the provider. A charge only from usage that the format proves to be final. Everything else waits for an operator.
4. **A request is written to a provider at most once.** Connecting may be tried again. After a 2xx, an error tells SDKs not to retry.
5. **Keys join last.** A translator never sees a provider key, and every error text is masked.
6. **Refuse what can't be represented.** Never drop a field that changes meaning or cost.
7. **Input never causes a panic.** Lints forbid `unwrap`, `expect` and `panic!` outside tests.

Client text is forwarded as it was written where that is possible: only the model name and a few fields are
replaced in the bytes.

## What each ending does to the hold

| Ending | Hold |
| --- | --- |
| Verified usage, also if the client left or the gateway stopped after it | Charged |
| Nothing was sent: no connection, or the gateway refused | Released |
| The provider was too busy: a complete 429 or 529, or OpenAI's 503 `server_is_overloaded`, without usage | Released. The idempotency key is free again |
| Any other provider error | Pending |
| A buffered reply that broke the reply contract, with usage | Charged |
| A stream that did | Pending |
| The client left a stream before its usage | What arrived is charged, the rest released |
| The gateway stopped before the usage | Pending |
| Anything else | Pending, with the provider's request ID beside it |

An answer waits for its settlement for 2 seconds. If the store is still away, the log gets a line with the attempt
and its exact cost, the client gets its answer, and the settlement repeats until the store accepts it. Nothing of
this is on disk: after a crash, settle by hand with the amount from the log. Other stores hold a client up for 2
seconds at most too. A store that contradicts the hold fails the call.

## Crates

| Crate | Holds |
| --- | --- |
| `gw-server` | The binary: routes, checks, dispatch, start and stop |
| `gw-cli` | The commands `check`, `keys`, `ledger` and `demo` |
| `gw-types` | Shared types and traits, and Python's rules for text |
| `gw-json` | Strict JSON, spans to replace, output like Python's `json.dumps` |
| `gw-wire` | Event streams, uploads, usage and the check of a reply |
| `gw-size` | Token estimates, media sizes, the local tokenizer |
| `gw-http-server`, `gw-http-client` | HTTP/1.1 and TLS on both sides |
| `gw-policy-config`, `gw-policy-rules` | Loading the configuration. Deciding with it: access, pools, prices |
| `gw-attempts` | Holds, retries and settlement of one call |
| `gw-store-local`, `-sqlite`, `-valkey-limits`, `-valkey-money` | Keys, budgets, minutes, slots and replay in memory, SQLite and Valkey |
| `gw-prov-openai`, `-messages`, `-responses`, `-claude-chat`, `-cloud`, `-gemini`, `-units`, `-media` | Translators, by wire format |
| `gw-bridges` | Chat models for clients that speak Messages or Gemini |
| `gw-stored-responses`, `gw-batches` | Responses, files and batches that belong to one client key |
| `gw-discovery` | Model lists, key and usage reports, metrics, caches |
| `gw-grant-feed` | Client keys from a control plane, while serving |
| `gw-python` | The provider senders as a Python extension |
| `gw-golden` | Recorded cases and their replay. Tests only |

## The Python gateway

There is also a gateway in Python. Both read the same configuration and can use the same databases and Valkey at
the same time, so keys, spend and pending holds carry over in both directions. For that, some rules have to agree
to the letter: what counts as white space, how a number is printed, the text of a table definition, the Lua
scripts. Comments say "Python" there. Change such a rule in both.
