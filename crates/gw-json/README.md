# gw-json

Strict JSON for the gateway: one checking pass, spans to splice, ordered values, and the text Python's `json.dumps` would write.

```rust
let text = JsonText::client(body)?;               // strict, no tree is built
let model = text.member("model").ok_or(...)?;     // span of the value
let mut out = Splice::new(text.bytes().clone());
out.replace(model, Bytes::from_static(b"\"gpt-x\""));
```

## How it works

- `masks.rs` turns 64 bytes into bit masks (NEON on arm64, SSE2 on x86-64). It holds the only `unsafe` code. Each load reads from a `&[u8; 64]`.
- `scan.rs` checks the text without recursion. A block is classified once, however many strings it holds. Escapes are found with bit arithmetic, keys are compared by seeded hashes, and UTF-8 is checked from the first block that isn't ASCII.
- `value.rs`, `number.rs` and `dumps.rs` build and print values. Numbers keep their source text.

## Using it from gw-types

This crate depends on no other `gw-*` crate. `gw-types` can drop `src/json.rs` and `src/pydumps.rs`. It needs `gw-json = { path = "../gw-json" }` and these lines in `lib.rs`, in place of `mod json`, `mod pydumps` and their two `pub use` lines:

```rust
pub use gw_json::{
    Body, JsonError, JsonText, MAX_JSON_DEPTH, Number, PyStyle, Splice, Value, py_dumps,
};
```

## Python's float text

Call `py_dumps(&value, PyStyle::...)` for a value and `Number::from_f64(x)` for one float. Both print `repr(x)` exactly. That includes ties between two equally short texts, which the standard library gets wrong: `2**-25` must end in `312e-08`, not `313e-08`. Crates with their own copy of this rule, such as `gw-store-valkey-limits` (`src/pyjson.rs`), can switch to `py_dumps`.

## Dependencies

| Crate | Why |
| --- | --- |
| `bytes` | The interface's buffer type |
| `memchr` | Finds escapes while decoding |
| `simdutf8` | Fast UTF-8 check |
| `ryu` | Shortest float digits. The standard library rounds ties differently from Python |

`serde_json` is used by tests only.

## Tests

```sh
cargo test                                     # unit, targeted, prototype and gw-types tests
PYTHONPATH=/p/src cargo test -- --ignored      # against Python: a million floats, 220,000 texts
cargo build --release --examples
python3 tests/oracle.py /target/release/examples/oracle SEED COUNT
python3 tests/oracle.py /target/release/examples/oracle floats
/target/release/examples/speed FILE...
```

The SSE2 source has never been compiled for x86-64. A unit test runs it against plain copies of its intrinsics. Run the suite on x86-64 before relying on it.
