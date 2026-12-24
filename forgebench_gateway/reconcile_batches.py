"""Resolve standalone batch holds using the configured operator policy.

Read one small private JSON object from stdin. All commands require the
original ledger_id. Inspect returns local attempt IDs, phase, estimate and
a pagination cursor. Other commands require one of those attempt IDs.
Release can refund only a pending, provably undispatched attempt. Bind
requires an independently located provider_id and verifies the original
submission marker by GET. Refresh rechecks an already attached job.
No command submits, cancels or enumerates jobs at the provider.
"""

import asyncio
import json
import re
import sys

from .gateway_core.reconcile_budget import _show_help
from .providers import standalone_batch_jobs as jobs
from .providers.batch_transport import strict_json
from .standalone import from_environment

_PAGE = 20


async def run(app, action, data):
    service = app.state.managed_batches
    store = service.store
    if not isinstance(data, dict) or data.get("ledger_id") != store.ledger_id:
        raise ValueError
    if action == "inspect":
        after = data.get("after", 0)
        if data.keys() - {"ledger_id", "after"} or type(after) is not int or not 0 <= after < 2**63:
            raise ValueError
        rows = await asyncio.to_thread(store.unfinished, after=after, limit=_PAGE + 1)
        return {
            "unresolved": [
                dict(attempt=job.attempt, stage=job.phase, estimate=job.hold.estimate)
                for _, job in rows[:_PAGE]
            ],
            "next": rows[_PAGE - 1][0] if len(rows) > _PAGE else None,
        }
    expected = {"ledger_id", "attempt"}
    if action == "bind":
        expected.add("provider_id")
    if data.keys() != expected:
        raise ValueError
    job = await asyncio.to_thread(store.attempt, data["attempt"])
    if action == "release":
        await asyncio.to_thread(store.release_pending, job)
        return {"stage": "released"}
    route = service.by_binding.get(job.route)
    if not route:
        raise ValueError
    remote = data.get("provider_id")
    if action == "bind":
        if (job.phase != "dispatched" or not isinstance(remote, str)
                or not re.fullmatch(r"batch_[A-Za-z0-9][A-Za-z0-9_-]{0,127}", remote)
                or route.target.key in remote):
            raise ValueError
    elif action != "refresh" or job.phase not in ("live", "reporting"):
        raise ValueError
    # Bind only these pools. Starting the ASGI lifespan would also start the
    # regular poller, allowing unrelated work during a single-job command.
    pools = app.state.provider_pools
    async with pools.lifespan():
        with pools.bind():
            result = await jobs.exchange(store, job, route, recover_id=remote)
    return {"stage": result.phase}


def main():
    actions = ("inspect", "release", "bind", "refresh")
    if sys.argv[1:] in (["-h"], ["--help"]):
        _show_help(__spec__.name, __doc__, actions)
        return 0
    if sys.stdin.isatty() or len(sys.argv) != 2 or sys.argv[1] not in actions:
        print("Expected inspect, release, bind or refresh and a JSON object on stdin", file=sys.stderr)
        return 2
    try:
        raw = sys.stdin.buffer.read(4097)
        if len(raw) > 4096:
            raise ValueError
        data = strict_json(raw)
        result = asyncio.run(run(from_environment(), sys.argv[1], data))
    except Exception:
        print("Unable to verify the batch or access the original ledger", file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


if __name__ == "__main__":
    sys.exit(main())
