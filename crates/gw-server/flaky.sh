#!/bin/bash
for i in 1 2 3 4 5 6 7 8; do CARGO_TARGET_DIR=/target/all cargo test --test sqlite_replay abandoned 2>&1 | grep -E "^test result|^error" | cut -c1-30; done | sort | uniq -c
