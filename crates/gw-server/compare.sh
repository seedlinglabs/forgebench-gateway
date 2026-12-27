#!/bin/bash
# In the snapshot: the whole corpus with and without the fault of mutant.sh. Prints what only the fault breaks.
export P14_SPLITS=0
cargo test --test golden -- --nocapture > /tmp/base.txt 2>&1
sed -i 's/2>&1 | grep -E .*/> \/tmp\/mut.txt 2>\&1/' mutant.sh; ./mutant.sh
names() { grep ^FAILED "$1" | tr ' ' '\n' | grep '/.*/' | sort; }
grep -E "^error|agree|really|left|wording" /tmp/base.txt; echo "--- with the fault"; grep -E "^error|agree|really" /tmp/mut.txt
echo "--- broken only by the fault"; comm -13 <(names /tmp/base.txt) <(names /tmp/mut.txt) | head -40
echo "--- pairs that differ"; grep ^FAILED /tmp/base.txt | cut -d' ' -f1-3
cp /tmp/base.txt /p/native/crates/gw-server/dist/golden-base.txt; rm -rf /target/mutant
