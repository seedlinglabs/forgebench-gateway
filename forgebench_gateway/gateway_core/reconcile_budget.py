"""Offline operator tool. Stop all workers and back up the database first.

For inspect, pipe one private JSON object on stdin.
    {"path":"/absolute/budget.db","scope":"client/period/unit","limit":100}
Returns pending count and total held. Add "attempt" and "estimate" together
to check one exact reservation against your private dispatch records.

For apply, supply all five fields plus "actual", "evidence" and "reference".
Use evidence "exact_spend" for positive integer spend in the original unit,
or "confirmed_non_spend" for zero only. Verify the exact attempt and final
charge independently. Age, timeout and missing usage are insufficient.
Reference is a nonempty opaque record ID. Keep the evidence and audit trail
externally. This tool checks the attestation, cannot verify its truth, and
never prints identifiers or persists the reference. Never include secrets.
Identical settlements succeed again. Conflicts fail without changing spend.
Use reconcile_policy for atomic settlement of standalone policy attempts.
"""

import json
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

from .budget import BudgetConflict, Hold, _amount
from .sqlite_budget import SQLiteBudget, _check_reconciliation_ledger


def _unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError
    return result


def _inspect(store, hold):
    uri = Path(store.path).as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        db.execute("PRAGMA trusted_schema = OFF")
        db.execute("BEGIN")
        _check_reconciliation_ledger(db, Path(store.path))
        row = db.execute(
            "SELECT cap, balance FROM budget_scopes WHERE scope = ?", (store.scope,)
        ).fetchone()
        if row is None:
            raise ValueError
        store._validated_balance(*row)
        if hold is not None:
            row = db.execute(
                "SELECT actual IS NULL FROM budget_attempts "
                "WHERE scope = ? AND attempt = ? AND estimate = ?",
                (store.scope, hold.attempt, str(hold.estimate)),
            ).fetchone()
            if row is None:
                raise ValueError
            return {"status": "pending" if row[0] else "settled"}
        count = total = 0
        for (estimate,) in db.execute(
            "SELECT estimate FROM budget_attempts WHERE scope = ? AND actual IS NULL",
            (store.scope,),
        ):
            count += 1
            total += int(estimate)
        return {"pending": count, "held": total}


def _settlement_amount(data):
    actual = data.pop("actual")
    _amount(actual)
    expected = "exact_spend" if actual else "confirmed_non_spend"
    reference = data.pop("reference")
    if (
        data.pop("evidence") != expected
        or not isinstance(reference, str)
        or not reference.strip()
    ):
        raise ValueError
    return actual


def _show_help(module, description, actions):
    print(f"usage: python -m {module} {{{','.join(actions)}}} < request.json")
    if description:
        print()
        print(description.strip())


def _run_cli(operation, module, description, *, actions=("inspect", "apply")):
    if sys.argv[1:] in (["-h"], ["--help"]):
        _show_help(module, description, actions)
        return 0
    if sys.stdin.isatty() or len(sys.argv) != 2 or sys.argv[1] not in actions:
        print(f"Expected {' or '.join(actions)} and a JSON object on stdin", file=sys.stderr)
        return 2
    try:
        data = json.load(sys.stdin, object_pairs_hook=_unique)
        if not isinstance(data, dict):
            raise ValueError
        result = operation(sys.argv[1], data)
    except (BudgetConflict, KeyError, TypeError, ValueError, OSError, sqlite3.Error, RecursionError):
        print("Request rejected or database unavailable", file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


def _reconcile(action, data):
    store = SQLiteBudget(data.pop("path"), data.pop("scope"), data.pop("limit"))
    if action == "inspect":
        return _inspect(store, Hold(**data) if data else None)
    actual = _settlement_amount(data)
    store._write(Hold(**data), reserve=False, actual=actual, existing_only=True)
    return {"status": "settled"}


def main():
    return _run_cli(_reconcile, __spec__.name, __doc__)


if __name__ == "__main__":
    sys.exit(main())
