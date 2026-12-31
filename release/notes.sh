#!/bin/sh
# notes.sh: the component list, licence texts and advisories for the sources of out/BUILD.txt, into out/.
# It needs cargo and python3, which the official Rust image has. IMAGE=NAME picks another.
# ADVISORIES=DIR is a checkout of https://github.com/rustsec/advisory-db. It needs cargo-audit in the image. Without either that step is left out. No network.
set -eu; cd "$(dirname "$0")"; OUT=${OUT:-$PWD/out}; N=$(cd .. && pwd); commit=$(sed -n 's/^commit //p' "$OUT/BUILD.txt"); stamp=$(sed -n 's/^stamp //p' "$OUT/BUILD.txt")
tmp=$(mktemp -d "$OUT/src.XXXX"); trap 'rm -rf "$tmp"' EXIT; git -C "$N" archive "$commit" Cargo.toml Cargo.lock crates ':(exclude)crates/gw-golden/corpus' | tar -xf - -C "$tmp"
${DOCKER:-docker} run --rm --init --name "gateway-notes-$$" --network none --cpus "${CPUS:-2}" -v "$tmp:/in:ro" -v "$OUT:/out" -v "$PWD:/r:ro" -v "${CARGO_VOLUME:-forgebench-gateway-cargo}":/usr/local/cargo/registry \
  $([ -n "${ADVISORIES:-}" ] && echo "-v $ADVISORIES:/db:ro") -e STAMP="$stamp" "${IMAGE:-docker.io/library/rust:1.93.1-bookworm@sha256:7c4ae649a84014c467d79319bbf17ce2632ae8b8be123ac2fb2ea5be46823f31}" sh -euc 'cp -r /in /c; cd /c/crates/gw-server
  for a in arm64:aarch64 x86_64:x86_64; do n=${a%%:*}; t=${a#*:}-unknown-linux-gnu; mkdir -p /tmp/$n
    cargo metadata --locked --offline --format-version 1 --filter-platform $t > /tmp/$n/meta.json; cargo tree --locked --offline --target $t -e normal,build --prefix none > /tmp/$n/tree.txt
    python3 -I /r/supply.py /tmp/$n/meta.json /tmp/$n/tree.txt /tmp/$n/out "$STAMP" > /tmp/$n/log; cp /tmp/$n/out/sbom.cdx.json /out/sbom-$n.cdx.json; cp /tmp/$n/out/licences.txt /out/licences-$n.txt; done
  cat /tmp/arm64/log; cmp /tmp/arm64/out/licences.txt /tmp/x86_64/out/licences.txt; cp /tmp/arm64/out/THIRD_PARTY_NOTICES.txt /out/
  [ ! -d /db ] || ! command -v cargo-audit > /dev/null || cargo-audit audit --no-fetch --db /db --file /c/Cargo.lock 2>&1 | tee /out/advisories.txt'
