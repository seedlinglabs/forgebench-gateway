#!/bin/sh
# objects.sh CRATE COMMAND...: a command in the build image, in that crate, for the work on stored responses, files,
# batches and caches. The provider's name leads back to this container, and there is no network, so nothing can leave.
# NET=bridge is only for cargo fetch.
P=~/Library/Caches/ForgeBench/pyfloor; crate=$1; shift
exec docker --context colima-fb-pyfloor run --rm --init --name "nat-objects-$$-${NAME:-x}" --network "${NET:-none}" --cpus "${CPUS:-3}" --memory 5g --shm-size 1g \
  --add-host api.openai.com:127.0.0.1 --ulimit nofile=65535:65535 -v "$P":/p -v fb-target-objects:/target -v fb-cargo:/usr/local/cargo/registry \
  -e CARGO_TARGET_DIR=/target -e CARGO_INCREMENTAL=0 -e CARGO_PROFILE_DEV_DEBUG=0 -e CARGO_PROFILE_TEST_DEBUG=0 -e CARGO_BUILD_JOBS=3 \
  -e PYTHONPATH="/p/native/crates/$crate/tests/py/shim:/p/wt-rc5" -e PYTHONDONTWRITEBYTECODE=1 -w "/p/native/crates/$crate" fb-rust "$@"
