"""Both gateways behind one interface, and what their databases hold."""
import asyncio
import base64
import json
import os
import re
import sqlite3
import subprocess
import sys
import time
from contextlib import closing
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).parent))
from cryptography.fernet import Fernet  # noqa: E402
from provider import KEY as PROVIDER_KEY  # noqa: E402

DRIVE = os.environ.get("DRIVE", "/target/debug/examples/batches_drive")
STORAGE_KEY = base64.urlsafe_b64encode(bytes(range(32))).decode()
ROUTES = [
    dict(alias="chat", model="gpt-4.1-mini", kind="chat", input=2, output=7, strict=True),
    dict(alias="chat2", model="gpt-4o", kind="chat", input=3, output=9, strict=True),
    dict(alias="vec", model="text-embedding-3-small", kind="embeddings", input=3, output=0, strict=True),
    dict(alias="vec2", model="text-embedding-3-large", kind="embeddings", input=5, output=0, strict=True),
]
DAILY, MONTHLY = 400_000, 9_000_000
CLIENTS = {"a": "t1", "b": "t1", "c": "t2"}


class Site:
    """The files of one installation."""

    def __init__(self, root, max_bytes=20_000, max_lines=6, daily=DAILY):
        from forgebench_gateway.gateway_core.budget_policy import provision_budget_db
        from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys

        self.root = Path(root)
        self.root.chmod(0o700)
        self.keys_path, self.budget = self.root / "keys.db", self.root / "spend.db"
        self.keys = SQLiteClientKeys(self.keys_path)
        self.ledger_id = provision_budget_db(self.budget)
        self.max_bytes, self.max_lines, self.daily = max_bytes, max_lines, daily
        models = {r["alias"]: "openai/" + r["model"] for r in ROUTES}
        prices = {r["model"]: {"text": {"input_per_token": r["input"], "output_per_token": r["output"]}}
                  if r["kind"] == "chat" else {"embeddings_input_per_token": r["input"]} for r in ROUTES}
        policy = self.root / "policy.json"
        policy.write_text(json.dumps({
            "version": 1, "key_db": str(self.keys_path), "budget_db": str(self.budget),
            "budget_ledger_id": self.ledger_id,
            "client_budgets": {c: {"daily": daily, "monthly": MONTHLY} for c in CLIENTS},
            "client_teams": CLIENTS, "team_budgets": {t: {"monthly": MONTHLY} for t in set(CLIENTS.values())},
            "model_prices": {"openai": prices}, "managed_batches": {r["alias"]: r["kind"] for r in ROUTES},
        }))
        policy.chmod(0o600)
        self.environ = {
            "FORGEBENCH_GATEWAY_POLICY": str(policy), "FORGEBENCH_GATEWAY_MODELS": json.dumps(models),
            "FORGEBENCH_GATEWAY_HTTP_TRANSPORT": "httpx", "FORGEBENCH_GATEWAY_MAX_ATTEMPTS": "1",
            "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S": "20", "FORGEBENCH_BATCH_POLL_SECONDS": "3600",
            "FORGEBENCH_BATCH_STORAGE_KEY": STORAGE_KEY, "OPENAI_API_KEY": PROVIDER_KEY,
            "BATCH_FILE_MAX_BYTES": str(max_bytes), "BATCH_MAX_LINES": str(max_lines),
        }

    def register(self, key, client, models=None, operations=None):
        from forgebench_gateway.gateway_core.client_keys import ClientAccess

        models = [r["alias"] for r in ROUTES] if models is None else models
        operations = None if operations is None else frozenset(operations)
        return self.keys.register(key, ClientAccess(client, frozenset(models), operations))

    def settings(self, provider):
        caps = {c: [dict(scope="client:" + c, daily=self.daily, monthly=MONTHLY), dict(scope="team:" + t, monthly=MONTHLY)]
                for c, t in CLIENTS.items()}
        return dict(budget=str(self.budget), keys=str(self.keys_path), ledger_id=self.ledger_id, key=STORAGE_KEY,
                    provider=provider.address, provider_key=PROVIDER_KEY, routes=ROUTES, caps=caps, teams=CLIENTS,
                    max_bytes=self.max_bytes, max_lines=self.max_lines, poll=3600)

    def sql(self, text, *values):
        with closing(sqlite3.connect(self.budget, timeout=10)) as db, db:
            return db.execute(text, values).fetchall()

    def make_due(self):
        self.sql("UPDATE batch_jobs SET poll_after=0")

    def dump(self):
        """Every row, with the envelopes in clear. Text, so that the order of members counts."""
        cipher, out = Fernet(STORAGE_KEY), []
        for table, order in [
            ("batch_files", "ordinal"), ("batch_jobs", "ordinal"), ("batch_result_claims", "rowid"),
            ("budget_groups", "rowid"), ("budget_attempts", "rowid"), ("budget_scopes", "rowid"),
        ]:
            for row in self.sql(f"SELECT * FROM {table} ORDER BY {order}"):
                row = [cipher.decrypt(v).decode() if isinstance(v, bytes) else v for v in row]
                if table == "batch_jobs":
                    row[-1] = row[-1] > time.time()
                out.append(f"{table} {row}")
        return "\n".join(out)

    def schema(self):
        return self.sql("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY name")


class Native:
    name = "native"

    def __init__(self, site, provider, environ=None):
        self.process = subprocess.Popen([DRIVE], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
                                        env={**os.environ, **(environ or {})})
        self.do("open", **site.settings(provider))

    def start(self, command, /, **fields):
        self.process.stdin.write(json.dumps({"do": command, **fields}) + "\n")
        self.process.stdin.flush()

    def finish(self):
        text = self.process.stdout.readline()
        if not text:
            raise EOFError
        return json.loads(text)

    def do(self, command, /, **fields):
        self.start(command, **fields)
        return self.finish()

    @staticmethod
    def message(method, path, key, body=b"", query="", headers=()):
        return dict(method=method, path=path, key=key, query=query, headers=[list(h) for h in headers],
                    body=base64.b64encode(body).decode())

    @staticmethod
    def reply(answer):
        headers = {n: v for n, v in answer.get("headers", [])}
        return answer["status"], headers, base64.b64decode(answer.get("body", ""))

    def http(self, *args, **options):
        return self.reply(self.do("http", **self.message(*args, **options)))

    def poll(self):
        return self.do("poll")

    def reconcile(self, command, **fields):
        return self.do("reconcile", command=command, input=fields)

    def check(self, name, data, **fields):
        return self.do("check", name=name, data=base64.b64encode(data).decode(), **{"with": fields})

    def close(self):
        self.process.stdin.close()
        self.process.wait(20)


class Python:
    name = "python"

    def __init__(self, site, provider):
        import httpx
        from forgebench_gateway import standalone
        from forgebench_gateway.providers import batch_files, batch_operations, batch_transport

        origin = "http://" + provider.address
        batch_transport.ORIGIN = batch_operations._ORIGIN = origin
        batch_files._FILES = origin + "/v1/files"
        os.environ.update(site.environ)
        self.loop = asyncio.new_event_loop()
        self.standalone = standalone
        self.app = standalone.from_environment()
        self.stop, started = asyncio.Event(), asyncio.Event()

        async def live():
            async with self.app.router.lifespan_context(self.app):
                started.set()
                await self.stop.wait()

        self.life = self.loop.create_task(live())
        self.loop.run_until_complete(started.wait())
        transport = httpx.ASGITransport(app=self.app, raise_app_exceptions=False)
        self.client = httpx.AsyncClient(transport=transport, base_url="http://gateway", trust_env=False)

    def http(self, method, path, key, body=b"", query="", headers=()):
        async def send():
            sent = [("authorization", "Bearer " + key), *headers]
            url = path + ("?" + query if query else "")
            return await self.client.request(method, url, content=body or None, headers=sent)

        reply = self.loop.run_until_complete(send())
        return reply.status_code, dict(reply.headers), reply.content

    def poll(self):
        try:
            return {"ok": self.loop.run_until_complete(self.app.state.managed_batches.poll_once())}
        except Exception as error:
            return {"error": type(error).__name__}

    def reconcile(self, command, **fields):
        from forgebench_gateway import reconcile_batches

        try:
            app = self.standalone.from_environment()
            return {"ok": self.loop.run_until_complete(reconcile_batches.run(app, command, fields))}
        except Exception as error:
            return {"error": type(error).__name__}

    def close(self):
        self.loop.run_until_complete(self.client.aclose())
        self.stop.set()
        self.loop.run_until_complete(self.life)
        self.loop.close()


class Names:
    """Replaces everything random by its place in the order of appearance."""

    pattern = re.compile(r"[0-9a-f]{64}|[0-9a-f]{32}")

    def __init__(self):
        self.known = {}

    def __call__(self, text):
        return self.pattern.sub(lambda m: self.known.setdefault(m[0], f"<{len(self.known)}>"), text)


def multipart(data, purpose=b"batch", name=b"file", filename=b"in.jsonl"):
    body = (b'--B\r\nContent-Disposition: form-data; name="purpose"\r\n\r\n' + purpose
            + b'\r\n--B\r\nContent-Disposition: form-data; name="' + name + b'"; filename="' + filename
            + b'"\r\nContent-Type: application/jsonl\r\n\r\n' + data + b"\r\n--B--\r\n")
    return body, ("content-type", "multipart/form-data; boundary=B")


def upload(side, key, data):
    body, header = multipart(data)
    return side.http("POST", "/v1/files", key, body, headers=[header])


def create(side, key, file, endpoint, metadata=None):
    body = dict(input_file_id=file, endpoint=endpoint, completion_window="24h")
    if metadata is not None:
        body["metadata"] = metadata
    return side.http("POST", "/v1/batches", key, json.dumps(body).encode(), headers=[("content-type", "application/json")])


class PythonProcess(Native):
    """The Python gateway in a process of its own, with the native driver's protocol."""

    name = "python"

    def __init__(self, site, provider):
        self.process = subprocess.Popen([sys.executable, __file__], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.do("open", environ=site.environ, provider=provider.address)


def serve():
    side = None
    for text in sys.stdin:
        command = json.loads(text)
        what = command.pop("do")
        answer = {}
        if what == "open":
            side = Python(SimpleNamespace(environ=command["environ"]), SimpleNamespace(address=command["provider"]))
        elif what == "http":
            command["body"] = base64.b64decode(command["body"])
            status, headers, body = side.http(**command)
            answer = dict(status=status, headers=list(headers.items()), body=base64.b64encode(body).decode())
        elif what == "poll":
            answer = side.poll()
        print(json.dumps(answer), flush=True)
    side.close()


if __name__ == "__main__":
    serve()
