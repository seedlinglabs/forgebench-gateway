# Corrections to INTERFACES.md

Every place where `gw-types` differs from the document. Names in the document still exist unless a row says "moved". Written by the owner of `gw-types`.

## What other crates must know

| Section | Document | Here | Why |
| --- | --- | --- | --- |
| 2, 4 | JSON types belong to `gw-json` | `JsonText`, `Value`, `Number`, `Splice`, `Body`, `JsonError`, `PyStyle` and `py_dumps` are in `gw-types`, working | `ApiRequest`, `Outbound` and `Fallback` contain them, and `gw-types` can't depend on a crate to its right. **Decision for the coordinator, below** |
| 4 | Nothing said about wrong spans in `Splice` | After a wrong or overlapping span the splice is empty and `is_valid()` is false. Check it before sending | It must neither panic nor send a damaged body. Same rule as in `gw-json` |
| 8 | `Reservation` is private, nothing can create one | `Reservation::new(Box<dyn Settlement>)`. The admission crate implements the new trait `Settlement` (`finish`, `lost`) | Stores live in other crates. `finish` runs on its own tokio task, so cancelling the caller doesn't stop it. A drop calls `lost` once |
| 6 | `Registry` has only `get` | Also `new`, `insert`, `pairs` | It has to be filled |
| 7 | `Evidence` is read-only | `count_send`, `observe(provider, id)` | The client fills it through `&AttemptCx`. The caller validates the ID first |
| 7 | `AttemptCx.sent` is a bare atomic | Also `mark_sent()` and `sent() -> Sent`. Call `mark_sent` before the first write of **every** send | It also counts sends for the evidence |
| 9 | `Config`, `load`, `Route`, `AccessPolicy`, `Pool`, `Lease` are listed | **Moved** to the policy crates | Rust allows inherent methods only in the crate that defines the type, and most of their fields were never specified. `ConfigError`, `Clock`, `PoolRefusal`, `Charge` and `Price` are here |
| 10 | `ErrorKind` has nine values | A tenth, `Unsupported`, for refusals by a translator | Python shows only `{"error":{"message"}}` for these, not the full object with `detail` |

`GatewayError` is about 200 bytes, so clippy's `result_large_err` fires in every crate that returns it. Copy `clippy.toml` from here.

## Corrections to the error table in section 10

`render` follows the Python code (`standalone_http.py:148-172`, `standalone_response.py:174-198`, `errors.py:standalone_error`), which differs from the table:

- Local refusals on Anthropic paths carry `detail` too.
- Limits show their `code` to Anthropic clients too.
- Provider errors on native Messages have **no** outer `"type":"error"`. Neither do transport errors and rejected replies.
- Limits with status 403 and unavailable stores use the limit shape, without `detail`. The key store's 503 uses the refusal shape: build it as `GatewayError::local(ErrorKind::Auth, 503, ..)`.
- Google clients see the text of local refusals only. Everything else reads "Gateway request failed".

Not covered by `render`: Chat behind Messages (`messages_via_chat`). Python replaces provider messages with "Upstream request failed" there. The bridge package must do that. The same goes for a reply that could not be converted.

`provider_type` holds only the provider's `type`. The provider's `code` goes into `code`.

## `Translator::secrets` and `Translator::withhold`

Both have safe defaults, so no translator has to change. The pipeline (P13, P14) must call them:

1. Before the send: `cx.secrets = translator.secrets(target)`. It holds all keys, those of replicas included, and the private names that Python hides for this family and operation.
2. After each failed send, before anything logs, stores, shows or retries the error: `let error = translator.withhold(error, &sent)`, where `sent` is the body that was sent.

| Adapter | `secrets` | `withhold` |
| --- | --- | --- |
| Azure Responses | Key, `RESOURCE.openai.azure.com`, resource, deployment | Default |
| Customer servers for Responses and Messages | Key, host, model | Default |
| OpenAI Responses, compaction included | Key | Drops the message if the request held encrypted reasoning |
| All others, also Azure Chat, Foundry and `openai_compatible` Chat | Keys, as in Python | Default |

`Prepared` has no field for this: it would break every crate that builds or takes apart a `Prepared`, and the names depend only on the target. `gw-attempts/src/shims.rs` can go once it calls these methods.

## Smaller additions

- `client` JSON refuses floats beyond the range of a double (`1e999`), as Python does.
- `GatewayError` constructors: `request`, `unsupported`, `auth`, `permission`, `not_found`, `limit`, `unavailable`, `provider`, `transport`, `reply_rejected`, `local`. Only local ones start as `Unsent`.
- `Proof::default()` is `Unknown`.
- Checked arithmetic on `Units`. `TokenUsage::total`.
- `Secret::matches` and `==` take constant time for equal lengths.
- Accessors on `Value`, `Number`, `JsonText` (`members`, `member_value`), `Body` and `ReplyHead`.
- `mask` hides credentials in provider text. All crates use this one. It hides more than Python, never less.
- `SystemClock`, `Operation::ALL`, `HttpRequest::header_values`.
- `Debug` never prints bodies, field values, header values of client requests, or credential digests.
- `SlotTicket` and `Claim` are `#[must_use]` and not `Clone`.
- Named lifetimes became elided ones where only one input is borrowed. Implementations written either way compile.

- `PyStyle::CanonicalSortedUnicode`, which `gw-json` found is needed for stored function digests.

## Decision for the coordinator: one JSON parser

`gw-types` holds a simple, safe parser so that nobody has to wait. `gw-json` has the fast one, does not depend on `gw-types`, and defines types with the same names. The binary must end up with one set. Until then `gw_types::JsonText` and `gw_json::JsonText` are different types, so **crates should use the ones from `gw-types`**.

Recommended: `gw-json` becomes the leftmost crate. Then `src/json.rs` and `src/pydumps.rs` here become `pub use gw_json::{...}`, and callers change nothing. Before that, `gw-json` needs:

- `Number::new` (its `parse` under a second name) and `Display`.
- `Value`: `set`, `remove`, `is_null`, `as_bool`, `as_number`, `as_u64`, `as_array`, `as_object`, and `From` for `bool`, `String`, `Number` and `Vec<Value>`.
- `JsonText`: `members`, `member_value`. `Body`: `to_bytes`.
- `MAX_JSON_DEPTH` (its `MAX_DEPTH`).
- `Debug` for `JsonText`, `Splice` and `Body` without the content. The derived ones print prompts.

`gw-json` also has `root`, `members_at`, `elements_at` and `string_at`, which are not here.

After the switch, `tests/python.rs` here must still pass. It caught one trap worth knowing: for a double halfway between two shortest texts, such as `1832919029306661.25`, Rust prints `...61.3` and Python `...61.2`. Both crates handle it now.
