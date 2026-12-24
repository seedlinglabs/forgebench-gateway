"""Recover the original client/team periods for pending and settled operations."""

import json
from datetime import date

from .budget import BudgetConflict, _amount
from .sqlite_budget import SQLiteBudget, _check_group_kind, _group_terms, _read_group_terms


def _scope_parts(scope):
    parts = json.loads(scope)
    if not isinstance(parts, list) or len(parts) != 5 or not all(
        isinstance(value, str) for value in parts
    ):
        raise BudgetConflict
    version, namespace, owner, period, label = parts
    if (
        version != "calendar-v1"
        or namespace not in ("standalone-policy-client", "standalone-policy-team")
        or not owner.strip()
        or period not in ("day", "month")
        or scope != json.dumps(parts, separators=(",", ":"))
    ):
        raise BudgetConflict
    day = date.fromisoformat(label + "-01" if period == "month" else label).isoformat()
    if label != (day[:7] if period == "month" else day):
        raise BudgetConflict
    return namespace, owner, period, label


def attempt_states(db, path, hold):
    original = _read_group_terms(db, hold)
    if original is None:
        raise BudgetConflict
    rows = db.execute(
        "SELECT a.scope, s.cap, s.balance, a.estimate, a.actual "
        "FROM budget_attempts AS a LEFT JOIN budget_scopes AS s USING (scope) "
        "WHERE a.attempt = ? LIMIT 5",
        (hold.attempt,),
    ).fetchall()
    scopes = [row[0] for row in rows]
    owned = original == _group_terms(hold, scopes, operation=True)
    if not 1 <= len(rows) <= 4 or (not owned and original != _group_terms(hold, scopes)):
        raise BudgetConflict

    _check_group_kind(db, hold, owned=owned)
    owners, labels, slots = {}, {}, set()
    states = []
    for scope, cap, balance, estimate, previous in rows:
        namespace, owner, period, label = _scope_parts(scope)
        slot = (namespace, period)
        if (
            owners.setdefault(namespace, owner) != owner
            or labels.setdefault(period, label) != label
            or slot in slots
            or estimate != str(hold.estimate)
        ):
            raise BudgetConflict
        slots.add(slot)
        if previous is not None:
            amount = int(previous)
            _amount(amount)
            if previous != str(amount):
                raise BudgetConflict
        store = SQLiteBudget(path, scope, int(cap))
        states.append((store, store._validated_balance(cap, balance), (estimate, previous)))

    if "day" in labels and "month" in labels and labels["day"][:7] != labels["month"]:
        raise BudgetConflict
    return states, owned
