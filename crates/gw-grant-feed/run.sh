#!/bin/sh
# run.sh COMMAND...: in the build image, in this crate, without a network. See AGENTS.md.
P=~/Library/Caches/ForgeBench/pyfloor
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-P30-$$" --network "${NET:-none}" ${CPUS:---cpus 2} --memory "${MEM:-3g}" --ulimit nofile=65535:65535 \
  -v "$P":/p -v fb-target-P30:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=2 \
  -e PYTHONPATH=/p/wt-rc5 -e PYTHONDONTWRITEBYTECODE=1 -w "${DIR:-/p/native/crates/gw-grant-feed}" fb-rust "$@"
