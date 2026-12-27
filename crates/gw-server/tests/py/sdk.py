"""wt-rc5/tests/sdk/test_clients.py, unmodified, against the native gateway with Python behind it.

    BINARY=... [PYTHON_ONLY=1] python sdk.py      needs valkey-server and the SDKs on PYTHONPATH

Only two things around the suite change: create_app starts the real processes, and the SDKs' HTTP goes to their
socket. The suite's own provider answers behind a plain HTTP server.
"""
import asyncio, hashlib, json, os, subprocess, sys, tempfile, threading, time, unittest
from contextlib import asynccontextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from types import SimpleNamespace

HERE = Path(__file__).resolve().parent
P = HERE.parents[4]
SRC = Path(os.environ.setdefault("GATEWAY_SRC", str(P / "wt-rc5")))
sys.path[:0] = [str(SRC), str(SRC / "tests/sdk"), str(P / "blood/conform")]
import httpx
import lab
import test_clients as suite

REAL = httpx.AsyncHTTPTransport
STATE = SimpleNamespace(port=None)


def provider_server(answer):
    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        def log_message(self, *_): pass
        def do_POST(self):
            body = self.rfile.read(int(self.headers["content-length"]))
            try: r = answer(httpx.Request("POST", "http://provider" + self.path, headers=list(self.headers.items()), content=body))
            except Exception as e: print("provider:", repr(e), file=sys.stderr); r = httpx.Response(500, json={"error": {"message": "test provider"}})
            data = asyncio.run(r.aread()); self.send_response(r.status_code); self.send_header("content-type", r.headers["content-type"])
            self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler); threading.Thread(target=server.serve_forever, daemon=True).start(); return server


def create_app(*, client_keys, mock_provider, environ):
    @asynccontextmanager
    async def lifespan(_):
        os.environ.update(PATH=ENV['PATH'])  # The suite clears the environment.
        root = Path(tempfile.mkdtemp()); server = provider_server(mock_provider); store = lab.Store(root); port = lab.free_port(); grant = suite.GRANT
        import policy
        namespace = "sdk"; policy.NAMESPACE = namespace; os.environ["FORGEBENCH_GATEWAY_BUDGET_URL"] = f"redis://127.0.0.1:{store.real}/0"; await policy.initialize()
        models = {a: dict(zip(("family", "model"), r.split("/", 1))) for a, r in json.loads(environ["FORGEBENCH_GATEWAY_MODELS"]).items()}
        cap = {"daily": 10**11, "monthly": 10**12}
        (root / "c.json").write_text(json.dumps({"listen": f"127.0.0.1:{port}", "upstream": f"http://127.0.0.1:{server.server_port}", "workers": 2, "provider_key": "unused", "models": models,
            "keys": [{"sha256": hashlib.sha256(suite.TOKEN.encode()).hexdigest(), "client": grant.client_id, "models": sorted(grant.models), "operations": sorted(grant.operations), "expires_at": None}],
            "team": {grant.client_id: "t"}, "limits": {f"client:{grant.client_id}": cap, "team:t": cap}, "price": {"input_per_token": 2, "output_per_token": 8, "reserve_max_output": False},
            "valkey": f"127.0.0.1:{store.real}", "namespace": namespace, "env": {k: v for k, v in environ.items() if k.endswith("_KEY")}}))
        gate = subprocess.Popen([sys.executable, str(HERE / "bridge_gate.py"), str(root / "c.json")], env={k: v for k, v in ENV.items()})
        for _ in range(400):
            await asyncio.sleep(.05)
            try:
                async with httpx.AsyncClient(trust_env=False) as c:
                    if (await c.get(f"http://127.0.0.1:{port}/health/readiness")).status_code == 200: break
            except httpx.HTTPError: pass
        else: raise RuntimeError("the gateway did not start")
        STATE.port = port
        try: yield
        finally: gate.terminate(); gate.wait(30); store.kill(); server.shutdown()
    return SimpleNamespace(router=SimpleNamespace(lifespan_context=lifespan))


class ToSocket(REAL):
    def __init__(self, app): super().__init__()
    async def handle_async_request(self, request):
        request.url = request.url.copy_with(host="127.0.0.1", port=STATE.port); return await super().handle_async_request(request)


ENV = dict(os.environ); suite.create_app = create_app; httpx.ASGITransport = ToSocket
if __name__ == "__main__": unittest.main(module=suite, verbosity=2)
