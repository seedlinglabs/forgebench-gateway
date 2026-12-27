#!/bin/sh
# Run a command in the build container: ./run.sh NAME COMMAND...
name=$1; shift
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-gw-prov-units-$name" --cpus 2 --memory 3g \
  -v ~/Library/Caches/ForgeBench/pyfloor:/p -v fb-target-gw-prov-units:/target \
  -v fb-cargo:/usr/local/cargo/registry -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 \
  -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=2 \
  -e PYTHONPATH=/p/src -e PYTHONDONTWRITEBYTECODE=1 -e UNITS_CASES -e UNITS_SEED \
  -w /p/native/crates/gw-prov-units fb-rust "$@"
