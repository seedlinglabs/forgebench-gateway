# Contributing

Open an issue before a large change. Small fixes can go straight to a pull request.

## Build and test

You need Rust 1.93, a C compiler and CMake.

```sh
cargo run -- demo
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --lib --bins -- -D clippy::unwrap_used -D clippy::expect_used -D clippy::panic
cargo test --workspace
cargo build --locked -p gw-server
python3 -m pip install -r tools/requirements-migrate.txt
python3 -m unittest tools.test_migrate_litellm -v
scripts/check-config-docs.sh
```

`gw-python` links Python's shared library. Without one, add `--exclude gw-python`.

More tests compare this gateway with the Python one: same answers, same rows, same keys in Valkey. They
are marked `ignore` and need Linux, Python 3.12, `valkey-server`, a C compiler and the Python gateway with its
packages. One of them is about time and runs alone. Two more need few open files or a silent resolver, see their comments:

```sh
export PYTHONPATH=/path/to/python-gateway
cargo test --workspace --features gw-batches/oracle -- --include-ignored --exact \
  --skip refusals --skip no_files_left --skip one_dead_name_leaves_threads_for_others \
  --skip a_dead_path_ends_the_wait_for_the_head --skip a_dead_path_ends_an_open_stream \
  --skip a_dead_resting_connection_is_never_used --skip a_client_that_is_gone_without_a_word_is_noticed \
  --skip the_money_stays_held_when_the_path_dies
cargo test -p gw-store-valkey-money --test interop -- --ignored --exact refusals
# As root, with iptables, in a container:
cargo test -p gw-http-client -p gw-http-server -p gw-server --test silence -- --ignored
```

`release/Dockerfile.tests` is an image with all of that. The whole gateway has two suites of its own: the black-box
suite in [tests/conform](tests/conform/README.md), and `crates/gw-server/system.sh` for faults and restarts.

Run them when you change money, access, stored data or a translator. CI runs them for every pull request.

## Recorded cases

`crates/gw-golden` holds requests, the provider's replies and what the gateway did with them. Every translator and
the whole server replay them: as recorded, in one piece, byte by byte and cut at random places. If a case fails,
the reply changed for a client. Its [README](crates/gw-golden/README.md) says how to read and record cases.

## Before a pull request

- One change at a time. Say what a client or operator will notice.
- Changes to money need a test that fails without them, and a word on what happens if the process dies halfway.
- New dependencies need a reason and a permissive licence. `cargo deny check` knows which.
- `unwrap`, `expect` and `panic!` are for tests. `unsafe` is for the two modules that have it.
- Use made-up keys and texts. Never add a real key, prompt or reply.
- A new setting goes into `docs/configuration.md`.
