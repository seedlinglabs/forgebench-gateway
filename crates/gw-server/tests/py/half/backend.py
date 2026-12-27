"""The hybrid prototype's backend.py, with the lab's provider for Responses too. Python only."""
import os
from pathlib import Path

_own = Path(__file__).resolve()
exec(compile((_own.parents[6] / "blood/hybrid/python/backend.py").read_text().replace('if __name__ == "__main__":', "if False:"), str(_own), "exec"))
_gateway = gateway


def gateway():
    if base := os.environ.get("GATE_UPSTREAM"):
        from forgebench_gateway.providers import responses
        responses._URL = base + "/v1/responses"
    return _gateway()


if __name__ == "__main__":
    sys.exit(main())
