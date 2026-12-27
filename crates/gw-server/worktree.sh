#!/bin/bash
# Like snapshot.sh, but every crate comes from the working tree. For surveys, never for a binary.
rm -rf /snap; mkdir -p /snap/crates; cd /p/native/crates; for c in gw-*; do mkdir /snap/crates/$c; tar -C $c --exclude=./corpus --exclude=./dist --exclude=./out -cf - . | tar -xf - -C /snap/crates/$c; done
ln -s /p/native/crates/gw-golden/corpus /snap/crates/gw-golden/corpus
find /snap/crates -name '*.rs' -exec touch {} +; cd /snap/crates/gw-server; exec "$@"
