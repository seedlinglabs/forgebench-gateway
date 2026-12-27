# gw-types

Types and traits that every crate of the native gateway shares. [CHANGES.md](CHANGES.md) lists where it differs from `INTERFACES.md`.

## Dependencies

| Crate | Reason |
| --- | --- |
| `bytes` | Bodies are shared without copies |
| `simdutf8` | Fast UTF-8 check of whole bodies |
| `tokio` (`rt`, `time`) | `AttemptCx::deadline`, and `Reservation::finish`, which must survive a cancelled caller |
| `serde_json` (tests only) | Reads the Python side's answers |

## Tests

`cargo test` runs the unit tests. The comparison with Python needs the `fb-rust` image:

```sh
PYTHONPATH=/p/src cargo test --release --test python -- --ignored --nocapture
```

## ci/

`ci/join.sh` copies all crates into one workspace and runs format, clippy, tests, docs, `cargo deny` and an address sanitizer run. The header of the script lists its options. It doesn't change the crates.
