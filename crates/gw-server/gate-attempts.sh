#!/bin/sh
# In the snapshot: P13's own tests have to pass, and have to fail with the fault of mutant.sh.
cd /snap/crates/gw-attempts
run() { cargo test --no-fail-fast 2>&1 | grep -E "^error(\[|:)|^test .*FAILED|^test result|-->" | sort | uniq -c | head -40; }
echo "--- P13 tests"; run
sed -i '/^echo MUTANT/,$d' ../gw-server/mutant.sh; ../gw-server/mutant.sh; echo "--- P13 tests with the fault"; CARGO_TARGET_DIR=/target/mutant run; rm -rf /target/mutant
