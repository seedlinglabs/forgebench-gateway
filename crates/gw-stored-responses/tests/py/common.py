"""The Python gateway's stored responses behind the command set of examples/stored_responses_drive.rs."""

import asyncio
import json
import os
import re
import shutil
import sqlite3
import subprocess
from contextlib import closing
from hashlib import sha256
from pathlib import Path

import httpx
from starlette.requests import Request

from forgebench_gateway.gateway_core import budget_evidence, budget_policy
from forgebench_gateway.gateway_core.access_policy import AccessPolicy
from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.gateway_core.text_pricing import TextRates
from forgebench_gateway.providers import standalone_stored, stored_responses
from forgebench_gateway.providers.native import Target
from forgebench_gateway.standalone_minute_limits import ClientMinutes, MinuteHeaders, MinuteLimitExceeded, _minute_headers

DRIVE = os.environ.get("DRIVE", "/target/debug/examples/stored_responses_drive")


def run_sql(path, statements):
    if statements:
        with closing(sqlite3.connect(path, timeout=5)) as db, db:
            for text in statements:
                db.execute(text)


def rows_of(path, text):
    with closing(sqlite3.connect(path)) as db:
        return db.execute(text).fetchall()


class Rust:
    name = "rust"

    def __init__(self, env=None, stderr=subprocess.DEVNULL):
        self.process = subprocess.Popen([DRIVE], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                                        stderr=stderr, env={**os.environ, **(env or {})})

    def do(self, **command):
        self.process.stdin.write(json.dumps(command) + "\n")
        self.process.stdin.flush()
        line = self.process.stdout.readline()
        if not line:
            raise EOFError(f"driver exited with {self.process.wait()}")
        return json.loads(line)

    def close(self):
        self.process.stdin.close()
        self.process.wait()
        self.process.stdout.close()


class _Body(httpx.AsyncByteStream):
    def __init__(self, raw, cut):
        self.raw, self.cut = raw, cut

    async def __aiter__(self):
        half = len(self.raw.decode()) // 2 if self.raw.isascii() else 0
        for part in (self.raw[:half], self.raw[half:]):
            if part:
                yield part
        if self.cut:
            raise httpx.ReadError("cut")


class _Transport:
    """Plays the script of the side that is being called."""

    side = None

    def __init__(self, **options):
        assert options == {"trust_env": False, "retries": 0}

    async def handle_async_request(self, request):
        side = self.side
        headers = sorted([k.lower(), v] for k, v in request.headers.items()
                         if k.lower() not in ("host", "content-length"))
        line = [request.method, str(request.url), headers, request.content.decode()]
        reply = side.script
        if reply.get("fail") == "connect":
            raise httpx.ConnectError("no")
        side.sent.append(line)
        during = reply.get("during", {})
        run_sql(side.keys_path, during.get("keys", []))
        run_sql(side.path, during.get("ledger", []))
        if reply.get("fail") == "read":
            raise httpx.ReadError("no")
        return httpx.Response(reply["status"], headers=reply["headers"],
                              stream=_Body(reply["body"].encode(), reply.get("fail") == "cut"))

    async def aclose(self):
        pass


stored_responses.httpx = type("Httpx", (), {**vars(httpx), "AsyncHTTPTransport": _Transport})


class Python:
    name = "python"

    def __init__(self):
        self.loop = asyncio.new_event_loop()
        self.script = {}
        self.sent = []

    def do(self, do, **command):
        if do == "open":
            return self.open(**command)
        _Transport.side = self
        return self.loop.run_until_complete(self.call(**command))

    def open(self, path, ledger_id, key, keys_db, routes, clients, teams, membership, team_models, team_operations,
             tool_aliases, limits, log=None):
        self.path, self.keys_path = path, keys_db
        self.registry = SQLiteClientKeys(keys_db, create=False)
        prices = {}
        for route in routes.values():
            for model in (route["model"], *route["snapshots"]):
                prices["openai", model] = TextRates(route["input"], route["output"])
        restricted = team_models is not None or team_operations is not None
        frozen = lambda grants: None if grants is None else {k: frozenset(v) for k, v in grants.items()}
        policy = AccessPolicy(membership if restricted else None, frozen(team_models), frozen(team_operations), {})
        admit = object()
        try:
            managed = standalone_stored.ManagedResponses(
                {alias: {"cached_input_per_token": r["cached"], "snapshots": r["snapshots"],
                         "retain_encrypted_text": r["retain"]} for alias, r in routes.items()},
                path=Path(path), ledger_id=ledger_id, clients=clients, teams=teams, membership=membership,
                prices=prices, registry=self.registry, admit=admit, team_grants=restricted,
                environ={"FORGEBENCH_STORED_RESPONSES_KEY": key},
            )
        except (ValueError, sqlite3.Error) as error:
            return {"error": str(error)}

        def model_allowed(access, alias):
            return alias not in tool_aliases and policy.model_allowed(access, alias)

        def allowed(access, alias, endpoint):
            return policy.member_refusal(access, endpoint) is None and model_allowed(access, alias)

        self.allowed = allowed
        minutes = limits and ClientMinutes.configure(
            clients={k: MinuteLimiter(**v) for k, v in limits.items()}, client_models=None, teams=None,
            team_models=None, membership={})
        self.serving = managed.bind(
            {alias: Target("openai", r["model"], r["key"], timeout=30.0) for alias, r in routes.items()}, {},
            self.registry, admit, membership if restricted else {}, model_allowed,
            minutes.reserve if minutes else None, provider_keys=set())
        return True

    async def call(self, method, headers, query, body, bearer, reply, handle=""):
        self.script, self.sent = reply, []
        digest = sha256(bearer.encode()).digest()
        access = await self.registry.lookup(digest)
        if access is None:
            return {"status": 401, "sent": []}
        raw = body.encode()

        async def receive():
            return {"type": "http.request", "body": raw, "more_body": False}

        request = Request({
            "type": "http", "method": method, "path": "/", "query_string": (query or "").encode(),
            "headers": [(b"authorization", b"Bearer " + bearer.encode())]
            + [(k.lower().encode(), v.encode()) for k, v in headers],
        }, receive)
        request.state.credential_digest = digest
        windows = MinuteHeaders()
        token = _minute_headers.set(windows)
        try:
            # serve_stored and invoke in standalone.py
            if method == "POST":
                try:
                    value = stored_responses.decode_object(raw)
                except (ValueError, RecursionError):
                    return {"status": 400, "sent": []}
                with budget_evidence.capture():
                    checks = self.serving.checks(request, value["model"], self.allowed)
                    response = await self.serving.create(request, access, value, continuation=checks)
            else:
                response = await self.serving.access(request, access, handle)
        except GatewayError as error:
            response = standalone_stored.failure(error.status_code or 503)
            if isinstance(error, MinuteLimitExceeded) and error.retry_after is not None:
                response.headers["Retry-After"] = error.retry_after
        finally:
            _minute_headers.reset(token)
        if windows.windows:
            windows.apply(response)
        found = sorted([k, v] for k, v in response.headers.items() if k != "content-length")
        return {"status": response.status_code, "headers": found, "body": response.body.decode(), "sent": self.sent}

    def close(self):
        self.loop.run_until_complete(self.loop.shutdown_default_executor())
        self.loop.close()


def dump(path, cipher):
    """Everything in the ledger, with random names replaced by their order."""
    with closing(sqlite3.connect(path)) as db:
        rows = lambda text: db.execute(text).fetchall()
        attempts = {a: f"A{n}" for n, (a,) in enumerate(rows("SELECT attempt FROM budget_groups ORDER BY rowid"))}
        found = {
            "scopes": sorted(rows("SELECT scope, cap, balance FROM budget_scopes")),
            "attempts": sorted((attempts[a], *rest) for a, *rest in rows(
                "SELECT attempt, scope, estimate, actual, kind FROM budget_attempts")),
            "groups": [(attempts[a], *rest) for a, *rest in rows(
                "SELECT attempt, estimate, scopes FROM budget_groups ORDER BY rowid")],
            "schema": sorted(rows("SELECT name, sql FROM sqlite_master WHERE sql IS NOT NULL AND name LIKE 'response%'")),
        }
        if rows("SELECT 1 FROM sqlite_master WHERE name='budget_requests'"):
            found["requests"] = sorted((attempts[a], *rest) for a, *rest in rows(
                "SELECT attempt, provider, request_id FROM budget_requests"))
        objects = []
        for attempt, digest, owner, binding, expires, state, envelope in rows("SELECT * FROM response_objects"):
            text = None
            if envelope is not None:
                try:
                    text = json.loads(cipher.decrypt(envelope))
                except Exception as error:  # noqa: BLE001 - The test damaged it.
                    text = type(error).__name__
                else:
                    text = [text[1] == attempt, text[2] == digest, text[3] == owner, text[4] == binding,
                            # An envelope moved here from another row only fits if both were made in the same second.
                            text[5] == expires if text[1] == attempt else None, *text[6:]]
            objects.append((attempts[attempt], owner, binding, state, text))
        found["objects"] = sorted(objects, key=str)
        assert rows("PRAGMA integrity_check") == [("ok",)]
        return json.loads(json.dumps(found))


KEYS = {  # bearer: client, models, operations
    "client-key-one": ("a", ["mini", "five", "plain", "tooled"], None),
    "client-key-two": ("a", ["mini", "five", "plain"], None),
    "client-key-three": ("b", ["mini", "five", "plain"], None),
    "client-key-four": ("a", ["mini", "five"], ["/v1/responses"]),
    "client-key-five": ("c", ["mini", "plain", "ghost"], ["/v1/responses", "/v1/responses/{response_id}"]),
    "client-key-six": ("poor", ["mini", "five"], None),
}
LEDGER_KEY = "bGVkZ2VyLWtleS1mb3ItdGVzdHMtb25seS0wMTIzNDU="
PROVIDER_KEY = "provider-key-1234567890"


def config(folder, ledger_id, **changes):
    route = lambda model, retain, snapshots=(): {
        "model": model, "input": 3, "cached": 1, "output": 11, "snapshots": list(snapshots), "retain": retain,
        "key": PROVIDER_KEY}
    return {
        "path": str(folder / "ledger" / "spend.db"), "keys_db": str(folder / "keys" / "keys.db"),
        "ledger_id": ledger_id, "key": LEDGER_KEY,
        "routes": {"mini": route("gpt-4.1-mini", True, ["gpt-4.1-mini-2025-04-14"]),
                   "five": route("gpt-5-mini", False, ["gpt-5-mini-2025-08-07"]),
                   "plain": route("gpt-4.1", False), "tooled": route("gpt-4.1", True)},
        "clients": {"a": {"daily": 200_000, "monthly": 9_000_000}, "b": {"daily": 500_000}, "poor": {"daily": 700}},
        "teams": {}, "membership": {}, "team_models": None, "team_operations": None, "tool_aliases": ["tooled"],
        "limits": None, **changes,
    }


def template(folder):
    """A fresh ledger and key registry. Copies share the ledger ID and key IDs."""
    for name in ("ledger", "keys"):
        (folder / name).mkdir(mode=0o700, parents=True)
    ledger_id = budget_policy.provision_budget_db(folder / "ledger" / "spend.db")
    registry = SQLiteClientKeys(folder / "keys" / "keys.db")
    ids = {}
    for bearer, (client, models, operations) in KEYS.items():
        ids[bearer] = registry.register(bearer, ClientAccess(
            client, frozenset(models), None if operations is None else frozenset(operations)))
    return ledger_id, ids


def copy(source, target):
    if target.exists():
        shutil.rmtree(target)
    shutil.copytree(source, target)
    for path in (target, *target.rglob("*")):
        path.chmod(0o700 if path.is_dir() else 0o600)


HANDLE = re.compile(r"resp_fb_[0-9a-f]{64}")
