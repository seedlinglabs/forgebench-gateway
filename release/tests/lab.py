"""A provider behind TLS, an installation made with the Python tools, and gateways started like an operator starts them.

Runs in a container without a network, where api.openai.com and api.anthropic.com lead to this script.
"""
import base64, http.server, json, os, re, signal, socket, ssl, subprocess, sys, tempfile, threading, time
from pathlib import Path

PF = Path(os.environ.get("PF", "/pf")); CRATES = PF / "native/crates"
sys.path[:0] = [str(CRATES / "gw-batches/tests/py/shim"), str(CRATES / "gw-batches/tests/py")]  # `cryptography` isn't in this image. The shim has Fernet.
import provider as files_api  # The fake Files and Batches API of gw-batches.
TOP = Path(tempfile.mkdtemp(dir="/dev/shm")); TOP.chmod(0o700)
NATIVE = os.environ.get("GATEWAY", "/rel/forgebench-gateway-linux-arm64").split(); PY = [sys.executable, "-m"]
CHAT, MSGS, EMBED, RESP = "/v1/chat/completions", "/v1/messages", "/v1/embeddings", "/v1/responses"; CLAUDE = "claude-sonnet-4-5-20250929"
IN, OUT = 1000, 50  # tokens of every reply
failed = []
def check(name, good, *more): print("ok  " if good else "FAIL", name, *more, flush=True); good or failed.append(name)
def finish(): print(json.dumps({"failed": failed})); sys.exit(bool(failed))
def port():
    with socket.socket() as s: s.bind(("127.0.0.1", 0)); return s.getsockname()[1]


# ---------------------------------------------------------------- provider
class Provider:
    def __init__(self):
        self.calls, self.lock, self.delay, self.objects, self.files = [], threading.RLock(), 0, {}, files_api.Provider(0)
        self.files.server.shutdown(); self.files.server.server_close(); d = TOP / "tls"; d.mkdir(); run = lambda *a: subprocess.run(a, check=True, capture_output=True, cwd=d)
        ec = ("-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"); self.ca, self.cert, self.key = d / "ca.pem", d / "leaf.pem", d / "leaf.key"
        run("openssl", "req", "-x509", *ec, "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=test ca", "-days", "2", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
        run("openssl", "req", *ec, "-keyout", "leaf.key", "-out", "leaf.csr", "-subj", "/CN=lab"); (d / "ext").write_text("subjectAltName=DNS:api.openai.com,DNS:api.anthropic.com,DNS:gateway.test\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
        run("openssl", "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "leaf.pem", "-days", "2", "-extfile", "ext")
        import certifi
        with open(certifi.where(), "ab") as f: f.write(b"\n" + self.ca.read_bytes())  # Python's stored responses read no variable. This container is thrown away.
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); context.load_cert_chain(self.cert, self.key); me = self
        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"
            def log_message(self, *_): pass
            def handle_one_request(self):
                try: super().handle_one_request()
                except (OSError, ssl.SSLError): self.close_connection = True
            def do_GET(self):
                body = self.rfile.read(int(self.headers.get("content-length") or 0))
                with me.lock: me.calls.append((self.command, self.path, body))
                if me.delay: time.sleep(me.delay)
                status, mime, data = me.answer(self.command, self.path, self.headers, body)
                self.send_response(status); self.send_header("content-type", mime); self.send_header("content-length", str(len(data))); self.end_headers(); self.wfile.write(data)
            do_POST = do_DELETE = do_GET
        class Server(http.server.ThreadingHTTPServer):
            daemon_threads = True; request_queue_size = 512
            def handle_error(self, *_): pass
            def finish_request(self, request, address):
                try: request = context.wrap_socket(request, server_side=True)
                except (OSError, ssl.SSLError): return
                self.RequestHandlerClass(request, address, self)
        self.server = Server(("127.0.0.1", 443), Handler); threading.Thread(target=self.server.serve_forever, daemon=True).start()
    def answer(self, method, path, headers, body):
        if path.startswith(("/v1/files", "/v1/batches")):
            with self.lock: status, data = self.files.serve(method, path, headers, body)
            return status, "application/json", data
        js = lambda v, status=200: (status, "application/json", json.dumps(v).encode()); sse = lambda items: (200, "text/event-stream", b"".join((b"event: %s\n" % n.encode() if n else b"") + b"data: " + (v if isinstance(v, bytes) else json.dumps(v).encode()) + b"\n\n" for n, v in items))
        if found := re.fullmatch(RESP + "/(.+)", path):
            if found[1] not in self.objects: return js({"error": {"message": "no such response", "code": "missing"}}, 404)
            if method == "DELETE": del self.objects[found[1]]; return js({"id": found[1], "object": "response", "deleted": True})
            return js(self.objects[found[1]])
        q = json.loads(body); text = json.dumps(q)
        if "make-500" in text: return js({"error": {"message": "synthetic", "type": "server_error"}}, 500)
        if "make-400" in text: return js({"error": {"message": "synthetic", "type": "invalid_request_error", "code": "bad"}}, 400)
        if path == CHAT:
            usage = {"prompt_tokens": IN, "completion_tokens": OUT, "total_tokens": IN + OUT}; base = {"id": "chatcmpl-1", "created": 1, "model": q["model"]}
            if not q.get("stream"): return js({**base, "object": "chat.completion", "choices": [{"index": 0, "message": {"role": "assistant", "content": "Hello"}, "finish_reason": "stop"}], "usage": usage})
            piece = lambda d, f=None: (None, {**base, "object": "chat.completion.chunk", "choices": [{"index": 0, "delta": d, "finish_reason": f}]})
            return sse([piece({"role": "assistant", "content": "Hel"}), piece({"content": "lo"}), piece({}, "stop"), (None, {**base, "object": "chat.completion.chunk", "choices": [], "usage": usage}), (None, b"[DONE]")])
        if path == MSGS:
            base = {"id": "msg_1", "type": "message", "role": "assistant", "model": q["model"], "stop_sequence": None}
            if not q.get("stream"): return js({**base, "content": [{"type": "text", "text": "Hello"}], "stop_reason": "end_turn", "usage": {"input_tokens": IN, "output_tokens": OUT}})
            events = [{"type": "message_start", "message": {**base, "content": [], "stop_reason": None, "usage": {"input_tokens": IN, "output_tokens": 1}}}, {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}, {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "Hello"}},
                {"type": "content_block_stop", "index": 0}, {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": OUT}}, {"type": "message_stop"}]
            return sse([(e["type"], e) for e in events])
        if path == EMBED: return js({"object": "list", "model": q["model"], "data": [{"object": "embedding", "index": 0, "embedding": [.5, .25]}], "usage": {"prompt_tokens": IN, "total_tokens": IN}})
        if path == RESP:
            with self.lock: name = f"resp_{len(self.objects):040x}"
            r = {"id": name, "object": "response", "created_at": 1, "status": "completed", "error": None, "incomplete_details": None, "instructions": None, "max_output_tokens": q.get("max_output_tokens"), "model": q["model"], "output": [{"id": "msg_" + name[5:], "type": "message", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": "Hello", "annotations": []}]}],
                "parallel_tool_calls": True, "previous_response_id": q.get("previous_response_id"), "store": q.get("store", False), "temperature": 1.0, "tool_choice": "auto", "tools": [], "top_p": 1.0, "truncation": "disabled", "metadata": {}, "usage": {"input_tokens": IN, "input_tokens_details": {"cached_tokens": 0}, "output_tokens": OUT, "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": IN + OUT}}
            if q.get("store"): self.objects[name] = r
            return js(r)
        return js({"error": {"message": "unknown " + path}}, 404)


# ---------------------------------------------------------------- installation, made with the Python commands of the guide
def tool(*args, env=None): return subprocess.run([*PY, *args], check=True, capture_output=True, text=True, env={**base_env(), **(env or {})}).stdout.strip()
def base_env(): return {k: os.environ[k] for k in ("PATH", "HOME", "LANG") if k in os.environ} | {"PYTHONPATH": ":".join([str(CRATES / "gw-batches/tests/py/shim"), str(PF / "wt-rc5"), os.environ.get("EXTRA", "")]), "PYTHONDONTWRITEBYTECODE": "1"}
STORAGE = base64.urlsafe_b64encode(bytes(range(32))).decode(); STORED = base64.urlsafe_b64encode(bytes(range(1, 33))).decode()


class Site:
    def __init__(self, name, ca, valkey=None, daily=10**9, rpm=1000, **policy):
        self.root = TOP / name; self.root.mkdir(mode=0o700); r = str(self.root); self.keys = {}
        for client, models in (("reports", ("chat", "claude", "embed", "answers")), ("small", ("chat",))):
            out = f"{r}/{client}.key"; tool("forgebench_gateway.gateway_core.manage_keys", "--db", f"{r}/keys.db", "create", "--client-id", client, *(x for m in models for x in ("--model", m)), "--no-expiry", "--all-operations", "--out", out)
            self.keys[client] = Path(out).read_text().strip()
        text = lambda i, o: {"text": {"input_per_token": i, "output_per_token": o, "reserve_max_output": True}}; caps = {"daily": daily, "monthly": daily * 10}
        p = {"version": 1, "key_db": f"{r}/keys.db", "client_budgets": {"reports": caps, "small": {"daily": 5000}}, "client_teams": {"reports": "finance", "small": "finance"}, "team_budgets": {"finance": caps}, "client_limits": {"reports": {"rpm": rpm}, "small": {"rpm": rpm}}, "client_concurrency": {"reports": 50},
            "model_prices": {"openai": {"gpt-4o-mini": text(2, 8), "gpt-4.1-mini": text(2, 8), "text-embedding-3-small": {"embeddings_input_per_token": 2}}, "anthropic": {CLAUDE: text(3, 15)}}, "self_usage_clients": ["reports"], "self_key_info": True, "cost_estimate_units_per_usd": 10**8, "response_cost_header": True}
        self.env = {"FORGEBENCH_GATEWAY_MODELS": json.dumps({"chat": "openai/gpt-4o-mini", "claude": "anthropic/" + CLAUDE, "embed": "openai/text-embedding-3-small", "answers": "openai/gpt-4.1-mini"}), "FORGEBENCH_GATEWAY_POLICY": f"{r}/policy.json", "OPENAI_API_KEY": "sk-synthetic-openai", "ANTHROPIC_API_KEY": "sk-synthetic-anthropic",
            "FORGEBENCH_GATEWAY_METRICS_TOKEN": "synthetic-metrics-token", "FORGEBENCH_GATEWAY_MAX_ATTEMPTS": "1", "SSL_CERT_FILE": str(ca)}
        if valkey:
            self.env |= {"FORGEBENCH_GATEWAY_VALKEY_URL": valkey}; self.ns = name
            p |= {"valkey_budget_namespace": name, "valkey_limits_namespace": name, "valkey_concurrency_namespace": name, "valkey_idempotency_namespace": name, "valkey_idempotency_max_replay_bytes": 1 << 20}
            tool("forgebench_gateway.gateway_core.valkey_policy", "provision", "--namespace", name, "--month", time.strftime("%Y-%m", time.gmtime()), env=self.env)
        else:
            ledger = tool("forgebench_gateway.gateway_core.provision_budget", "--db", f"{r}/spend.db"); self.env |= {"FORGEBENCH_STORED_RESPONSES_KEY": STORED, "FORGEBENCH_BATCH_STORAGE_KEY": STORAGE, "FORGEBENCH_BATCH_POLL_SECONDS": "3600"}
            p |= {"budget_db": f"{r}/spend.db", "budget_ledger_id": ledger, "client_limits_db": f"{r}/minutes.db", "idempotency_db": f"{r}/replay.db", "stored_responses": {"answers": {"cached_input_per_token": 1}}, "managed_batches": {"chat": "chat"}}
        for k, v in policy.items(): p.pop(k, None) if v is None else p.__setitem__(k, v)
        self.policy = Path(f"{r}/policy.json"); self.policy.write_text(json.dumps(p)); self.policy.chmod(0o600)


# ---------------------------------------------------------------- gateways
def command(language, args): return [*PY, "forgebench_gateway.workers", *args] if language == "python" else [*NATIVE, "serve", *args]


class Gateway:
    def __init__(self, language, site, args=(), env=None, wait=20):
        self.language, self.port = language, port(); self.log = open(TOP / f"{language}-{self.port}.log", "w+"); self.start = time.monotonic()
        self.p = subprocess.Popen(command(language, ["--workers", "2", "--host", "127.0.0.1", "--port", str(self.port), *args]), env={**base_env(), **site.env, **(env or {})}, cwd="/", stdout=self.log, stderr=self.log, start_new_session=True)
        while wait:
            try:
                if self.call("GET", "/health/readiness")[0] == 200: break
            except (OSError, http.client.HTTPException): pass
            if self.p.poll() is not None or time.monotonic() - self.start > wait: raise SystemExit(f"{language} did not start: {self.text()[-2000:]}")
            time.sleep(.005)
        self.ready = time.monotonic() - self.start
    def text(self): return Path(self.log.name).read_text()
    def call(self, method, path, key=None, body=None, headers=(), timeout=40):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=timeout); h = dict(headers)
        if key: h.setdefault("authorization", "Bearer " + key)
        if body is not None and not isinstance(body, bytes): body = json.dumps(body).encode(); h.setdefault("content-type", "application/json")
        try: c.request(method, path, body, h); r = c.getresponse(); return r.status, sorted((k.lower(), v) for k, v in r.getheaders()), r.read()
        finally: c.close()
    def stop(self, sig=signal.SIGTERM, limit=60):
        t = time.monotonic(); self.p.send_signal(sig)
        try: self.p.wait(limit)
        except subprocess.TimeoutExpired: os.killpg(self.p.pid, 9); self.p.wait(); return "stuck", limit
        return self.p.returncode, round(time.monotonic() - t, 2)
    def memory(self):
        """PSS of all its processes in MiB. Pages that several workers share count once."""
        total = 0
        for d in Path("/proc").glob("[0-9]*"):
            try:
                if os.getpgid(int(d.name)) == self.p.pid: total += int(re.search(r"^Pss:\s+(\d+)", (d / "smaps_rollup").read_text(), re.M)[1])
            except (OSError, TypeError): pass
        return total / 1024


class Valkey:
    def __init__(self):
        self.port = port(); (TOP / "valkey").mkdir(); self.p = subprocess.Popen(["valkey-server", "--port", str(self.port), "--bind", "127.0.0.1", "--dir", str(TOP / "valkey"), "--save", "", "--appendonly", "yes", "--maxmemory-policy", "noeviction", "--loglevel", "warning"]); self.url = f"redis://127.0.0.1:{self.port}/0"
        for _ in range(100):
            try: socket.create_connection(("127.0.0.1", self.port), 1).close(); return
            except OSError: time.sleep(.05)
import http.client
