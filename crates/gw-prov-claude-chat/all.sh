#!/bin/sh
# Every check: lints, tests, golden cases and COUNT generated calls from SEED.
./run.sh all sh -c "cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test --test golden -- --nocapture && cargo test && cargo build --release --examples && python3 tools/differential.py /target/release/examples/driver ${1:-20000} ${2:-1}"
