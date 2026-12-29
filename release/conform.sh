#!/bin/sh
# conform.sh arm64|x86_64 [release|lab] [conform.py options]: the suite in tests/conform against a binary in out/. No network.
#   release  the binary itself, configured like an operator does (tests/conform_gate.py). lab: its twin with the feature `lab`.
# PYTHON_GATEWAY=DIR is a checkout of the Python gateway, whose tools read the ledger. IMAGE comes from Dockerfile.tests.
# DOCKER="docker --context NAME" picks another Docker. QEMU="qemu-x86_64 -cpu max" runs the binary of another CPU, if IMAGE has it.
cd "$(dirname "$0")"; a=$1; kind=${2:-release}; shift 2 2>/dev/null || shift; ROOT=$(cd .. && pwd); OUT=${OUT:-$PWD/out}; q=${QEMU:+$QEMU }
: "${PYTHON_GATEWAY:?is the checkout of the Python gateway}"
[ "$kind" = lab ] && cmd="$q/out/lab-linux-$a {config}" || cmd="python3 /src/release/tests/conform_gate.py {config}"
mkdir -p "$OUT/checks"
${DOCKER:-docker} run --rm --init --name "gateway-conform-$a-$kind-$$" --network none --cpus "${CPUS:-2}" --memory 5g --ulimit nofile=65535:65535 \
  -v "$ROOT:/src:ro" -v "$PYTHON_GATEWAY:/python:ro" -v "$OUT:/out:ro" -e PYTHONPATH=/python -e PYTHONDONTWRITEBYTECODE=1 -e GATEWAY="$q/out/forgebench-gateway-linux-$a" -w /tmp "${IMAGE:-forgebench-gateway-tests}" \
  timeout 1700 python3 /src/tests/conform/conform.py --slow --cmd "$cmd" "$@" > "$OUT/checks/conform-$a-$kind.log" 2>&1; code=$?
grep -v ^PASS "$OUT/checks/conform-$a-$kind.log"; exit $code
