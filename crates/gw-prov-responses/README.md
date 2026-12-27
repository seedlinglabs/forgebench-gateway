# gw-prov-responses

The OpenAI Responses API for six provider families. It ports `responses.py`, `response_compaction.py`, `azure_responses.py` and the Responses parts of `customer_gateway.py`, `openai_response_contract.py` and `execution.py`.

| Family | Responses | Input tokens | Compaction | Streams can prove usage |
| --- | --- | --- | --- | --- |
| `openai` | Text, functions, encrypted reasoning, continued windows | Yes | Yes | Yes |
| `azure` | Text, functions | | | Yes |
| `openai_compatible_responses` | Text | | | Yes, checked event by event |
| `openrouter`, `xai`, `bedrock_mantle` | Text, functions | | | Never |

| Module | Holds |
| --- | --- |
| `request` | The translator: order of checks, URLs, splicing |
| `rules`, `compaction` | What a request or window may contain |
| `size` | The `Call` |
| `reply`, `stream`, `customer` | Replies and events |
| `mask` | Keys, private names and encrypted payloads in failures |
| `json` | Reads provider JSON the way Python does, unpaired surrogates included |

Requests are always spliced: the model, `store` and the input items an SDK decorated. Text deltas pass as they came. Read [INTERFACE_NOTES.md](INTERFACE_NOTES.md) before connecting this crate.

## Differences from Python

| Input | Python | Here |
| --- | --- | --- |
| A failure quotes at least 31 bytes of a payload in a field other than `message` | Hides only a complete payload, or text that is nothing but a piece of one | Hides the field |
| A payload in `type`, `status` or `object` of a failure, or in another line of the event | Shown | Hidden |
| The key beside a failed response in an event of another type | Shown | Hidden |
| A key, private name or payload as a member name in a failure | Shown | Hidden. Names of the protocol stay, and hidden names are numbered if two would be equal |
| An event with lone CR line ends that holds the key or a payload | Relayed unread | 502 |
| A `data:` line of a rewritten event with spaces before it | Relayed next to the new one | Replaced |
| Unknown lines of a rewritten event | Relayed | Dropped if the event had to be rebuilt |
| `type` is a list or object | Crashes | 502 |
| `NaN` or an unpaired surrogate in an event that must be rewritten | Crashes | 502 |
| A bad event in a chunk that also holds good ones | Drops the good ones | Hands them over |
| Counters and sequence numbers above 64 bits | Accepted | Usage is unverified, customer events are refused |
| Nesting beyond 512 levels, buffered UTF-16 or UTF-32 | Accepted | Refused |

## Dependencies

`bytes` and `memchr` are on the agreed list, the rest are crates of this workspace. Tests also use `base64`, `gw-golden` and `gw-http-client`, for its error masking.

## Tests

```sh
./run.sh test cargo test                   # everything
GOLDEN='azure/*'                           # narrows the recorded cases
RESPONSES_SEED=1 RESPONSES_CASES=60000     # random cases for tests/python.rs
./run.sh speed cargo run --release --example speed
./run.sh speed python3 tests/speed.py
```

`run.sh` doesn't pass variables on. Set them inside: `./run.sh test sh -c 'GOLDEN=... cargo test'`.
