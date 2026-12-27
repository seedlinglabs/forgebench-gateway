"""Offline discovery and reconciliation of standalone spend policy attempts.

Use pending with {"path":"/absolute/spend.db"} to find ordinary holds.
Pass the returned cursor with the same path until the cursor is null.
Results exclude managed operations and pre-group ledger entries.

Stop all workers and back up the database. For inspect, pipe a private JSON object on stdin.
    {"path":"/absolute/spend.db","attempt":"<attempt ID>","estimate":100000}

For apply, add "actual", "evidence" and "reference" to the same object.
Use "exact_spend" for positive spend in the original unit and
"confirmed_non_spend" for zero. Verify the charge independently and keep
the opaque record ID and supporting evidence privately. Use only non-secret
identifiers. Pending holds stay in place until explicitly settled. Inspect
may include a provider and request ID for a pending attempt. Keep that
lookup private and verify the charge separately before applying it.

This command requires the original group binding recorded at admission.
For older entries, use reconcile_budget with independently verified scope
and spend evidence for each exact reservation.
"""

import re
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

from .budget import BudgetConflict, Hold
from .budget_evidence import valid_id
from .reconcile_budget import _run_cli, _settlement_amount
from .policy_attempts import attempt_states as _attempt_states
from .sqlite_budget import _check_reconciliation_ledger


_PAGE_SIZE = 100
_ATTEMPT = re.compile(r"[0-9a-f]{32}")


def _validated_attempt(db, path, hold):
    states, owned = _attempt_states(db, path, hold)
    settled = {entry[1] for _, _, entry in states if entry[1] is not None}
    if len(settled) > 1:
        raise BudgetConflict
    return states, owned, settled


def _pending(db, path, *, cursor=""):
    if not isinstance(cursor, str) or (cursor and not _ATTEMPT.fullmatch(cursor)):
        raise ValueError
    # Ordinary groups bind a JSON list of scopes. Managed operations have a
    # tagged object and must be recovered through their owning operation.
    rows = db.execute(
        """
        SELECT g.attempt, g.estimate FROM budget_groups AS g
        WHERE g.attempt > ? AND substr(g.scopes, 1, 1) = '['
          AND EXISTS (SELECT 1 FROM budget_attempts AS a
                      WHERE a.attempt = g.attempt AND a.actual IS NULL)
        ORDER BY g.attempt LIMIT ?
        """,
        (cursor, _PAGE_SIZE + 1),
    ).fetchall()
    records = []
    conflicts = 0
    for attempt, estimate in rows[:_PAGE_SIZE]:
        if not _ATTEMPT.fullmatch(attempt):
            raise BudgetConflict
        try:
            hold = Hold(attempt, int(estimate))
            _, owned, _ = _validated_attempt(db, path, hold)
            if owned:
                raise BudgetConflict
        except (BudgetConflict, ValueError):
            conflicts += 1
            continue
        records.append({"attempt": attempt, "estimate": hold.estimate})
    # Advance past every group examined, including a page of conflicts.
    next_cursor = rows[_PAGE_SIZE - 1][0] if len(rows) > _PAGE_SIZE else None
    return {"records": records, "conflicts": conflicts, "cursor": next_cursor}


def _request_info(db, hold):
    # Older ledgers and requests without an unambiguous match have no ID.
    try:
        rows = db.execute(
            "SELECT provider, request_id FROM budget_requests WHERE attempt = ? LIMIT 2",
            (hold.attempt,),
        ).fetchall()
        if len(rows) != 1 or not valid_id(*rows[0]):
            return {}
        provider, request_id = rows[0]
        if db.execute(
            "SELECT 1 FROM budget_requests WHERE provider = ? AND request_id = ? "
            "AND attempt != ? LIMIT 1",
            (provider, request_id, hold.attempt),
        ).fetchone():
            return {}
    except sqlite3.Error:
        return {}
    return {"provider": provider, "provider_request_id": request_id}


def _reconcile(action, data):
    path = Path(data.pop("path"))
    if "\0" in str(path):
        raise ValueError
    actual = _settlement_amount(data) if action == "apply" else None
    uri = path.as_uri() + ("?mode=ro" if actual is None else "?mode=rw")
    with closing(sqlite3.connect(uri, uri=True)) as db, db:
        db.execute("PRAGMA trusted_schema = OFF")
        if actual is None:
            db.execute("BEGIN")
        else:
            db.execute("PRAGMA synchronous = EXTRA")
            # Keep discovery and validation in the same transaction as settlement.
            db.execute("BEGIN IMMEDIATE")
        _check_reconciliation_ledger(db, path)
        if action == "pending":
            return _pending(db, path, **data)
        hold = Hold(**data)
        states, owned, settled = _validated_attempt(db, path, hold)
        if owned and actual is not None:
            # Only the operation owner can resolve both sides atomically.
            raise BudgetConflict
        if actual is not None and settled - {str(actual)}:
            raise BudgetConflict
        pending = sum(entry[1] is None for _, _, entry in states)
        if owned and pending and settled:
            raise BudgetConflict
        if actual is not None:
            for store, balance, entry in states:
                store._write_scope(db, hold, False, actual, balance, entry)
            pending = 0
        info = _request_info(db, hold) if pending else {}
        if owned:
            info["operation_owned"] = True
    return {
        "status": "pending" if pending else "settled",
        "scopes": len(states),
        "pending": pending,
        **info,
    }


def main():
    return _run_cli(_reconcile, __spec__.name, __doc__, actions=("pending", "inspect", "apply"))


if __name__ == "__main__":
    sys.exit(main())
