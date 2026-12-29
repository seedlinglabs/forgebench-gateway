#!/bin/bash
# Money and access when things break: real processes, one command for one build. See README.md.
#   system.sh all [COMMIT]     build COMMIT (default HEAD), then every part. JOBS=2 runs two at a time. Logs and a summary go to OUT.
#   system.sh run              the parts again, without a build.   system.sh build [COMMIT]   only the release binary.   system.sh parts   lists the parts.
#   system.sh PART [ARGS]      one part, on the last build, or on BINARY=/target/... `soak 86400` with SYSTEM_DIR=/target runs for a day.
# PYTHON_GATEWAY=DIR is a checkout of the Python gateway. IMAGE comes from release/Dockerfile.tests. DOCKER="docker --context NAME" picks another Docker.
# CPUS=3 for each part, no network except to fetch crates. Changed code is only ever built from a private copy inside the volume.
set -euo pipefail
DOCKER=${DOCKER:-docker}; IMAGE=${IMAGE:-forgebench-gateway-tests}; VOLUME=${TARGET:-forgebench-gateway-system}; CARGO=${CARGO_VOLUME:-forgebench-gateway-cargo}
here=$(cd "$(dirname "$0")" && pwd); root=$(cd "$here/../.." && pwd); export OUT=${OUT:-$root/target/system}
PARTS="cargo guards broken faults-1 faults-2 faults-3 faults-4 faults-5 faults-6 bridge valkey outage tls rolling switch soak"
run() { # NAME COMMAND...
  local name=$1; shift
  : "${PYTHON_GATEWAY:?is the checkout of the Python gateway}"
  $DOCKER run --rm -i --init --name "gateway-system-$name-$$" --network "${NET:-none}" --cpus "${CPUS:-3}" --memory 6g --shm-size 2g --tmpfs /small:size=12m \
    $(for n in api.openai.com api.anthropic.com gateway.test valkey.test; do echo --add-host $n:127.0.0.1; done) --ulimit nofile=65535:65535 -v "$PYTHON_GATEWAY":/python:ro -v "$VOLUME":/target -v "$CARGO":/usr/local/cargo/registry \
    -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_BUILD_JOBS="${CPUS:-3}" -e CARGO_NET_OFFLINE="$([ -n "${NET:-}" ] && echo false || echo true)" -e CARGO_PROFILE_DEV_DEBUG=0 -e PYTHONDONTWRITEBYTECODE=1 \
    -e PYTHONPATH=/target/system/src/crates/gw-batches/tests/py/shim:/python -e BINARY="${BINARY:-/target/system/gateway}" -e SOURCE=/target/system/src -e SYSTEM_DIR="${SYSTEM_DIR:-/dev/shm}" ${OLD:+-e OLD="$OLD"} -w /target "$IMAGE" "$@"
}
build() {
  local commit; commit=$(git -C "$root" rev-parse "${1:-HEAD}^{commit}")
  git -C "$root" archive "$commit" Cargo.toml Cargo.lock crates | run unpack sh -c 'rm -rf /target/system/src; mkdir -p /target/system/src; tar -xf - -C /target/system/src; find /target/system/src -name "*.rs" -exec touch {} +'
  [ -n "${OFFLINE:-}" ] || NET=bridge run fetch cargo fetch -q --locked --manifest-path /target/system/src/Cargo.toml < /dev/null
  run build sh -ec "cd /target/system/src; cargo build --release --locked -p gw-server 2>&1 | grep -E '^(error|warning: unused)|Finished' -A6; cp /target/release/forgebench-gateway /target/system/gateway
    { echo commit $commit; sha256sum /target/system/gateway; rustc --version; } | tee /target/system/BUILD" < /dev/null
}
part() {
  local what=$1; shift; local py=/target/system/src/crates/gw-server/tests/py
  case $what in
    cargo) run cargo sh -c 'cat /target/system/BUILD; cd $SOURCE; bad=0
        cargo test --no-fail-fast -p gw-server --lib --test access --test memory --test whole -- --include-ignored > /tmp/o 2>&1 || bad=1
        cargo test --no-fail-fast -p gw-batches -p gw-attempts -- --include-ignored >> /tmp/o 2>&1 || bad=1; grep -E "^test |^error|panicked|^  (python|native) |^(chat|messages)/" /tmp/o; exit $bad';;
    guards) run guards python3 $py/guards.py guards teams bridge smuggle revoke stop hup "$@";;
    broken) run broken python3 $py/guards.py disk leak fuzz hold hold_default "$@";;
    faults-*) run "$what" python3 $py/faults.py "${what#faults-}";;
    faults) run faults python3 $py/faults.py all "$@";;
    bridge|valkey|outage|tls|rolling|switch|soak) run "$what" sh -c 'cat /target/system/BUILD; sha256sum $BINARY; exec python3 $SOURCE/crates/gw-server/tests/py/system.py "$@"' x "$what" "$@";;
    *) echo "No such part: $what. $PARTS"; return 2;;
  esac
}
case ${1:-} in
  build) build "${2:-}";;
  parts) printf '%s\n' $PARTS;;
  all) build "${2:-}"; exec "$here/system.sh" run;;
  run) mkdir -p "$OUT"; run build cat /target/system/BUILD < /dev/null | tee "$OUT/summary.txt"
    printf '%s\n' $PARTS | xargs -P "${JOBS:-1}" -n 1 sh -c 'o=$OUT/$1.log; s=$(date +%s); if "$0" "$1" > "$o" 2>&1; then r=pass; else r=FAIL; fi; echo "$r $1 $(($(date +%s)-s))s"' "$here/system.sh" | tee -a "$OUT/summary.txt"
    ! grep -q '^FAIL' "$OUT/summary.txt";;
  '') sed -n '2,7p' "$0";;
  *) part "$@" < /dev/null;;
esac
