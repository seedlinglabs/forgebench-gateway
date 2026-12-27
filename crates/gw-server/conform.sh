#!/bin/sh
# conform.sh BINARY [conform.py options]: the black-box suite against a lab build, judged by the rulings for the native gateway. Paths are inside this crate.
here=$(cd "$(dirname "$0")" && pwd); P=$here/../../..; bin=$1; shift
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-P14-conform-$$" --network none --cpus 3 --memory 5g --ulimit nofile=65535:65535 \
  -v "$P:/pf:ro" blooddev python /pf/blood/conform/conform.py --reference native --cmd "/pf/native/crates/gw-server/$bin {config}" "$@"
