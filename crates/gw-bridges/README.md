# gw-bridges

Serves Anthropic Messages and Google `v1beta` clients from any Chat provider. No network code.

## Where each part goes in the pipeline

| Step (INTERFACES.md section 11) | Messages client | Google client |
| --- | --- | --- |
| 2. Authenticate | | `google::route`, `google::credential` |
| 7 and 9. Convert the request | `messages_to_chat` | `google::google_to_chat`, `google::supported` |
| 18. After the Chat translator prepared it | `require_preserved` | |
| 23. Convert the reply | `Client::Messages(offered).converter(alias)` | `Client::Google.converter(alias)` |
| Any error | `messages_error` | `gw_types::render` with `Dialect::Google` |
| Local answers | | `google::list_models`, `get_model`, `count_tokens`, `count_reply` |

`Convert::feed` takes Chat events after the usage observer, the reply contract and the tool check, with the usage-only event still in them. When it fails:

1. Write what `out` holds.
2. On `Broken::ReadTail`, read a little more for the observer (`gw_wire::sse::TailBudget`). On `Broken::Now`, don't.
3. Write `failure`.

Settle before writing what `Convert::finish` returns. `BridgedReader` does the conversion in one object for callers that need no step in between.

Tool allowlists: a stream's calls are checked while they are converted, so give `offered` to `Client::Messages`. The caller checks a complete reply before converting it. The bridge repeats only the check of the names.

## Differences from Python

All of them refuse something that Python lets through.

| Input | Python | Here |
| --- | --- | --- |
| Repeated keys in a Google request | The last one wins | 400 (ruling 3.3) |
| A list or an object as a function call's ID | Its `repr` becomes the ID | 400, or 502 in a reply |
| `NaN`, `Infinity` or a lone surrogate in tool arguments for a Google stream | Sends text that isn't JSON, or half a character | The stream ends with an error |
| Counters or call indexes from 2^128 | Accepted | 502 |
| Values nested deeper than 512 levels | Accepted | Refused (ruling 3.5) |

Kept on purpose: a Google stream ignores tool calls that arrive after the finish reason, and tool arguments that aren't JSON become `{}`.

## Dependencies

`rand` invents IDs for Google calls that have none. `memchr` finds string ends. Both are on the agreed list.

## Tests

```sh
./run.sh cargo test                               # everything, 2,000 new cases of each kind
P22_SEED=7 P22_CASES=6000 ./run.sh cargo test --test python -- --nocapture
P22_SPLIT_STEP=1 ./run.sh cargo test --release --test blood   # every split, 7 minutes
./run.sh sh -c 'cargo run --release --example speed; python3 tests/speed.py'
```

- `python.rs`: random and damaged input against the Python functions. `oracle.py` makes the cases.
- `golden.rs`: the recorded cases, through the native Chat translators.
- `blood.rs`: the fixtures of the Blood port, through the native OpenAI translator.
- `bridge.rs`: limits, tool checks and proofs.

The last three need other crates of the workspace to compile.
