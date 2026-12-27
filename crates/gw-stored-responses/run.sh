#!/bin/sh
# Run a command in the build container: ./run.sh NAME COMMAND...
name=$1; shift
P=~/Library/Caches/ForgeBench/pyfloor
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-P26-$name" --cpus 2 --memory 3g --shm-size 512m \
  -v $P:/p -v fb-target-P26:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 \
  -e CARGO_BUILD_JOBS=2 -e PYTHONPATH=/p/native/crates/gw-stored-responses/tests/py/shim:/p/wt-rc5 -e PYTHONDONTWRITEBYTECODE=1 \
  -w /p/native/crates/gw-stored-responses fb-rust "$@"
