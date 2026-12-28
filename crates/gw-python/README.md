# gw-python

The native gateway's senders as a Python extension, `forgebench_gateway_native`. The hosted control plane uses it to send
requests that it prepared itself: Anthropic Messages, token counts, and OpenAI Chat to `openai`, `openrouter` and `vultr`.
It runs the same crates as the standalone gateway. It decides nothing about access, money, audit or credentials.

The Python side is `app/providers/native_sender.py` in the hosted repository.

## How it works

| Subject | Rule |
| --- | --- |
| Threads | One runtime with one thread per process, for all event loops |
| Waiting | Never in Rust while Python's lock is held. A finished step puts its number in a list and one byte on a socket that the event loop watches. The runtime's thread never asks for the lock |
| Prompt | Borrowed from Python, not copied. It goes back through the port, so that only a thread with the lock lets go of it |
| Streams | Events that arrive while the reader is busy come together. With 64 KiB waiting, the provider isn't read |
| Cancel | `Call.cancel` or dropping the call drops the connection |
| Fork | A child gets its own runtime and connections, and never touches those of its parent |
| Panic | Ends one call with `ReadError`. In a method it becomes `RuntimeError` |
| Limits | One deadline up to the first output. After that the idle limit, or the deadline's length for each read |
| Second send | Only a refused thinking block, once, within the same deadline |
| Errors | Rust says what happened. Python builds the exception from the original text, so masking and fields are those of the Python sender |
| `sent` | False only if no request byte was written |

No unsafe code: `unsafe_code = "forbid"`. PyO3's own code and its generated glue are the exception that this can't see.

## Build and test

```sh
maturin build --release        # one wheel per CPU type for CPython 3.11 and later
cargo test                     # links libpython, so it needs a shared one
```

The main tests are in the hosted repository: `tests/test_native_sender_contract.py` runs every case against both senders.

## Dependencies

| Crate | Reason |
| --- | --- |
| `pyo3` | The binding. With `abi3-py311`, one wheel serves every later Python |
| `tokio`, `bytes` | As in the client |
