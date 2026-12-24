"""Same-host rolling minutes. Use one dedicated private local file per gateway.

All workers must configure identical limits. Stop all workers and drain windows
before changing policy or replacing the file. NULL deadlines are pending budget
checks. After a crash, reconcile those rows offline before removing them.
Use a synchronized host wall clock so deadlines also survive restarts.
"""

import asyncio
import json
import sqlite3
from contextlib import asynccontextmanager, closing
from math import ceil
from pathlib import Path
from time import time
from uuid import uuid4

import anyio

from .errors import GatewayError
from .rate_limit import Admission, MinuteLimiter, MinuteUsage, validate_model_scopes


def _check(rows, limit, tokens, now, usage):
    rpm, tpm = limit
    slots = len(rows) + 1 - rpm if rpm else 0
    used = sum(n for _, n in rows) if tpm else 0
    if usage is not None:
        usage.append(MinuteUsage(rpm, tpm, len(rows), used))
    excess = used + tokens - tpm if tpm else 0
    if slots <= 0 and excess <= 0:
        return Admission(True)
    for deadline, charge in rows:
        if deadline is None:
            continue
        slots -= 1
        excess -= charge
        if slots <= 0 and excess <= 0:
            return Admission(False, ceil(deadline - now))
    return Admission(False)


async def _drain(operation, *args):
    # A cancelled to_thread can still commit. Wait before attempting rollback.
    with anyio.CancelScope(shield=True):
        task = asyncio.create_task(asyncio.to_thread(operation, *args))
        cancelled = False
        while not task.done():
            try:
                await asyncio.shield(task)
            except asyncio.CancelledError:
                cancelled = True
        if cancelled:
            raise asyncio.CancelledError
        return task.result()


class SQLiteMinutes:
    def __init__(
        self,
        path: str | Path,
        clients: dict[str, MinuteLimiter],
        models: dict[tuple[str, str], MinuteLimiter],
        *,
        clock=time,
        teams: dict[str, MinuteLimiter] | None = None,
        membership: dict[str, str] | None = None,
        team_model_limits: dict[tuple[str, str], MinuteLimiter] | None = None,
    ):
        path = Path(path)
        if (
            not path.is_absolute()
            or (not clients and not teams)
            or any(not isinstance(key, str) or not key.strip() for key in clients)
        ):
            raise ValueError("Expected absolute database path and client IDs")
        self.uri = path.as_uri()
        self.clock = clock
        self.clients = {k: v.bounds for k, v in clients.items()}
        self.models = {k: v.bounds for k, v in models.items()}
        self.teams = {k: v.bounds for k, v in (teams or {}).items()}
        self.team_models = {k: v.bounds for k, v in (team_model_limits or {}).items()}
        validate_model_scopes(self.team_models, self.teams, "team")
        self.membership = dict(membership or {})
        policy = [sorted(self.clients.items()), sorted(self.models.items())]
        if self.teams or self.membership:
            if not self.membership or not set(self.membership.values()) <= self.teams.keys():
                raise ValueError("Missing team rate limit")
            policy.extend([sorted(self.teams.items()), sorted(self.membership.items())])
        if self.team_models:
            policy.append(sorted(self.team_models.items()))
        self.policy = json.dumps(policy)
        self._transaction(None)

    def _transaction(self, operation, *args):
        startup = operation is None
        uri = self.uri + ("?mode=rwc" if startup else "?mode=rw")
        try:
            with closing(sqlite3.connect(uri, uri=True, timeout=2)) as db, db:
                db.execute("BEGIN IMMEDIATE")
                if startup and db.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone() is None:
                    db.execute("CREATE TABLE minute_policy (policy TEXT NOT NULL)")
                    db.execute("INSERT INTO minute_policy VALUES (?)", (self.policy,))
                    db.execute("""CREATE TABLE minute_calls (
                        id TEXT PRIMARY KEY, client TEXT NOT NULL, model TEXT NOT NULL,
                        tokens TEXT NOT NULL, deadline REAL
                    )""")
                    db.execute("CREATE INDEX expiry ON minute_calls(deadline)")
                    db.execute("CREATE INDEX windows ON minute_calls(client, deadline)")
                    if self.teams:
                        db.execute("ALTER TABLE minute_calls ADD COLUMN team TEXT NOT NULL")
                        db.execute("CREATE INDEX team_windows ON minute_calls(team, deadline)")
                if db.execute("SELECT policy FROM minute_policy").fetchall() != [(self.policy,)]:
                    raise ValueError("Inconsistent minute limits")
                if not startup:
                    return operation(db, *args)
        except (sqlite3.Error, OSError, ValueError, OverflowError, TypeError):
            raise GatewayError(503, "Gateway rate limit unavailable") from None

    def _reserve(self, db, key, client, model, tokens, pending, usage):
        now = self.clock()
        db.execute("DELETE FROM minute_calls WHERE deadline <= ?", (now,))
        checks = []
        team = self.membership.get(client)
        if self.teams:
            if team is None:
                raise GatewayError(403, "Gateway rate limit unavailable")
            rows = db.execute(
                "SELECT client, model, tokens, deadline FROM minute_calls WHERE team=? ORDER BY deadline",
                (team,),
            )
        else:
            rows = db.execute(
                "SELECT client, model, tokens, deadline FROM minute_calls WHERE client=? ORDER BY deadline",
                (client,),
            )
        team_bounds = self.team_models.get((team, model)) if self.team_models else None
        group, aggregate, scoped, team_scoped = [], [], [], []
        for owner, alias, count, deadline in rows:
            charge = int(count)
            if charge < 0:
                raise ValueError("Invalid charge")
            entry = (deadline, charge)
            if self.teams:
                group.append(entry)
                if team_bounds and alias == model:
                    team_scoped.append(entry)
            if owner == client and self.clients:
                aggregate.append(entry)
                if alias == model:
                    scoped.append(entry)
        if self.teams:
            checks.append(_check(group, self.teams[team], tokens, now, usage))
        if team_bounds:
            checks.append(_check(team_scoped, team_bounds, tokens, now, usage))
        if self.clients:
            if client not in self.clients:
                raise GatewayError(403, "Gateway rate limit unavailable")
            checks.append(_check(aggregate, self.clients[client], tokens, now, usage))
        if (client, model) in self.models:
            checks.append(_check(scoped, self.models[client, model], tokens, now, usage))
        waits = [c.retry_after for c in checks if not c.accepted]
        if waits:
            return Admission(False, None if None in waits else max(waits))
        row = (key, client, model, str(tokens), None if pending else now + 60)
        if self.teams:
            db.execute("INSERT INTO minute_calls VALUES (?, ?, ?, ?, ?, ?)", (*row, team))
        else:
            db.execute("INSERT INTO minute_calls VALUES (?, ?, ?, ?, ?)", row)
        return Admission(True)

    def _commit(self, db, key):
        if (
            db.execute(
                "UPDATE minute_calls SET deadline=? WHERE id=? AND deadline IS NULL",
                (self.clock() + 60, key),
            ).rowcount
            != 1
        ):
            raise ValueError("Missing reservation")

    @asynccontextmanager
    async def reserve(self, client, model, tokens, *, pending=False, usage: list[MinuteUsage] | None = None):
        if type(tokens) is not int or tokens < 0:
            raise ValueError("Expected nonnegative integer tokens")
        key = uuid4().hex
        try:
            decision = await _drain(
                self._transaction, self._reserve, key, client, model, tokens, pending, usage
            )
        except asyncio.CancelledError:
            await _drain(self._transaction, _remove, key)
            raise
        if not decision.accepted:
            yield decision, None
            return
        try:
            await anyio.lowlevel.checkpoint_if_cancelled()
            yield decision, key
            if pending:
                await _drain(self._transaction, self._commit, key)
                await anyio.lowlevel.checkpoint_if_cancelled()
        except BaseException:
            await _drain(self._transaction, _remove, key)
            raise

    async def settle(self, key, actual):
        if type(actual) is not int or actual < 0:
            raise ValueError("Expected nonnegative integer tokens")
        # Expired rows may already be gone. Never restart the minute.
        await _drain(self._transaction, _replace, key, actual)


def _remove(db, key):
    db.execute("DELETE FROM minute_calls WHERE id=?", (key,))


def _replace(db, key, actual):
    db.execute("UPDATE minute_calls SET tokens=? WHERE id=?", (str(actual), key))
