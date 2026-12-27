#!/bin/sh
# Run a command in the build image, in this directory. See AGENTS.md.
P=~/Library/Caches/ForgeBench/pyfloor
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-gw-batches-$$-${P27_NAME:-x}" --shm-size 512m --cpus 2 --memory 3g \
  -v "$P":/p -v fb-target-gw-batches:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 \
  -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=2 -e PYTHONPATH=/p/native/crates/gw-batches/tests/py/shim:/p/wt-rc5 \
  -e PYTHONDONTWRITEBYTECODE=1 -w /p/native/crates/gw-batches fb-rust "$@"
