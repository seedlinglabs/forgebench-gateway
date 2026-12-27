#!/bin/sh
# Run a command in the build image, in this directory. See AGENTS.md.
P=~/Library/Caches/ForgeBench/pyfloor
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-prov-openai-$$" --cpus 2 --memory 3g \
  -v "$P":/p -v fb-target-gw-prov-openai:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 \
  -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=2 -e PYTHONPATH=/p/src \
  -e PYTHONDONTWRITEBYTECODE=1 -w /p/native/crates/gw-prov-openai fb-rust "$@"
