"""Inspect and release standalone Valkey concurrency tickets offline.

Stop all gateway workers using this namespace and back up the primary. Set
FORGEBENCH_GATEWAY_VALKEY_URL to the deployment's primary in the environment.
For pending, provide a JSON object on stdin.
    {"policy":"/absolute/policy.json","limit":100}

The policy selects the concurrency namespace. Pending returns up to limit
opaque ticket IDs in lexical order (default 100, maximum 1000). More tickets
may remain. Run pending again after explicitly releasing verified tickets.

Independently confirm that the exact ticket's owner has stopped serving and
cannot resume. Age and timeouts are insufficient. Keep evidence privately.
Then pipe the following to the same module with the release action
    {"policy":"/absolute/policy.json","ticket":"<ticket ID>","owner_stopped":true}

The confirmation is an operator attestation. Release reports "released" or
"absent", including on retry after a lost reply. It preserves the policy's
pinned limits. There is no automatic release.
"""

import asyncio
import sys

from .policy import _CONCURRENCY, _absolute_path, _mapping, _positive_integer, _read_policy
from .reconcile_budget import _run_cli
from .valkey_policy import shared_stores
from .valkey_slots import _ticket

_NAMESPACE = "valkey_concurrency_namespace"


def _slot_policy(path: object) -> dict[str, object]:
    # Loading the full serving policy can initialize unrelated SQLite stores.
    data = _read_policy(_absolute_path(path, "policy file"))
    caps = [_mapping(data, field) for field in _CONCURRENCY if field in data]
    if "client_concurrency_dir" in data or not any(caps) or any(
        not _positive_integer(cap) or cap >= 2**32 for group in caps for cap in group.values()
    ):
        raise ValueError
    return {_NAMESPACE: data[_NAMESPACE]}


async def _reconcile(action, data):
    if action == "pending":
        if not {"policy"} <= data.keys() <= {"policy", "limit"}:
            raise ValueError
        limit = data.get("limit", 100)
        if type(limit) is not int or not 1 <= limit <= 1000:
            raise ValueError
    elif action == "release":
        if data.keys() != {"policy", "ticket", "owner_stopped"} or data["owner_stopped"] is not True:
            raise ValueError
        ticket = _ticket(data["ticket"])
    else:
        raise ValueError

    stores = shared_stores(_slot_policy(data["policy"]))
    async with stores["_owned_valkey_client"]:
        slots = stores["concurrency_store"]
        if action == "pending":
            return {"tickets": await slots.pending(limit=limit)}
        released = await slots.release(ticket)
        return {"status": "released" if released else "absent"}


def _run(action, data):
    try:
        return asyncio.run(_reconcile(action, data))
    except Exception:
        # Keep policy data and driver diagnostics out of operator output.
        raise ValueError from None


def main():
    return _run_cli(_run, __spec__.name, __doc__, actions=("pending", "release"))


if __name__ == "__main__":
    sys.exit(main())
