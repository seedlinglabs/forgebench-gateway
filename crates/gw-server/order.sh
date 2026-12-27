#!/bin/sh
here=$(cd "$(dirname "$0")" && pwd)
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-P14-order-$$" --network none --cpus 3 --memory 4g --ulimit nofile=65535:65535 -e BINARY="/pf/native/crates/gw-server/$1" -v "$here/../../..:/pf:ro" blooddev python /pf/native/crates/gw-server/tests/py/order.py
