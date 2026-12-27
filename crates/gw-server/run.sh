#!/bin/sh
# Run a command in the build image, in this directory. See AGENTS.md.
P=~/Library/Caches/ForgeBench/pyfloor
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-P14-$$" --cpus 3 --memory 5g --ulimit nofile=65535:65535 \
  -v "$P":/p -v fb-target-P14:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 \
  -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=3 -e PYTHONPATH=/p/wt-rc5 \
  -e PYTHONDONTWRITEBYTECODE=1 -w /p/native/crates/gw-server fb-rust "$@"
