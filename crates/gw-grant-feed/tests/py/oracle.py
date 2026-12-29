"""Applies the guide's `apply_snapshot` to each line and prints what Python then answers."""
import json, sys
from forgebench_gateway.gateway_core import client_keys as ck

now = [0.0]
ck.time = lambda: now[0]
ck.monotonic = lambda: now[0]
keys = ck.LeasedClientKeys(max_age_seconds=7)


def apply_snapshot(snapshot):
    grants = {
        bytes.fromhex(item["digest"]): ck.ClientAccess(
            client_id=item["client_id"], models=frozenset(item["models"]),
            operations=frozenset(item["operations"]), expires_at=item.get("expires_at"),
        )
        for item in snapshot["grants"]
    }
    return keys.publish(grants, revision=snapshot["revision"], issued_at=snapshot["issued_at"])


for line in sys.stdin:
    case = json.loads(line)
    now[0] = case["now"]
    try:
        applied = apply_snapshot(case["snapshot"])
    except Exception:
        applied = None
    found = []
    for digest in case["look"]:
        try:
            a = keys.lookup(bytes.fromhex(digest))
            found.append(a and [a.client_id, sorted(a.models), sorted(a.operations), a.expires_at])
        except RuntimeError:
            found.append("unavailable")
    print(json.dumps([applied, found]), flush=True)
