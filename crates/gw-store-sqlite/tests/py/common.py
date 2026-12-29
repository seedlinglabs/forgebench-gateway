"""Both languages behind one command set. Commands and answers are JSON values."""

import asyncio
import json
import os
import sqlite3
import subprocess
from contextlib import closing
from functools import partial
from pathlib import Path
from time import time

from forgebench_gateway.gateway_core import (
    budget_policy, calendar_budgets, reconcile_budget, reconcile_policy,
)
from forgebench_gateway.gateway_core.budget import BudgetConflict, BudgetExceeded, Hold
from forgebench_gateway.gateway_core.budget_evidence import Capture
from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.gateway_core.sqlite_budget import SQLiteBudgetGroup
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys

DRIVE = os.environ.get("DRIVE", "/target/debug/examples/store_sqlite_drive")
NAMESPACES = {"client": "standalone-policy-client", "team": "standalone-policy-team"}


class Rust:
    name = "rust"

    def __init__(self, env=None):
        self.process = subprocess.Popen(
            [DRIVE, "serve"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
            env={**os.environ, **(env or {})},
        )

    def do(self, command, path, **fields):
        self.send(command, path, **fields)
        return self.receive()

    def send(self, command, path, **fields):
        self.process.stdin.write(json.dumps({"do": command, "path": str(path), **fields}) + "\n")
        self.process.stdin.flush()

    def receive(self):
        line = self.process.stdout.readline()
        if not line:
            raise EOFError(f"driver exited with {self.process.wait()}")
        return json.loads(line)

    def close(self):
        self.process.stdin.close()
        self.process.wait()
        self.process.stdout.close()


def scopes(path, caps, timestamp=None):
    """The same order as budget_policy._ClientBudgets."""
    timestamp = time() if timestamp is None else timestamp
    found = []
    for cap in caps:
        kind, owner = cap["scope"].split(":", 1)
        for bound, period in (("daily", "day"), ("monthly", "month")):
            if cap.get(bound) is not None:
                calendar = calendar_budgets.CalendarBudgets(
                    path, {owner: int(cap[bound])}, period=period, namespace=NAMESPACES[kind])
                found.append((bound, calendar.at(owner, timestamp)))
    return found


def _sorted(values):
    return None if values is None else sorted(values)


def _info(info):
    return info and {
        "key_id": info.key_id, "client": info.access.client_id, "models": _sorted(info.access.models),
        "operations": _sorted(info.access.operations), "expires": info.access.expires_at, "blocked": info.blocked,
    }


class Python:
    name = "python"

    def __init__(self):
        self.loop = asyncio.new_event_loop()
        self.keys, self.ledgers = {}, {}

    def close(self):
        self.loop.run_until_complete(self.loop.shutdown_default_executor())
        self.loop.close()

    def do(self, command, path, **fields):
        # A lookup has one error, like StoreError. Management tells a bad request apart.
        manages = str(path) in self.keys and command != "lookup_active"
        invalid = "invalid" if manages or command == "keys_open" else "unavailable"
        try:
            return self.loop.run_until_complete(self._do(command, Path(path), fields))
        except BudgetExceeded:
            return {"error": "exceeded"}
        except BudgetConflict:
            return {"error": "conflict"}
        except KeyError:
            return {"error": "missing"}
        except ValueError:
            return {"error": invalid}
        except (OSError, sqlite3.Error, TypeError):
            return {"error": "unavailable"}

    async def _do(self, command, path, v):
        if command == "keys_open":
            self.keys[str(path)] = SQLiteClientKeys(path, create=v.get("create", False))
            return True
        if command == "prepare":
            self.ledgers[str(path)] = budget_policy.prepare_budget_db(path, expected_id=v.get("pin"))
            return self.ledgers[str(path)]
        if command == "provision":
            return budget_policy.provision_budget_db(path)
        if command in ("pending", "inspect", "apply"):
            return self._reconcile(reconcile_policy, command, {"path": str(path)}, v)
        if command in ("inspect_scope", "inspect_scope_attempt", "apply_scope"):
            fields = {"path": str(path), "scope": v["scope"], "limit": int(v["cap"])}
            fields_v = {k: x for k, x in v.items() if k not in ("scope", "cap")}
            return self._reconcile(reconcile_budget, command.split("_")[0], fields, fields_v)
        if str(path) in self.ledgers:
            return await self._money(command, path, v)
        return await self._keys(command, self.keys[str(path)], v)

    @staticmethod
    def _reconcile(module, command, data, v):
        data |= {k: (int(x) if k in ("estimate", "actual") else x) for k, x in v.items()}
        if command == "apply":
            data["reference"] = "record-1"
        result = module._reconcile(command, data)
        for record in result.get("records", ()):
            record["estimate"] = str(record["estimate"])
        if "held" in result:
            result["held"] = str(result["held"])
        return result

    async def _money(self, command, path, v):
        chosen = scopes(path, v["caps"])
        capture = None
        if command == "note":
            capture = Capture(v["attempt"], v["provider"], sends=1, request_id=v["id"])
        group = SQLiteBudgetGroup([s for _, s in chosen], evidence=capture, ledger_id=self.ledgers[str(path)])
        if command == "balances":
            return [[bound, *map(str, (s.limit, s.committed, s.held, s.remaining))]
                    for (bound, _), s in zip(chosen, await group.snapshots())]
        hold = Hold(v["attempt"], int(v["estimate"]))

        def note(step, db):
            db.execute("CREATE TABLE IF NOT EXISTS test_operations (attempt TEXT, step TEXT)")
            db.execute("INSERT INTO test_operations VALUES (?, ?)", (hold.attempt, step))
            return v["works"]

        if command == "reserve":
            return await group.reserve(hold)
        if command == "settle":
            return await group.settle(hold, int(v["actual"]))
        if command == "note":
            return await group.settle(hold, None)
        if command == "reserve_operation":
            return await group.reserve_operation(hold, create=partial(note, "create"), abort=partial(note, "abort"))
        if command == "settle_operation":
            return await group.settle_operation(hold, int(v["actual"]), finish=partial(note, "finish"))
        raise AssertionError(command)

    async def _keys(self, command, keys, v):
        def access():
            operations = v.get("operations")
            return ClientAccess(v["client"], frozenset(v["models"]),
                                None if operations is None else frozenset(operations), v.get("expires"))

        if command == "lookup":
            found = await keys.lookup(bytes.fromhex(v["digest"]))
            return found and {"client": found.client_id, "models": _sorted(found.models),
                              "operations": _sorted(found.operations), "expires": found.expires_at}
        if command == "lookup_active":
            return _info(await keys.lookup_active(bytes.fromhex(v["digest"])))
        if command == "register":
            return keys.register(v["key"], access())
        if command == "update":
            return keys.update(v["key_id"], access())
        if command == "rotate":
            return keys.rotate(v["key"], v["new"])
        if command == "rotate_id":
            return keys.rotate_id(v["key_id"], v["new"])
        if command == "revoke":
            return keys.revoke(v["key"])
        if command == "revoke_id":
            return keys.revoke_id(v["key_id"])
        if command == "block":
            return keys.set_blocked(v["key_id"], v["blocked"])
        if command == "block_key":
            return (keys.block if v["blocked"] else keys.unblock)(v["key"])
        if command == "describe":
            return _info(keys.describe(v["key_id"]))
        if command == "keys":
            return [_info(info) for info in keys.keys()]
        raise AssertionError(command)


def sql(path, *statements):
    with closing(sqlite3.connect(path, timeout=5)) as db, db:
        return [db.execute(*(s if isinstance(s, tuple) else (s,))).fetchall() for s in statements][-1]


def dump(path):
    """All rows and the schema text without its line breaks. The ledger's own ID differs between twins."""
    with closing(sqlite3.connect(path)) as db:
        schema = db.execute("SELECT type, name, sql FROM sqlite_master ORDER BY name").fetchall()
        schema = [(kind, name, text and " ".join(text.split())) for kind, name, text in schema]
        return schema, {
            name: sorted(map(repr, db.execute(f"SELECT * FROM {name}")))
            for kind, name, _ in schema if kind == "table" and name != "budget_ledger"
        }


def check_model(path, logs, *, finished=True):
    """Recompute every balance from the logs alone, without gateway code."""
    held, spent, terms, unsure = {}, {}, {}, set()
    answers = {}
    for log in logs:
        for line in Path(log).read_text().splitlines():
            entry = json.loads(line)
            answer = entry["answer"]
            key = answer if isinstance(answer, bool) else answer["error"]
            answers[entry["op"], key] = answers.get((entry["op"], key), 0) + 1
            attempt = entry["attempt"]
            if entry["op"] == "reserve":
                if answer is True:
                    terms[attempt] = entry["scopes"], int(entry["estimate"])
                elif key == "unavailable":
                    unsure.add(attempt)
            elif answer is True:
                spent[attempt] = int(entry["actual"])
            else:
                unsure.add(attempt)
    rows = {}
    with closing(sqlite3.connect(path)) as db:
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        for scope, attempt, estimate, actual in db.execute("SELECT scope, attempt, estimate, actual FROM budget_attempts"):
            _, namespace, owner, period, _ = json.loads(scope)
            owner = ("client:" if namespace.endswith("client") else "team:") + owner
            rows.setdefault(attempt, []).append((owner, scope, estimate, actual))
        balances = {s: (int(c), int(b)) for s, c, b in db.execute("SELECT scope, cap, balance FROM budget_scopes")}
    for attempt, (owners, estimate) in terms.items():
        found = rows.get(attempt)
        assert found, ("lost hold", attempt)
        assert {r[0] for r in found} == set(owners), (attempt, found, owners)
        for _, _, e, a in found:
            assert e == str(estimate), (attempt, found)
            if attempt not in unsure and (finished or attempt in spent):
                assert a == (str(spent[attempt]) if attempt in spent else None), (attempt, a, spent.get(attempt))
    extra = rows.keys() - terms.keys()
    assert not (finished and extra - unsure), ("unknown holds", len(extra - unsure))
    used = {}
    for found in rows.values():
        assert len({(e, a) for _, _, e, a in found}) == 1, ("torn", found)
        for _, scope, e, a in found:
            used[scope] = used.get(scope, 0) + int(e if a is None else a)
    for scope, (cap, balance) in balances.items():
        assert cap - used.get(scope, 0) == balance, (scope, cap, used.get(scope), balance)
    return {"attempts": len(rows), "settled": len(spent), "unsure": len(unsure),
            "answers": {f"{op}:{k}": n for (op, k), n in sorted(answers.items(), key=str)}}
