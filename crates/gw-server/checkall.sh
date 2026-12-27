#!/bin/sh
# Compile every crate of the working tree with all its targets.
for c in /p/native/crates/gw-*; do [ -f "$c/Cargo.toml" ] || continue; cd "$c"
  out=$(CARGO_TARGET_DIR=/target/all cargo check --all-targets --locked 2>&1) || out=$(CARGO_TARGET_DIR=/target/all cargo check --all-targets 2>&1)
  if [ $? = 0 ]; then echo "ok   $(basename $c)"; else echo "FAIL $(basename $c)"; echo "$out" | grep -E "^error" -A6 | head -${LINES_:-24}; fi; done
