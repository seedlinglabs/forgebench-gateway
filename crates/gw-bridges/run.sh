#!/bin/sh
# Run a command for this crate in the build image, for example: ./run.sh cargo test
root="$(cd "$(dirname "$0")/../../.." && pwd)"
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-gw-bridges-$$" --cpus 2 --memory 3g \
  -v "$root":/p -v fb-target-gw-bridges:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 \
  -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=2 -e PYTHONPATH=/p/src \
  -e PYTHONDONTWRITEBYTECODE=1 -e P22_SEED -e P22_CASES -e P22_SHOW -e P22_SPLIT_STEP -w /p/native/crates/gw-bridges fb-rust "$@"
