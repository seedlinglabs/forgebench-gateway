#!/bin/bash
# On a copy of the working tree: the tests of the crates this change touches, then the new test
# without the override it protects.
rm -rf /snap; mkdir -p /snap/crates; cd /p/native/crates; for c in gw-*; do mkdir /snap/crates/$c; tar -C $c --exclude=./corpus --exclude=./dist --exclude=./out -cf - . | tar -xf - -C /snap/crates/$c; done
ln -s /p/native/crates/gw-golden/corpus /snap/crates/gw-golden/corpus
find /snap/crates -name '*.rs' -exec touch {} +
for c in $1; do cd /snap/crates/$c; echo "== $c"; CARGO_TARGET_DIR=/target/all timeout 500 cargo test 2>&1 | grep -E "^error|^test .*FAILED|^test result|panicked"; done
[ -n "$2" ] || exit 0
cd /snap/crates/gw-store-sqlite; python3 - <<'P'
p='src/budget.rs'; s=open(p).read(); a=s.index("    /// Here `Unavailable` can also mean"); b=s.index("    fn note_request",a); open(p,'w').write(s[:a]+s[b:].replace("",""))
P
echo "== without the override"; CARGO_TARGET_DIR=/target/all cargo test --test review a_changed 2>&1 | grep -E "^error|^test |Retry"
