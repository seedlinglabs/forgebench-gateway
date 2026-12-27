# Notes on INTERFACES.md section 4

Everything in the section exists with the given names and signatures. No type from `gw-types` is needed.

## Added

- Everything `gw-types` had in its own JSON module, with the same names, signatures and reasons. See the README for the re-export.
- `JsonText`: `root`, `members_at`, `elements_at`, `string_at`. Splicing `stream_options.include_usage` needs spans below the top level.
- `what`: the constants a `JsonError` can carry. The error holds no input text.
- `MAX_TEXT`: texts above 2 GiB are refused.

`JsonError::at` can differ from the old `gw-types` parser for broken numbers and escapes: here it is where the token starts. Also, a text with two faults may report the other one, because UTF-8 is checked last.

## Decisions to know about

- **Bad edits.** `Splice::replace` returns nothing, so it can't report an overlapping or out-of-range span. Such a splice yields no parts and length 0, never a half-edited body. Call `is_valid` before sending.
- **Client numbers.** Like `strict_json`, the client parser refuses floats that overflow a double and integers above 4,300 digits. PORT_MAP says integers have no size limit. Python's own limit applies before that.
- **`py_dumps` and infinity.** All styles act like `allow_nan=False`. Python's default would print `Infinity`, which isn't JSON. Only a provider number such as `1e999` can cause this.

## Where this differs from Python

| Text | Python | Here |
| --- | --- | --- |
| Deeper than 512 levels | Accepted | Refused (ruling 3.5) |
| Client text deeper than 254 levels with a valid `\ud83d\ude00` pair in it | Refused, because its surrogate check gives up at 255 levels | Accepted up to 512 |
| Provider `NaN`, `Infinity` | Accepted | Refused |
| Provider unpaired surrogate escape | Accepted | Refused with `what::SURROGATE`. A Rust `String` can't hold it |
| Provider body with a byte order mark, or in UTF-16 or UTF-32 | Accepted by `json.loads(bytes)` | Refused |

**For P05:** a stream that splits an emoji over two events can contain an unpaired surrogate. Decide there whether to relay such an event unread. The prototype refuses it too.
