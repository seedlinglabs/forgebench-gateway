# Golden cases

Each JSON file under `corpus/` records what the Python gateway did with one client request. The path is the case ID: `corpus/PROVIDER/OPERATION/NAME.json`, for example `anthropic/chat/stream/clean`. Everything is synthetic. Keys look like `golden-key-openai`.

Start with `*/buffered/minimal` and `*/stream/clean`. Routes that can't stream have `stream/refused` instead.

## Fields

| Field | Meaning |
| --- | --- |
| `python` | SHA-256 of the Python package that was recorded. A different digest means the corpus is stale |
| `now` | The gateway's clock, in Unix seconds. It never moves during a case |
| `env` | The gateway's settings |
| `accounting` | `policy`: SQLite budget with prices, from `policy`. `hooks`: calls and outcomes were observed, but no price exists, so `held` and `charged` are null. `none`: nothing was metered |
| `policy` | The policy file. `${STATE}` is a private directory. Default prices are 3 per input token, 15 per output token, 2 per embedding token and 7 per speech character |
| `clients` | Keys registered in `key_db`, with their model and operation grants. `operations: null` means no restriction |
| `request` | What the client sent. The model alias is `public-alias` |
| `provider` | One entry per send, in order. `expect` is what the provider received. `reply` is what it answered. Empty means the request was refused before any send |
| `response` | What the client received |
| `call` | What admission saw, with the names from INTERFACES.md section 5. `null` if admission was never reached |
| `held` | Money reserved |
| `outcome` | What settlement saw: `state`, `status` and `proof` |
| `charged` | Money settled. `null` means the hold stays pending |
| `split_sensitive` | Only on some broken streams, where Python itself depends on how the bytes arrive. `response`: events that share a chunk with the error may be lost, so match `response`, `outcome.state` and `outcome.status` with the recorded chunks only. `charge`: whether the final usage is still read after the failure also varies, so the same goes for `proof` and `charged` |
| `attempts` | Only when a request was admitted more than once. The four fields above then repeat the last attempt |

`call.python` and `outcome.python` are Python's own fields. Use them to understand a result. The replayer never compares them.

## Bytes

A body or chunk is one of these:

- a string, which is the exact UTF-8 text
- `{"base64": "..."}`
- `{"file": "blobs/NAME.bin"}`, relative to `corpus/`, for anything above 4 KiB

`request.body` and `expect.body` for JSON are strings that contain JSON, so spacing and number text are preserved.

## Provider replies

`{"status", "headers", "chunks", "end"}`, where `end` is

- `clean`: the body ended by itself
- `cut`: the connection was lost after the last chunk
- `idle`: nothing more arrived until the gateway's idle limit

or `{"fail": KIND}` when there was no response: `connect`, `connect_timeout`, `write`, `read`, `read_timeout`.

Chunks are how the recording was made. The result must not depend on them, unless the case says `split_sensitive`. Bedrock chunks are binary AWS event frames.

## Client responses

Buffered responses have `body`. Event streams have `writes`, one string per write, and `end`: `clean`, or `cut` when the gateway broke off the connection. Only the joined text is compared, event by event.

## Values that change

| In the file | Matches |
| --- | --- |
| `<gen:N:hex32>`, `hex28`, `hex24`, `uuid` | An identifier the gateway invented, in that alphabet and length. The same N must be the same value everywhere in one response. Text around it, such as `chatcmpl-`, must match |
| `created` or `created_at` equal to `now` | The gateway's clock |
| `golden-boundary` | Any multipart boundary |

Everything else must match by the rules in WAVES.md section 3.

- `expect.headers` leaves out `host`, `content-length`, `transfer-encoding` and `connection`. `user-agent` and `accept-encoding` are present but not compared.
- `proof` is one of `"unsent"`, `"unknown"`, `{"final": {"prompt", "completion"}}`, `{"final_units": "11"}` or `{"local_replay": {"delivered"}}`. It follows the table in INTERFACES.md section 5.
- `call.units` is `[unit, quantity]`. The quantity is decimal text, because audio seconds have fractions.
