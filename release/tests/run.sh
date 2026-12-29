#!/bin/sh
# run.sh SCRIPT.py [ARGS]: one of the scripts here, with Python's gateway and Valkey, without a network. Settings as in ../conform.sh.
cd "$(dirname "$0")"; ROOT=$(cd ../.. && pwd); OUT=${OUT:-$PWD/../out}; : "${PYTHON_GATEWAY:?is the checkout of the Python gateway}"
exec ${DOCKER:-docker} run --rm --init --name "gateway-$(basename "$1" .py)-$$" --network none --cpus "${CPUS:-2}" --memory 5g --shm-size 1g --ulimit nofile=65535:65535 \
  --add-host api.openai.com:127.0.0.1 --add-host api.anthropic.com:127.0.0.1 --add-host gateway.test:127.0.0.1 -v "$ROOT:/src:ro" -v "$PYTHON_GATEWAY:/python:ro" -v "$OUT:/out:ro" -e GATEWAY -e EXTRA -e PYTHONPATH=/python -e PYTHONDONTWRITEBYTECODE=1 "${IMAGE:-forgebench-gateway-tests}" python3 "/src/release/tests/$@"
