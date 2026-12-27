#!/bin/sh
# conform-bridge.sh BINARY mixed|python [conform.py options]: the suite with wt-rc5 behind the bridge.
here=$(cd "$(dirname "$0")" && pwd); P=$here/../../..; bin=$1; mode=$2; shift 2; only=0; [ "$mode" = python ] && only=1
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-P14-bridge-$$" --network none --cpus 3 --memory 5g --ulimit nofile=65535:65535 \
  -e BINARY="/pf/native/crates/gw-server/$bin" -e PYTHON_ONLY=$only -v "$P:/pf:ro" blooddev python /pf/blood/conform/conform.py --reference python --cmd "python /pf/native/crates/gw-server/tests/py/bridge_gate.py {config}" "$@"
