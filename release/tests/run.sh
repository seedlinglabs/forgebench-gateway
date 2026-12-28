#!/bin/sh
# run.sh SCRIPT.py [ARGS]: one of the scripts here, in the image with Python's gateway and Valkey, without a network.
cd "$(dirname "$0")"; P=$(cd ../../.. && pwd); OUT=${OUT:-$PWD/../out}
exec docker --context "${DOCKER_CONTEXT_NAME:-colima-fb-pyfloor}" run --rm --init --name "nat-REL-$(basename "$1" .py)-$$" --network none --cpus "${CPUS:-2}" --memory 5g --shm-size 1g --ulimit nofile=65535:65535 \
  --add-host api.openai.com:127.0.0.1 --add-host api.anthropic.com:127.0.0.1 --add-host gateway.test:127.0.0.1 -v "$P:/pf:ro" -v "$PWD:/rt:ro" -v "$OUT:/rel:ro" -e GATEWAY -e EXTRA -e PYTHONPATH=/pf/wt-rc5 -e PYTHONDONTWRITEBYTECODE=1 fb-rust python3 "/rt/$@"
