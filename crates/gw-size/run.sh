#!/bin/sh
# Run a command in the build container: ./run.sh NAME COMMAND...
name=$1; shift
P=~/Library/Caches/ForgeBench/pyfloor
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-gw-size-$name" --cpus 2 --memory 3g \
  -v $P:/p -v ~/Library/Caches/ForgeBench/native22.zegpY0cq/vocabs:/vocabs:ro \
  -v fb-target-gw-size:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 \
  -e CARGO_BUILD_JOBS=2 -e PYTHONPATH=/p/src -e PYTHONDONTWRITEBYTECODE=1 -e GW_VOCABS=/vocabs \
  -w /p/native/crates/gw-size fb-rust "$@"
