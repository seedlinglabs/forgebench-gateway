"""Resolve uncertain stored-response spend offline without dispatching a request.

Stop all workers and back up the private ledger first. For inspect, pass a
JSON object on stdin with path and the original ledger_id. Page with after
(the last local attempt).
For apply, include one returned attempt, estimate and stage plus actual,
evidence and reference as in reconcile_policy. Verify spend independently.
An interrupted attempt may have left a provider object. This command only
accounts for its cost and never publishes, fetches or deletes that object.
"""

import re
import sqlite3
import sys
from contextlib import closing
from pathlib import Path

from .budget import BudgetConflict, Hold
from .budget_policy import _private_file, _read_identity
from .reconcile_budget import _run_cli, _settlement_amount
from .reconcile_policy import _attempt_states
from .sqlite_budget import _check_ledger

_PAGE = 100


def _id(value):
    if not isinstance(value, str) or not re.fullmatch("[0-9a-f]{32}", value):
        raise ValueError
    return value


def _amount_text(value):
    if not isinstance(value, str) or not re.fullmatch("0|[1-9][0-9]*", value):
        raise BudgetConflict
    return int(value)


def _inspect(db, path, data):
    after = _id(data.pop("after")) if "after" in data else ""
    if data:
        raise ValueError
    rows = db.execute(
        "SELECT o.attempt, g.estimate, o.state FROM response_objects AS o "
        "LEFT JOIN budget_groups AS g USING (attempt) "
        "WHERE o.state != 'active' AND o.attempt > ? ORDER BY o.attempt LIMIT ?",
        (after, _PAGE + 1),
    ).fetchall()
    items = []
    for attempt, estimate, stage in rows[:_PAGE]:
        hold = Hold(_id(attempt), _amount_text(estimate))
        _pending(db, path, hold, stage)
        items.append({"attempt": hold.attempt, "estimate": hold.estimate, "stage": stage})
    return {"unresolved": items, "has_more": len(rows) > _PAGE}


def _pending(db, path, hold, stage):
    # A known charge may only be assigned to an attempted provider dispatch.
    if stage not in ("pending", "dispatched") or db.execute(
        "SELECT state, envelope IS NULL FROM response_objects WHERE attempt = ?",
        (hold.attempt,),
    ).fetchall() != [(stage, 1)]:
        raise BudgetConflict
    states, owned = _attempt_states(db, path, hold)
    if not owned or any(entry[1] is not None for _, _, entry in states):
        raise BudgetConflict
    return states


def _apply(db, path, data):
    actual = _settlement_amount(data)
    stage = data.pop("stage")
    hold = Hold(**data)
    _id(hold.attempt)
    states = _pending(db, path, hold, stage)
    if actual and stage != "dispatched":
        raise BudgetConflict
    for store, balance, entry in states:
        # Offline only. Require the original balance to agree with the entire
        # scope before changing it, even if other attempts have settled.
        amounts = db.execute(
            "SELECT coalesce(actual, estimate) FROM budget_attempts WHERE scope = ?",
            (store.scope,),
        )
        if store.limit - sum(_amount_text(row[0]) for row in amounts) != balance:
            raise BudgetConflict
        store._write_scope(db, hold, False, actual, balance, entry)

    # Keep immutable attempt history. Removing the pending row makes retries
    # fail closed and prevents any late worker from activating a handle.
    if db.execute(
        "DELETE FROM response_objects WHERE attempt = ? AND state = ? AND envelope IS NULL",
        (hold.attempt, stage),
    ).rowcount != 1:
        raise BudgetConflict
    return {"status": "settled", "scopes": len(states)}


def _reconcile(action, data):
    path = Path(data.pop("path"))
    ledger = _id(data.pop("ledger_id"))
    _private_file(path)
    applying = action == "apply"
    uri = path.as_uri() + ("?mode=rw" if applying else "?mode=ro")
    with closing(sqlite3.connect(uri, uri=True)) as db, db:
        db.execute("PRAGMA trusted_schema = OFF")
        if applying:
            db.execute("PRAGMA synchronous = EXTRA")
        db.execute("BEGIN IMMEDIATE" if applying else "BEGIN")
        if _read_identity(path.with_name(path.name + ".ledger-id")) != ledger:
            raise BudgetConflict
        _check_ledger(db, ledger)
        if applying:
            return _apply(db, path, data)
        return _inspect(db, path, data)


def main():
    return _run_cli(_reconcile, __spec__.name, __doc__)


if __name__ == "__main__":
    sys.exit(main())
