"""Serve a benchmark application from several workers. balance.py deal WORKERS

BENCH_APP selects the factory, "chat:gateway" or "app:gateway".
"""
import logging
import os
import sys

from forgebench_gateway.workers import Options, serve

if __name__ == "__main__":
    mode, workers = sys.argv[1], int(sys.argv[2])
    if mode != "deal":
        raise SystemExit("usage: balance.py deal WORKERS")
    logging.basicConfig(level="WARNING", format="%(levelname)s: %(message)s")
    sys.exit(serve(Options(
        app=os.environ.get("BENCH_APP", "chat:gateway"), workers=workers, host="0.0.0.0", port=8080,
        keep_alive=75, proxy_headers=False, log_level="warning",
    )))
