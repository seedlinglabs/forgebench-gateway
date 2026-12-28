"""Run scenarios through the real Python gateway and print what each left in its ledger.

    python3 points.py STORE [REDIS_URL] < scenarios.json

A scenario names a route, the provider's answer and one trouble. tests/points.rs runs the same
list. See `Scenario` there for the fields.
"""

import asyncio
import json
import os
import sqlite3
import sys
import tempfile
from pathlib import Path

for name in [n for n in os.environ if n.startswith(("FORGEBENCH_", "GATEWAY_")) or n.lower().endswith("_proxy")]:
    del os.environ[name]

import httpx

from forgebench_gateway import standalone_concurrency, standalone_minute_limits
from forgebench_gateway.gateway_core import settlement, sqlite_budget, sqlite_idempotency, sqlite_rate_limit, valkey_budget
from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.gateway_core.budget import BudgetConflict
from forgebench_gateway.gateway_core.errors import GatewayError, LimitExceeded
from forgebench_gateway.gateway_core.policy import load_policy
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.standalone import create_app

KEY = "synthetic-client-key-000000"
NAMESPACE = "gw-attempts-python"
FAILURES = {
    "connect": httpx.ConnectError("Connection refused"), "write": httpx.WriteError("Broken pipe"),
    "read": httpx.ReadError("Connection reset"),
}


class Trouble:
    """The one thing that goes wrong now."""

    name = None


trouble = Trouble()


def down():
    # What each store raises when its database or server is away.
    error = sqlite3.OperationalError("database is locked")
    error.sqlite_errorcode = sqlite3.SQLITE_BUSY
    return error


def patch(owner, method, before, after, error=down):
    original = getattr(owner, method)

    async def wrapped(self, *args, **kwargs):
        settles_nothing = method == "settle" and args[-1] is None
        if trouble.name == before and not settles_nothing:
            raise error()
        if trouble.name == "settle-slow" and method == "settle" and not settles_nothing:
            # Slower than any patience, however slow the machine is: it goes on after the first look at the ledger.
            while trouble.name == "settle-slow":
                await asyncio.sleep(0.005)
        if trouble.name == "settle-refused" and method == "settle" and not settles_nothing:
            raise BudgetConflict
        result = await original(self, *args, **kwargs)
        if trouble.name == after and not settles_nothing:
            raise error()
        return result

    setattr(owner, method, wrapped)


def unavailable():
    return settlement.BudgetUnavailable(503, "Gateway budget unavailable")


patch(sqlite_budget.SQLiteBudgetGroup, "reserve", "reserve-down", "reserve-lost")
patch(sqlite_budget.SQLiteBudgetGroup, "settle", "settle-down", "settle-lost")
patch(valkey_budget.ValkeyCalendarBudget, "reserve", "reserve-down", "reserve-lost", unavailable)
patch(valkey_budget.ValkeyCalendarBudget, "settle", "settle-down", "settle-lost", unavailable)

transaction = sqlite_rate_limit.SQLiteMinutes._transaction
commit = sqlite_rate_limit.SQLiteMinutes._commit


def minute_transaction(self, work, *args):
    if (trouble.name == "minute-hold" and getattr(work, "__name__", "") == "_reserve") or (
        trouble.name == "minute-commit" and getattr(work, "__name__", "") == "_commit"
    ) or (trouble.name == "minute-settle" and getattr(work, "__name__", "") == "_replace"):
        raise GatewayError(503, "Gateway rate limit unavailable")
    return transaction(self, work, *args)


sqlite_rate_limit.SQLiteMinutes._transaction = minute_transaction
acquire = standalone_concurrency.ConcurrencyLimits.acquire


async def acquire_slot(self, access):
    if trouble.name == "slot-full":
        raise LimitExceeded("Gateway concurrency limit exceeded")
    if trouble.name == "slot-down":
        raise GatewayError(503, "Gateway concurrency unavailable")
    return await acquire(self, access)


standalone_concurrency.ConcurrencyLimits.acquire = acquire_slot
claim = sqlite_idempotency.SQLiteIdempotencyStore.claim


async def claim_key(self, *args):
    if trouble.name == "claim":
        raise sqlite_idempotency.StorageError
    return await claim(self, *args)


sqlite_idempotency.SQLiteIdempotencyStore.claim = claim_key


class Ledger:
    def __init__(self, root, url):
        self.path, self.url, self.known = root / "spend.db", url, set()

    async def rows(self, *, peek=False):
        """Attempts since the last call: [held, charged or None, note or None]."""
        if self.url is None:
            db = sqlite3.connect(self.path)
            found = db.execute(
                "SELECT attempt, max(estimate), max(actual) FROM budget_attempts GROUP BY attempt ORDER BY max(rowid)"
            ).fetchall()
            try:
                notes = {a: f"{p}:{r}" for a, p, r in db.execute("SELECT attempt, provider, request_id FROM budget_requests")}
            except sqlite3.OperationalError:
                notes = {}
            db.close()
        else:
            from redis.asyncio import Redis

            client = Redis.from_url(self.url)
            found, notes = [], {}
            async for key in client.scan_iter(f"{NAMESPACE}*"):
                table = await client.hgetall(key)
                for field, value in table.items():
                    if field.startswith(b"a:"):
                        actual, estimate, _ = value.split(b":", 2)
                        found.append((field[2:].decode(), int(estimate), int(actual) if actual else None))
                    elif field.startswith(b"r:"):
                        notes[field[2:].decode().removeprefix("a:")] = value.decode()
            await client.aclose()
        new = [row for row in found if row[0] not in self.known]
        if not peek:
            self.known.update(row[0] for row in new)
        return [[int(held), None if actual is None else int(actual), notes.get(a)] for a, held, actual in new]


async def main():
    store, url = sys.argv[1], (sys.argv[2] if len(sys.argv) > 2 else None)
    scenarios = json.load(sys.stdin)
    current = {}

    async def provider(request):
        await request.aread()
        scenario = current["scenario"]
        current["sends"] += 1
        if (fail := scenario["fail"]) is not None:
            raise FAILURES[fail]

        async def chunks():
            for chunk in scenario["chunks"]:
                yield chunk.encode()
            if scenario["last"] == "cut":
                raise httpx.RemoteProtocolError("peer closed connection without sending complete message body")
            if scenario["last"] == "hang":
                current["left"].set()
                await asyncio.Event().wait()

        return httpx.Response(scenario["status"], headers=scenario["headers"], content=chunks())

    with tempfile.TemporaryDirectory() as directory:
        root = Path(directory).resolve()
        os.chmod(root, 0o700)
        SQLiteClientKeys(root / "keys.db").register(KEY, ClientAccess("a", frozenset({"chat", "messages"}), None))
        rate = {"text": {"input_per_token": 3, "output_per_token": 15}}
        policy = {
            "version": 1, "key_db": str(root / "keys.db"), "client_budgets": {"a": {"daily": 10**12, "monthly": 10**13}},
            "client_limits": {"a": {"rpm": 10**6, "tpm": 10**12}}, "client_limits_db": str(root / "minutes.db"),
            "idempotency_db": str(root / "replay.db"), "client_concurrency": {"a": 5},
            "model_prices": {"openai": {"gpt-4o-mini": rate}, "anthropic": {"claude-sonnet-4-5": rate}},
        }
        settings = {
            "FORGEBENCH_GATEWAY_MODELS": json.dumps(
                {"chat": "openai/gpt-4o-mini", "messages": "anthropic/claude-sonnet-4-5"}
            ),
            "OPENAI_API_KEY": "synthetic-openai-key", "ANTHROPIC_API_KEY": "synthetic-anthropic-key",
            "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S": "2",
        }
        if url is None:
            policy["budget_db"] = str(root / "spend.db")
        else:
            from datetime import datetime, timezone

            from redis.asyncio import Redis

            policy["valkey_budget_namespace"] = NAMESPACE
            settings["FORGEBENCH_GATEWAY_BUDGET_URL"] = url
            client = Redis.from_url(url)
            await valkey_budget.provision_month(client, NAMESPACE, datetime.now(timezone.utc).strftime("%Y-%m"))
            await client.aclose()
        file = root / "policy.json"
        file.write_text(json.dumps(policy))
        app = create_app(environ=settings, mock_provider=provider, **load_policy(file, environ=settings))
        ledger = Ledger(root, url)
        results = []
        async with app.router.lifespan_context(app):
            for number, scenario in enumerate(scenarios):
                left = asyncio.Event()
                current.update(scenario=scenario, left=left, sends=0)
                trouble.name = scenario["trouble"]
                if scenario["gone_first"]:
                    left.set()
                status, whole = await ask(app, scenario, left, number)
                waiting = settlement._waiting()
                if trouble.name not in ("settle-down", "settle-slow", "settle-lost"):
                    while waiting.tasks:  # Only a slow machine leaves any here.
                        await asyncio.sleep(0.005)
                before = await ledger.rows(peek=True)
                trouble.name = None
                waiting.nudge.set()
                while waiting.tasks:
                    await asyncio.sleep(0.01)
                waiting.nudge.clear()
                rows = await ledger.rows()
                results.append({"before": before, "rows": rows, "status": status, "whole": whole, "sends": current["sends"]})
        print(json.dumps(results))


async def ask(app, scenario, left, number):
    path = "/v1/chat/completions" if scenario["route"] == "chat" else "/v1/messages"
    body = scenario["body"].encode()
    scope = {
        "type": "http", "asgi": {"version": "3.0", "spec_version": "2.3"}, "http_version": "1.1", "method": "POST",
        "scheme": "http", "path": path, "raw_path": path.encode(), "query_string": b"", "root_path": "",
        "headers": [(b"host", b"gateway"), (b"content-type", b"application/json"),
                    (b"authorization", f"Bearer {KEY}".encode()), (b"idempotency-key", f"key-{number}".encode()),
                    (b"content-length", str(len(body)).encode())],
        "client": ("127.0.0.1", 1), "server": ("gateway", 80), "state": {},
    }
    inbox = [{"type": "http.request", "body": body, "more_body": False}]
    seen = {"status": None, "whole": False}

    async def receive():
        if inbox:
            return inbox.pop()
        await left.wait()
        return {"type": "http.disconnect"}

    async def send(message):
        if left.is_set():
            return
        if message["type"] == "http.response.start":
            seen["status"] = message["status"]
        else:
            seen["whole"] = not message.get("more_body", False)

    try:
        await asyncio.wait_for(app(scope, receive, send), 60)
    except TimeoutError:
        raise SystemExit("Timed out: " + scenario["name"]) from None
    except Exception:  # The server cuts the connection, or answers 500 if nothing was sent.
        seen["whole"] = False
    return seen["status"], seen["whole"]


asyncio.run(main())
