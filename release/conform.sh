#!/bin/sh
# conform.sh arm64|x86_64 [release|lab] [conform.py options]: the black-box suite against a binary in out/. No network.
#   release  the binary itself, configured like an operator does (tests/conform_gate.py). lab: its twin with the feature `lab`.
# x86_64 runs under qemu when this machine is arm64. The suite, the mock provider and Valkey run natively.
cd "$(dirname "$0")"; a=$1; kind=${2:-release}; shift 2 2>/dev/null || shift; P=$(cd ../.. && pwd); OUT=${OUT:-$PWD/out}; image=blooddev; q=
[ "$a" = x86_64 ] && image=x86-xcheck && q="qemu-x86_64 -cpu max "
[ "$kind" = lab ] && cmd="$q/rel/lab-linux-$a {config}" || cmd="python /rt/conform_gate.py {config}"
mkdir -p "$OUT/checks"
docker --context "${DOCKER_CONTEXT_NAME:-colima-fb-pyfloor}" run --rm --init --name "nat-REL-conform-$a-$kind-$$" --network none --cpus "${CPUS:-2}" --memory 5g --ulimit nofile=65535:65535 \
  -v "$P:/pf:ro" -v "$OUT:/rel:ro" -v "$PWD/tests:/rt:ro" -e PYTHONPATH=/pf/wt-rc5 -e PYTHONDONTWRITEBYTECODE=1 -e GATEWAY="$q/rel/forgebench-gateway-linux-$a" -w /tmp $image \
  timeout 1700 python /pf/blood/conform/conform.py --reference native --slow --cmd "$cmd" "$@" > "$OUT/checks/conform-$a-$kind.log" 2>&1
grep -v ^PASS "$OUT/checks/conform-$a-$kind.log"
