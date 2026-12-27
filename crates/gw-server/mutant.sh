#!/bin/sh
# In the snapshot only: put a known settlement fault into gw-attempts. The golden test has to fail.
python3 - <<'P'
p='/snap/crates/gw-attempts/src/proof.rs'; s=open(p).read()
old="if cx.sent() == Sent::No && error.sent == Sent::No {"
assert s.count(old)==1
open(p,'w').write(s.replace(old,"if error.kind == ErrorKind::Provider || cx.sent() == Sent::No && error.sent == Sent::No {"))
P
echo MUTANT; CARGO_TARGET_DIR=/target/mutant cargo test --test golden -- --nocapture 2>&1 | grep -E "agree|really|outcome.proof:|charged:|test result|^error"
