#!/bin/sh
# Build the lab binary from a snapshot, test exactly that file, and only then give it its name.
set -e
cd "$(dirname "$0")"; mkdir -p dist; rm -f dist/candidate*
./run.sh ./snapshot.sh sh -c 'cargo build --release --features lab 2>&1 | tail -2 && strip -o /p/native/crates/gw-server/dist/candidate /target/release/forgebench-gateway && cp /snap/BUILD.txt /p/native/crates/gw-server/dist/candidate.txt'
./conform.sh dist/candidate --reference native --slow > dist/conform.log 2>&1 || true
tail -1 dist/conform.log
# Each on its own line: `set -e` doesn't stop at the first half of an `a && b`.
grep -q '"fail": 0,' dist/conform.log
grep -q '"crashes": \[\]' dist/conform.log
{ echo "gate-native $(shasum -a 256 dist/candidate | cut -d' ' -f1)"; echo "built $(date -u +%FT%TZ), linux arm64, release, fat LTO, feature lab"; cat dist/candidate.txt; } > dist/BUILD.txt
rm dist/candidate.txt; mv dist/candidate dist/gate-native; echo published; head -8 dist/BUILD.txt
