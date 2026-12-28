#!/bin/bash
# Build the release binaries for linux arm64 and x86_64 from a clean export of one commit. Nothing is published.
#   build.sh [COMMIT]            default HEAD. Uncommitted changes are never used.
# PATCHES=DIR   first apply DIR/*.patch in name order. The hashes go into BUILD.txt.
# OUT=DIR       default out/. ARCHS="arm64 x86_64". LAB=1 also builds the lab twin for the conformance suite.
# TARGET=VOLUME another build cache. An empty one gives the same bytes. The path in the container is always /build: Cargo hashes the
# absolute paths of our crates into symbol names, so another path gives another, equally good binary.
set -euo pipefail; cd "$(dirname "$0")"; HERE=$PWD; N=$(cd .. && pwd)
D="docker --context ${DOCKER_CONTEXT_NAME:-colima-fb-pyfloor}"; IMAGE=fb-release-build
OUT=${OUT:-$HERE/out}; ARCHS=${ARCHS:-arm64 x86_64}; TARGET=${TARGET:-fb-target-REL}; SRC=/build
commit=$(git -C "$N" rev-parse "${1:-HEAD}^{commit}"); mkdir -p "$OUT"; tmp=$(mktemp -d "$OUT/src.XXXX"); trap 'rm -rf "$tmp"' EXIT
git -C "$N" archive "$commit" crates ':(exclude)crates/gw-golden/corpus' | tar -xf - -C "$tmp"
stamp=${commit:0:12}; list=
if [ -n "${PATCHES:-}" ]; then
  for p in "$PATCHES"/*.patch; do patch -s -p1 -d "$tmp" < "$p"; list+="patch $(shasum -a 256 "$p" | cut -d' ' -f1)  $(basename "$p")"$'\n'; done
  stamp+="+$(printf %s "$list" | shasum -a 256 | cut -c1-8)"
fi
$D build -q -t $IMAGE - < Dockerfile.build >/dev/null
run() { net=$1; shift; $D run --rm --init --name "nat-REL-build-$$" --network "$net" --cpus "${CPUS:-2}" --memory 6g -v "$tmp:/in:ro" -v "$OUT:/out" -v "$TARGET:/target" -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_BUILD_JOBS=2 -e SRC="$SRC" -e ARCHS="$ARCHS" -e LAB="${LAB:-}" -e FORGEBENCH_BUILD="$stamp" \
  -e SOURCE_DATE_EPOCH="$(git -C "$N" show -s --format=%ct "$commit")" $IMAGE sh -euc "$1"; }
# The only step with a network: crates at the versions and hashes of Cargo.lock.
run bridge 'cargo fetch -q --locked --manifest-path /in/crates/gw-server/Cargo.toml'
run none '
  mkdir -p "$SRC"; cp -r /in/crates "$SRC/"; find "$SRC" -name "*.rs" -exec touch {} +; cd "$SRC/crates/gw-server"
  map="$SRC=/forgebench /usr/local/cargo/registry/src=/crates /target=/target"; flags=; c=
  for m in $map; do flags="$flags --remap-path-prefix=$m"; c="$c -ffile-prefix-map=$m"; done
  export CFLAGS="$c"
  for a in $ARCHS; do
    case $a in arm64) t=aarch64-unknown-linux-gnu; s=aarch64-linux-gnu-strip;; x86_64) t=x86_64-unknown-linux-gnu; s=x86_64-linux-gnu-strip;; *) exit 2;; esac
    export RUSTFLAGS="$flags --cfg forgebench_release"
    cargo build -q --release --locked --offline --target $t
    $s -o /out/forgebench-gateway-linux-$a /target/$t/release/forgebench-gateway
    if [ -n "$LAB" ]; then
      RUSTFLAGS="$flags" cargo build -q --release --locked --offline --target $t --features lab --target-dir /target/lab
      $s -o /out/lab-linux-$a /target/lab/$t/release/forgebench-gateway
    fi
  done'
( cd "$OUT"; { echo "commit $commit"; printf %s "$list"; echo "stamp $stamp"; echo "image $(grep ^FROM "$HERE/Dockerfile.build" | cut -d' ' -f2)"; echo "Dockerfile.build $(shasum -a 256 "$HERE/Dockerfile.build" | cut -d' ' -f1)"; echo "rustc 1.93.1, release profile, fat LTO, one codegen unit, no optional feature"; } > BUILD.txt
  shasum -a 256 forgebench-gateway-linux-* > SHA256SUMS; cat BUILD.txt SHA256SUMS; ls -l forgebench-gateway-linux-* )
