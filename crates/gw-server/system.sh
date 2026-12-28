#!/bin/bash
# The gates for money and access under failure (RELEASE_GATES.md: 3, 4 and parts of 9 and 10), one command for one build. See README.md.
#   system.sh all [COMMIT]     build COMMIT (default HEAD), then every part. JOBS=2 runs two at a time. Logs and a summary go to OUT.
#   system.sh run            the parts again, without a build.   system.sh build [COMMIT]   only the release binary. PATCHES=DIR applies DIR/*.patch first.   system.sh parts   lists the parts.
#   system.sh PART [ARGS]      one part, on the last build, or on BINARY=/p/... (a path below pyfloor). `soak 86400` with SYSTEM_DIR=/target runs for a day.
# CPUS=3 for each part, no network. Changed code is only ever built from a private copy inside the volume.
set -euo pipefail; tmp=
P=~/Library/Caches/ForgeBench/pyfloor; VOLUME=${TARGET:-fb-target-gates}
export OUT=${OUT:-$P/native-review/system/gates}; here=$(cd "$(dirname "$0")" && pwd)
PARTS="cargo guards broken faults-1 faults-2 faults-3 faults-4 faults-5 faults-6 bridge valkey outage tls rolling switch soak"
run() { # NAME COMMAND...
  local name=$1; shift
  docker --context colima-fb-pyfloor run --rm --init --name "nat-gates-$name-$$" --network none --cpus "${CPUS:-3}" --memory 6g --shm-size 2g --tmpfs /small:size=12m \
    $(for n in api.openai.com api.anthropic.com gateway.test valkey.test; do echo --add-host $n:127.0.0.1; done) --ulimit nofile=65535:65535 -v "$P":/p:ro -v "$VOLUME":/target -v fb-cargo:/usr/local/cargo/registry \
    -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_BUILD_JOBS=3 -e CARGO_NET_OFFLINE=true -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 -e PYTHONDONTWRITEBYTECODE=1 \
    -e PYTHONPATH=/p/native/crates/gw-batches/tests/py/shim:/p/wt-rc5 -e BINARY="${BINARY:-/target/gates/gw}" -e SOURCE=/target/gates/crates -e SYSTEM_DIR="${SYSTEM_DIR:-/dev/shm}" ${OLD:+-e OLD="$OLD"} -w /p/native/crates/gw-server fb-rust "$@"
}
build() {
  local commit; commit=$(git -C "$here" rev-parse "${1:-HEAD}^{commit}"); tmp=$(mktemp -d "$P/native-review/system/src.XXXX"); trap 'rm -rf "$tmp"' EXIT
  git -C "$here/../.." archive "$commit" crates | tar -xf - -C "$tmp"
  # Tests of this package that aren't committed yet still count. Others' unfinished work doesn't.
  for f in $(cd "$here/.." && git ls-files -mo --exclude-standard gw-server/tests gw-batches/tests gw-attempts/tests/admission.rs); do mkdir -p "$(dirname "$tmp/crates/$f")"; cp "$here/../$f" "$tmp/crates/$f"; done
  local names=; for p in ${PATCHES:+"$PATCHES"/*.patch}; do patch -s -p1 -d "$tmp" < "$p"; names="$names $(basename "$p")"; done; find "$tmp" -name '*.orig' -delete
  run build sh -ec "mkdir -p /target/gates; rm -rf /target/gates/crates; cp -r /p/native-review/system/$(basename "$tmp")/crates /target/gates/crates; ln -sfn /p/wt-rc5 /target/wt-rc5
    find /target/gates/crates -name '*.rs' -exec touch {} +; cd /target/gates/crates/gw-server; cargo build --release 2>&1 | grep -E '^(error|warning: unused)|Finished' -A6; cp /target/release/forgebench-gateway /target/gates/gw
    { echo commit $commit; echo patches:$names; sha256sum /target/gates/gw; rustc --version; } | tee /target/gates/BUILD"
}
part() {
  local what=$1; shift
  case $what in
    cargo) run cargo sh -c 'cat /target/gates/BUILD; cd $SOURCE/gw-server; bad=0
        cargo test --no-fail-fast --lib --test access --test memory --test whole > /tmp/o 2>&1 || bad=1; grep -E "^test |^error|panicked|^  (python|native) |^(chat|messages)/" /tmp/o; cd ../gw-batches; cargo test > /tmp/o 2>&1 || bad=1; grep -E "^test |^error|panicked|^  (python|native) |^(chat|messages)/" /tmp/o; cd ../gw-attempts; cargo test --no-fail-fast > /tmp/o 2>&1 || bad=1; grep -E "^test |^error|panicked|^  (python|native) |^(chat|messages)/" /tmp/o; exit $bad';;
    guards) run guards python3 /target/gates/crates/gw-server/tests/py/review.py guards teams bridge smuggle revoke stop hup "$@";;
    broken) run broken python3 /target/gates/crates/gw-server/tests/py/review.py disk leak fuzz hold hold_default "$@";;
    faults-*) run "$what" python3 /target/gates/crates/gw-server/tests/py/faults.py "${what#faults-}";;
    faults) run faults python3 /target/gates/crates/gw-server/tests/py/faults.py all "$@";;
    bridge|valkey|outage|tls|rolling|switch|soak) run "$what" sh -c 'cat /target/gates/BUILD; sha256sum $BINARY; exec python3 /target/gates/crates/gw-server/tests/py/system.py "$@"' x "$what" "$@";;
    *) echo "No such part: $what. $PARTS"; return 2;;
  esac
}
case ${1:-} in
  build) build "${2:-}";;
  parts) printf '%s\n' $PARTS;;
  all) build "${2:-}"; exec "$here/system.sh" run;;
  run) mkdir -p "$OUT"; run build cat /target/gates/BUILD | tee "$OUT/summary.txt"
    printf '%s\n' $PARTS | xargs -P "${JOBS:-1}" -n 1 sh -c 'o=$OUT/$1.log; s=$(date +%s); if "$0" "$1" > "$o" 2>&1; then r=pass; else r=FAIL; fi; echo "$r $1 $(($(date +%s)-s))s"' "$here/system.sh" | tee -a "$OUT/summary.txt"
    ! grep -q '^FAIL' "$OUT/summary.txt";;
  '') sed -n '2,7p' "$0";;
  *) part "$@";;
esac
