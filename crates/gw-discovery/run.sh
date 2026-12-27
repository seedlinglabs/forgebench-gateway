#!/bin/sh
# Run a command in the build container: ./run.sh NAME COMMAND...
# GW_PROM names a folder with prometheus_client 0.27.0, which the image lacks.
name=$1; shift
prom=${GW_PROM:-$HOME/.cache/uv/archive-v0/bBBjhr7jf_ugfJ46}
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-gw-discovery-$name" --cpus 2 --memory 3g \
  -v ~/Library/Caches/ForgeBench/pyfloor:/p -v "$prom:/prom:ro" -v fb-target-gw-discovery:/target \
  -v fb-cargo:/usr/local/cargo/registry -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 \
  -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=2 \
  -e PYTHONPATH=/p/src:/prom -e PYTHONDONTWRITEBYTECODE=1 -e GW_CASES -e GW_SEED \
  -w /p/native/crates/gw-discovery fb-rust "$@"
