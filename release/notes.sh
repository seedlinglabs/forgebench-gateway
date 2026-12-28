#!/bin/sh
# notes.sh: the component list, licence texts and advisories for the sources of out/BUILD.txt, into out/. PATCHES as for build.sh.
# ADVISORIES=DIR is a checkout of https://github.com/rustsec/advisory-db. Without it that step is left out. No network.
set -eu; cd "$(dirname "$0")"; OUT=${OUT:-$PWD/out}; N=$(cd .. && pwd); commit=$(sed -n 's/^commit //p' "$OUT/BUILD.txt"); stamp=$(sed -n 's/^stamp //p' "$OUT/BUILD.txt")
tmp=$(mktemp -d "$OUT/src.XXXX"); trap 'rm -rf "$tmp"' EXIT; git -C "$N" archive "$commit" crates ':(exclude)crates/gw-golden/corpus' | tar -xf - -C "$tmp"
[ -z "${PATCHES:-}" ] || for p in "$PATCHES"/*.patch; do patch -s -p1 -d "$tmp" < "$p"; done
docker --context "${DOCKER_CONTEXT_NAME:-colima-fb-pyfloor}" run --rm --init --name "nat-REL-notes-$$" --network none --cpus "${CPUS:-2}" -v "$tmp:/in:ro" -v "$OUT:/out" -v "$PWD:/r:ro" -v fb-cargo:/usr/local/cargo/registry -v "${TOOLS:-fb-target-REL-dev}:/target:ro" \
  $([ -n "${ADVISORIES:-}" ] && echo "-v $ADVISORIES:/db:ro") -e STAMP="$stamp" fb-rust sh -euc 'cp -r /in/crates /c; cd /c/gw-server
  for a in arm64:aarch64 x86_64:x86_64; do n=${a%%:*}; t=${a#*:}-unknown-linux-gnu; mkdir -p /tmp/$n
    cargo metadata --locked --offline --format-version 1 --filter-platform $t > /tmp/$n/meta.json; cargo tree --locked --offline --target $t -e normal,build --prefix none > /tmp/$n/tree.txt
    python3 -I /r/supply.py /tmp/$n/meta.json /tmp/$n/tree.txt /tmp/$n/out "$STAMP" > /tmp/$n/log; cp /tmp/$n/out/sbom.cdx.json /out/sbom-$n.cdx.json; cp /tmp/$n/out/licences.txt /out/licences-$n.txt; done
  cat /tmp/arm64/log; cmp /tmp/arm64/out/licences.txt /tmp/x86_64/out/licences.txt; cp /tmp/arm64/out/THIRD_PARTY_NOTICES.txt /out/
  [ ! -d /db ] || /target/tools/bin/cargo-audit audit --no-fetch --db /db --file Cargo.lock 2>&1 | tee /out/advisories.txt'
