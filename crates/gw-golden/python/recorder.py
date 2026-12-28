"""Record what the Python gateway does with one request, as a golden case.

The recorder builds the real application, answers its provider calls from a
script, and writes down every value that crosses a boundary. It never opens a
socket. Import this module before forgebench_gateway: it fixes the clock and
the identifiers that the package reads at import time.
"""

import asyncio
import base64
import hashlib
import json
import os
import random
import re
import sqlite3
import sys
import tempfile
import time
import uuid
from collections import OrderedDict
from dataclasses import asdict, dataclass, field, is_dataclass, replace
from decimal import Decimal
from pathlib import Path

NOW = 1797336000  # 2026-12-15T12:00:00Z
TOKEN = "golden-gateway-token"
CLIENT_KEY = "golden-client-key"
STATE = "${STATE}"
INLINE_LIMIT = 4096
BOUNDARY = "golden-boundary"

for _name in [n for n in os.environ if n.startswith(("FORGEBENCH_", "VOICE_", "GATEWAY_")) or n.lower().endswith("_proxy")]:
    del os.environ[_name]

_counter = 0
_real_uuid4 = uuid.uuid4
_real_time = time.time


def _uuid4():
    """Count up, in a shape no real identifier has, so the output can be searched for it."""
    global _counter
    _counter += 1
    return uuid.UUID(f"{_counter:08x}601d46018601d60600000000")


time.time = lambda: float(NOW)
uuid.uuid4 = _uuid4

import httpx  # noqa: E402

import forgebench_gateway  # noqa: E402
from forgebench_gateway.gateway_core import budget_policy, sqlite_budget, sqlite_client_keys  # noqa: E402
from forgebench_gateway.gateway_core.client_keys import ClientAccess  # noqa: E402
from forgebench_gateway.gateway_core.policy import load_policy  # noqa: E402
from forgebench_gateway.providers import execution, native, unit_execution  # noqa: E402
from forgebench_gateway.standalone import create_app  # noqa: E402

# Ledger rows outlive a case, so their identifiers must differ between cases.
for _module in (budget_policy, sqlite_budget, sqlite_client_keys):
    _module.uuid4 = _real_uuid4

PACKAGE = Path(forgebench_gateway.__file__).parent
OPERATIONS = {
    "/v1/chat/completions": "chat", "/v1/messages": "messages",
    "/v1/messages/count_tokens": "count_tokens", "/v1/responses": "responses",
    "/v1/responses/input_tokens": "input_tokens", "/v1/responses/compact": "compact",
    "/v1/embeddings": "embeddings", "/v1/rerank": "rerank", "/v1/moderations": "moderations",
    "/v1/ocr": "ocr", "/v1/audio/speech": "speech", "/v1/audio/transcriptions": "transcriptions",
    "/v1/audio/translations": "translations", "/v1/images/generations": "image_generations",
    "/v1/images/edits": "image_edits", "/v1beta/interactions": "interactions",
}


def source_files(package=PACKAGE):
    return sorted(p for p in package.rglob("*") if p.suffix in (".py", ".json") and "__pycache__" not in p.parts)


def source_digest(package=PACKAGE):
    """SHA-256 over the relative path, length and content of every source and catalog file."""
    digest = hashlib.sha256()
    for path in source_files(package):
        data = path.read_bytes()
        digest.update(f"{path.relative_to(package).as_posix()}\0{len(data)}\0".encode())
        digest.update(data)
    return digest.hexdigest()


# --- what a case is made of ------------------------------------------------------------------


@dataclass
class Reply:
    """One scripted provider answer. ``end`` says how the body stops.

    clean, cut (connection lost after the chunks) or idle (nothing more arrives).
    Set ``fail`` to answer with no response at all: connect, connect_timeout, read,
    read_timeout or write.
    """

    chunks: list = field(default_factory=list)
    status: int = 200
    headers: list = field(default_factory=lambda: [("content-type", "application/json")])
    end: str = "clean"
    fail: str | None = None


@dataclass
class Case:
    id: str
    env: dict
    path: str
    body: bytes
    replies: list
    headers: list = field(default_factory=lambda: [("content-type", "application/json")])
    # policy: SQLite budget and prices. hooks: admission observed, no price. none: no admission.
    accounting: str = "policy"
    policy: dict = field(default_factory=dict)  # merged over the default policy
    operations: tuple | None = None  # endpoint grants of the client key, None for all ordinary ones
    method: str = "POST"
    note: str = ""
    # Hold the most a call can cost, as a policy without reserve_max_output does.
    strict: bool = False


_FAILURES = {
    "connect": httpx.ConnectError("Connection refused"),
    "connect_timeout": httpx.ConnectTimeout("Connect timed out"),
    "read": httpx.ReadError("Connection reset"),
    "read_timeout": httpx.ReadTimeout("Read timed out"),
    "write": httpx.WriteError("Broken pipe"),
}


class Script:
    """Answer provider calls in order and keep what each one carried."""

    def __init__(self, replies):
        self.replies = replies
        self.seen = []

    async def __call__(self, request):
        body = await request.aread()
        index = len(self.seen)
        self.seen.append((request.method, str(request.url), request.headers.raw, body))
        if index >= len(self.replies):
            raise RuntimeError(f"unscripted provider call {index + 1} to {request.url}")
        reply = self.replies[index]
        if reply.fail:
            error = _FAILURES[reply.fail]
            trace = request.extensions.get("trace")
            if trace is not None and reply.fail.startswith("connect"):
                # What httpcore reports for a failed connection. Replicas need it as proof.
                await trace("connection.connect_tcp.started", {})
                await trace("connection.connect_tcp.failed", {"exception": error})
            raise type(error)(str(error), request=request)

        async def chunks():
            for chunk in reply.chunks:
                yield chunk
            if reply.end == "cut":
                raise httpx.RemoteProtocolError("peer closed connection without sending complete message body")
            if reply.end == "idle":
                await asyncio.Event().wait()

        return httpx.Response(reply.status, headers=reply.headers, content=chunks())


# --- one application per configuration --------------------------------------------------------


class Money:
    """Wrap the admission hooks. Each admitted call becomes one attempt."""

    def __init__(self):
        self.attempts = []

    def wrap(self, hook):
        from forgebench_gateway.gateway_core.text_pricing import PricedTextFinish

        async def admit(*args):
            attempt = {"call": args[-1], "outcome": None}
            finish = None if hook is None else await hook(*args)
            self.attempts.append(attempt)

            async def observed(outcome):
                attempt["outcome"] = outcome
                if finish is not None:
                    await finish(outcome)

            return PricedTextFinish(observed) if hook is None or isinstance(finish, PricedTextFinish) else observed

        return admit


def default_policy(env, strict=False):
    prices = {}
    for route in json.loads(env["FORGEBENCH_GATEWAY_MODELS"]).values():
        targets = [route] if isinstance(route, str) else route if isinstance(route, list) else [route["model"]]
        for target in targets:
            family, _, model = target.partition("/")
            if isinstance(route, list):
                model = model.partition("/")[2]
            rate = {"text": {"input_per_token": 3, "output_per_token": 15}, "embeddings_input_per_token": 2}
            if not strict:
                rate["reserve_max_output"] = False
            if family in ("openai", "elevenlabs"):
                rate["speech_per_character"] = 7
            prices.setdefault(family, {})[model] = rate
    return {
        "version": 1, "key_db": f"{STATE}/keys.db", "budget_db": f"{STATE}/spend.db",
        "client_budgets": {"client-a": {"daily": 10**15}}, "model_prices": prices,
    }


class Host:
    """A running application. Cases with the same settings share it."""

    def __init__(self, env, policy, accounting, operations):
        self.script = None
        self.money = Money()
        self.policy = policy
        self.directory = None

        async def provider(request):
            return await self.script(request)

        if accounting == "policy":
            self.directory = tempfile.TemporaryDirectory(prefix="golden-")
            root = Path(self.directory.name).resolve()
            os.chmod(root, 0o700)
            keys = sqlite_client_keys.SQLiteClientKeys(root / "keys.db")
            keys.register(CLIENT_KEY, ClientAccess(
                "client-a", frozenset(json.loads(env["FORGEBENCH_GATEWAY_MODELS"])),
                None if operations is None else frozenset(operations),
            ))
            file = root / "policy.json"
            file.write_text(json.dumps(policy).replace(STATE, str(root)))
            settings = {k: v for k, v in env.items() if k != "FORGEBENCH_GATEWAY_TOKEN"}
            options = load_policy(file, environ=settings)
            for name in ("client_admit", "client_unit_admit"):
                if options.get(name) is not None:
                    options[name] = self.money.wrap(options[name])
            self.ledger = sqlite3.connect(root / "spend.db", isolation_level=None)
            self.app = create_app(environ=settings, mock_provider=provider, **options)
        elif accounting == "hooks":
            hook = self.money.wrap(None)
            self.app = create_app(environ=env, mock_provider=provider, admit=hook, unit_admit=hook)
        else:
            self.app = create_app(environ=env, mock_provider=provider)
        self.lifespan = self.app.router.lifespan_context(self.app)

    def charges(self):
        """Every attempt in the ledger, in the order they were reserved, as (held, charged)."""
        # One attempt has a row for each budget scope, all with the same amounts.
        rows = self.ledger.execute(
            "SELECT max(rowid) AS row, max(estimate), max(actual), count(DISTINCT estimate || '/' || ifnull(actual, '')) "
            "FROM budget_attempts GROUP BY attempt ORDER BY row"
        ).fetchall()
        if any(terms != 1 for *_, terms in rows):
            raise RuntimeError("Budget scopes disagree about one attempt")
        # Start the next case with an untouched budget. One huge bill would otherwise refuse it.
        for table in ("budget_attempts", "budget_groups", "budget_scopes"):
            self.ledger.execute(f"DELETE FROM {table}")
        return [(int(held), None if actual is None else int(actual)) for _, held, actual, _ in rows]

    async def close(self):
        await self.lifespan.__aexit__(None, None, None)
        if self.directory is not None:
            self.ledger.close()
            self.directory.cleanup()


class Recorder:
    def __init__(self, *, capacity=8):
        self.hosts = OrderedDict()
        self.capacity = capacity
        self.fresh = 0
        self.digest = source_digest()

    async def host(self, case):
        usual = default_policy(case.env, case.strict) if case.accounting == "policy" else None
        policy = None if usual is None else {**usual, **case.policy}
        plain = all(isinstance(r, str) for r in json.loads(case.env["FORGEBENCH_GATEWAY_MODELS"]).values())
        key = json.dumps([case.env, policy, case.accounting, case.operations], sort_keys=True)
        if policy != usual or not plain or "FORGEBENCH_GATEWAY_RPM" in case.env:
            self.fresh += 1  # Limits, pools and caches remember earlier requests.
            key += str(self.fresh)
        host = self.hosts.pop(key, None)
        if host is None:
            host = Host(case.env, policy, case.accounting, case.operations)
            await host.lifespan.__aenter__()
        self.hosts[key] = host
        while len(self.hosts) > self.capacity:
            _, old = self.hosts.popitem(last=False)
            await old.close()
        return host

    async def close(self):
        while self.hosts:
            await self.hosts.popitem()[1].close()

    async def _run(self, host, case, headers, replies):
        """One request. Returns the provider's calls, the response and the admitted attempts."""
        global _counter
        _counter = 0
        host.script = script = Script(replies)
        host.money.attempts = []
        response = await asyncio.wait_for(_request(host.app, case, headers), 5)
        charges = host.charges() if case.accounting == "policy" else [(None, None)] * len(host.money.attempts)
        if not charges:  # Calls that the provider doesn't charge for leave no row.
            charges = [(None, None)] * len(host.money.attempts)
        if len(charges) != len(host.money.attempts):
            raise RuntimeError(f"{case.id}: {len(charges)} ledger rows for {len(host.money.attempts)} attempts")
        attempts = [
            {"call": call_record(a["call"]), "held": held, "outcome": outcome_record(a["call"], a["outcome"]), "charged": charged}
            for a, (held, charged) in zip(host.money.attempts, charges)
        ]
        return script.seen, response, attempts

    async def record(self, case, *, check_splits=True):
        host = await self.host(case)
        credential = CLIENT_KEY if case.accounting == "policy" else TOKEN
        headers = list(case.headers)
        if not any(name in ("authorization", "x-api-key", "x-goog-api-key") for name, _ in headers):
            headers.append(("authorization", f"Bearer {credential}"))
        seen, response, attempts = await self._run(host, case, headers, case.replies)
        # Answers the gateway never asked for are left out.
        replies = case.replies[:len(seen)]
        last = attempts[-1] if attempts else {"call": None, "held": None, "outcome": None, "charged": None}
        record = {
            "id": case.id, "python": self.digest, "now": NOW, "env": case.env,
            "accounting": case.accounting, "policy": host.policy,
            "clients": [{
                "key": CLIENT_KEY, "client": "client-a", "models": sorted(json.loads(case.env["FORGEBENCH_GATEWAY_MODELS"])),
                "operations": None if case.operations is None else list(case.operations),
            }] if case.accounting == "policy" else [],
            "request": {"method": case.method, "path": case.path, "headers": headers, "body": case.body},
            "provider": [{"expect": expected(call), "reply": reply_record(reply)} for call, reply in zip(seen, replies)],
            "response": response, **last,
        }
        if len(attempts) > 1:
            record["attempts"] = attempts
        if check_splits and ("writes" in response or any(_streamed(r) for r in replies)):
            what = await self._depends_on_splits(case, headers, replies, response, attempts)
            if what:
                record["split_sensitive"] = what
        if case.note:
            record["note"] = case.note
        return record

    async def _depends_on_splits(self, case, headers, replies, response, attempts):
        """What changes in Python itself when the same bytes arrive in other pieces.

        "response", or "charge" if even the settlement does, or None.
        """
        def visible(response, attempts):
            outcomes = [a["outcome"] and [a["outcome"]["state"], a["outcome"]["status"]] for a in attempts]
            return response["status"], response.get("end"), response.get("body"), b"".join(response.get("writes", ())), outcomes

        def money(attempts):
            return [(a["outcome"] and a["outcome"]["proof"], a["charged"]) for a in attempts]

        different = None
        for seed in ("whole", "bytes", 1, 2, 3, 4):
            cut = [r if r.fail else replace(r, chunks=_cut(r.chunks, seed)) for r in replies]
            # Pools and limits remember the first run, so begin with a new application.
            _, other, money_again = await self._run(await self.host(case), case, headers, cut)
            if [(a["call"], a["held"]) for a in money_again] != [(a["call"], a["held"]) for a in attempts]:
                raise RuntimeError(f"{case.id}: admission depends on the provider's reply")
            if money(money_again) != money(attempts):
                return "charge"
            if visible(other, money_again) != visible(response, attempts):
                different = "response"
        return different


def _streamed(reply):
    mime = dict(reply.headers).get("content-type", "")
    return not reply.fail and mime.startswith(("text/event-stream", "application/vnd.amazon.eventstream"))


def _cut(chunks, seed):
    whole = b"".join(chunks)
    if seed == "bytes":
        return [whole[i:i + 1] for i in range(len(whole))]
    chance = random.Random(seed)
    places = [] if seed == "whole" else sorted(chance.sample(range(1, len(whole)), min(20, len(whole) - 1))) if len(whole) > 1 else []
    return [whole[a:b] for a, b in zip([0, *places], [*places, len(whole)]) if a < b]


async def _request(app, case, headers):
    path, _, query = case.path.partition("?")
    scope = {
        "type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1", "method": case.method,
        "scheme": "http", "path": path, "raw_path": path.encode(), "query_string": query.encode(), "root_path": "",
        "headers": [(b"host", b"gateway")] + [(n.encode(), v.encode("latin-1")) for n, v in headers]
        + [(b"content-length", str(len(case.body)).encode())],
        "client": ("127.0.0.1", 1), "server": ("gateway", 80), "state": {},
    }
    inbox = [{"type": "http.request", "body": case.body, "more_body": False}]
    status, sent, writes, done = None, [], [], False

    async def receive():
        if inbox:
            return inbox.pop()
        await asyncio.Event().wait()

    async def send(message):
        nonlocal status, sent, done
        if message["type"] == "http.response.start":
            status, sent = message["status"], message["headers"]
        elif message["type"] == "http.response.body":
            if message.get("body"):
                writes.append(bytes(message["body"]))
            done = not message.get("more_body", False)

    broken = None
    try:
        await app(scope, receive, send)
    except Exception as error:  # The server would cut the connection here.
        broken = type(error).__name__
        if status is None:
            raise
    response = {"status": status, "headers": [response_header(n, v) for n, v in sent if n.lower() != b"content-length"]}
    mime = next((v for n, v in response["headers"] if n == "content-type"), "")
    if mime.startswith("text/event-stream"):
        response["writes"] = [generated(w) for w in writes]
        response["end"] = "clean" if done and broken is None else "cut"
    else:
        response["body"] = generated(b"".join(writes))
    return response


# --- turning values into JSON -----------------------------------------------------------------

_GENERATED = re.compile(
    rb"([0-9a-f]{8})(?:-601d-4601-8601-d60600000000|601d46018601d606(?:00000000|0000)?)"
)
_KINDS = {36: b"uuid", 32: b"hex32", 28: b"hex28", 24: b"hex24"}


def generated(data):
    """Replace identifiers the gateway made up with <gen:N:kind>. N counts from 1 in this case."""
    names = {}
    return _GENERATED.sub(
        lambda m: b"<gen:%d:%s>" % (names.setdefault(m[1], int(m[1], 16)), _KINDS[len(m[0])]), data
    )


def response_header(name, value):
    name = name.decode().lower()
    if name in ("x-request-id", "request-id", "x-litellm-call-id"):
        return [name, "<gen:0:hex32>"]
    return [name, value.decode("latin-1")]


def expected(seen):
    method, url, headers, body = seen
    pairs = [[n.decode().lower(), v.decode("latin-1")] for n, v in headers]
    for pair in pairs:
        if pair[0] == "content-type" and (match := re.search(r"boundary=\"?([^\";]+)", pair[1])):
            body = body.replace(match[1].encode(), BOUNDARY.encode())
            pair[1] = pair[1].replace(match[1], BOUNDARY)
    # Framing and the host belong to the client that sends the bytes.
    pairs = [p for p in pairs if p[0] not in ("host", "content-length", "transfer-encoding", "connection")]
    return {"method": method, "url": url, "headers": pairs, "body": generated(body)}


def reply_record(reply):
    if reply.fail:
        return {"fail": reply.fail}
    return {"status": reply.status, "headers": [list(h) for h in reply.headers], "chunks": reply.chunks, "end": reply.end}


def _plain(value):
    if is_dataclass(value):
        value = asdict(value)
    if isinstance(value, dict):
        return {k: _plain(v) for k, v in value.items()}
    if isinstance(value, (list, tuple)):
        return [_plain(v) for v in value]
    if isinstance(value, Decimal):
        return str(value)
    if isinstance(value, float) and value.is_integer():
        return int(value)
    return value


def _set(value):
    """Python's own fields, without the ones that are empty, zero or false."""
    return {k: v for k, v in _plain(value).items() if v}


def call_record(call):
    """The fields of Call in INTERFACES.md, then everything Python kept, under ``python``."""
    record = {
        "op": OPERATIONS[call.path], "alias": call.model, "family": call.provider, "upstream_model": call.upstream_model,
    }
    if isinstance(call, unit_execution.UnitCall):
        return {**record, "stream": False, "units": [call.unit, str(call.estimated_quantity)], "python": {"n_documents": call.n_documents}}
    bound = call.prompt_bound
    return {
        **record, "stream": call.stream,
        "prompt_tokens": call.estimated_prompt_tokens, "completion_tokens": call.estimated_completion_tokens,
        "bound": {
            "text": _plain(bound.text), "unbounded": bound.unbounded, "cache_writes": bound.cache_writes,
            "has_media": bool(bound.images or bound.pdf_pages or bound.audio_seconds or bound.audio_tokens or bound.audio_out),
        },
        "requested_output": call.requested_output_tokens,
        "python": {"max_output_tokens": call.max_output_tokens, "prompt_bound": _set(bound)},
    }


def _whole(value):
    return type(value) is int and value >= 0


def proof(call, outcome):
    """What Python's flags prove, by the table in INTERFACES.md section 5."""
    if outcome.unsent:
        return "unsent"
    if isinstance(outcome, unit_execution.UnitOutcome):
        if outcome.local_embedding_tokens is not None:
            return {"local_replay": {"delivered": outcome.local_embedding_tokens}}
        from forgebench_gateway.gateway_core.embeddings_pricing import _verified_tokens

        if call.path == "/v1/embeddings":
            tokens = _verified_tokens(outcome)
            return "unknown" if tokens is None else {"final": {"prompt": tokens, "completion": 0}}
        good = outcome.state == "complete" and outcome.status is not None and 200 <= outcome.status < 300
        if call.unit == "characters" and good and outcome.actual_quantity == call.estimated_quantity:
            return {"final_units": str(outcome.actual_quantity)}
        return "unknown"
    if isinstance(outcome, execution.ChatReplayOutcome):
        return {"local_replay": {"delivered": outcome.delivered_tokens}}
    usage = outcome.usage
    if outcome.usage_unverified or (call.stream and not outcome.usage_final) or not isinstance(usage, dict):
        return "unknown"
    prompt, completion = usage.get("prompt_tokens"), usage.get("completion_tokens")
    if not (_whole(prompt) and _whole(completion)):
        return "unknown"
    total = usage.get("total_tokens", prompt + completion)
    if type(total) is not int or total != prompt + completion:
        return "unknown"
    return {"final": {"prompt": prompt, "completion": completion}}


def outcome_record(call, outcome):
    if outcome is None:
        return None
    return {"state": outcome.state, "status": outcome.status, "proof": proof(call, outcome), "python": _set(outcome)}


class Writer:
    """Write records under ``root``. Large bodies go to blobs/, named by their digest."""

    def __init__(self, root):
        self.root = Path(root)
        self.blobs = {}

    def _bytes(self, data):
        if len(data) > INLINE_LIMIT:
            name = f"blobs/{hashlib.sha256(data).hexdigest()[:40]}.bin"
            self.blobs[name] = data
            return {"file": name}
        try:
            return data.decode()
        except UnicodeDecodeError:
            return {"base64": base64.b64encode(data).decode()}

    def _json(self, record):
        def convert(value):
            if isinstance(value, bytes):
                return self._bytes(value)
            if isinstance(value, dict):
                return {k: convert(v) for k, v in value.items()}
            if isinstance(value, (list, tuple)):
                return [convert(v) for v in value]
            return value

        return convert(record)

    def text(self, record):
        """One line per item keeps the files short and the diffs readable."""
        return _pretty(self._json(record)) + "\n"

    def line(self, record):
        return json.dumps(self._json(record), ensure_ascii=True)


def _pretty(value, indent=0):
    flat = json.dumps(value, ensure_ascii=False)
    if len(flat) <= 100 or not isinstance(value, (dict, list)) or not value:
        return flat
    pad = "  " * (indent + 1)
    if isinstance(value, dict):
        items = [f"{pad}{json.dumps(k, ensure_ascii=False)}: {_pretty(v, indent + 1)}" for k, v in value.items()]
        return "{\n" + ",\n".join(items) + "\n" + "  " * indent + "}"
    return "[\n" + ",\n".join(pad + _pretty(v, indent + 1) for v in value) + "\n" + "  " * indent + "]"


def pairs():
    return sorted(native.HANDLERS)
