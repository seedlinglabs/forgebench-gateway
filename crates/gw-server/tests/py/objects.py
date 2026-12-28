"""Stored responses, files, batches and caches: the native gateway and Python side by side, as real processes.

    ../../objects.sh gw-server python3 tests/py/objects.py batches|stored|caches|slow|kill|poll SEED COUNT

Both start from the environment, like in production, and send over TLS to https://api.openai.com. In the container
that name is this script. Nothing inside a gateway is replaced. Every answer (status, all headers, body), provider
request and database row is compared. BINARY names the native gateway.
"""
import base64, collections, http.server, json, os, random, re, shutil, signal, socket, sqlite3, ssl, subprocess, sys, tempfile, threading, time, urllib.parse
from contextlib import closing
from pathlib import Path

HERE = Path(__file__).resolve().parent; CRATES = HERE.parents[2]
sys.path[:0] = [str(CRATES / "gw-batches/tests/py/shim"), str(CRATES / "gw-batches/tests/py")]
import certifi
import provider as fake
import routes as steps
from common import ROUTES, STORAGE_KEY, Names, Site
from cryptography.fernet import Fernet

BINARY = os.environ.get("BINARY", "/target/gw-objects")
SHIM = [str(CRATES / "gw-batches/tests/py/shim"), str(CRATES.parents[1] / "wt-rc5")]
TOP = Path(tempfile.mkdtemp(dir="/dev/shm")); TOP.chmod(0o700)
UPSTREAMS = {}


def free_port():
    with closing(socket.socket()) as s: s.bind(("127.0.0.1", 0)); return s.getsockname()[1]


class Upstream:
    """One installation's account at the provider."""
    def __init__(self, key, seed=0):
        self.key, self.calls, self.log, self.script, self.lock = key, [], [], None, threading.RLock()
        self.batches = fake.Provider(seed); self.batches.server.shutdown(); self.batches.server.server_close()
        self.delay = None; UPSTREAMS[key] = self
    def answer(self, method, path, headers, body):
        """(status, headers, body, cut) or None to hang up."""
        seen = sorted((k.lower(), v) for k, v in headers.items() if k.lower() not in ("host", "authorization", "content-length", "user-agent", "connection"))
        text = body.decode("latin1"); boundary = headers.get("content-type", "").partition("boundary=")[2]
        if boundary: text = text.replace(boundary, "B"); seen = [(k, v.replace(boundary, "B")) for k, v in seen]
        with self.lock: self.log.append((method, path, seen, text))
        if self.delay: self.delay(method, path)
        if self.script is not None: return self.script(method, path, body)
        with self.batches.lock: status, data = self.batches.serve(method, path, headers, body)
        return status, [("content-type", "application/json"), ("x-request-id", "private-request-id")], data, False


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_): pass
    def handle_one_request(self):
        try: super().handle_one_request()
        except (OSError, ssl.SSLError): self.close_connection = True
    def do_GET(self):
        size = int(self.headers.get("content-length") or 0); body = self.rfile.read(size)
        if len(body) < size: self.close_connection = True; return
        up = UPSTREAMS[self.headers["authorization"].removeprefix("Bearer ")]
        found = up.answer(self.command, self.path, self.headers, body)
        if found is None: self.close_connection = True; self.connection.close(); return
        status, headers, data, cut = found
        self.send_response(status); PROVIDER.offline and self.send_header("connection", "close"); length = any(k == "content-length" for k, _ in headers)
        for k, v in headers: self.send_header(k, v)
        chunked = not length and up.script is not None and getattr(up, "chunked", True)
        if chunked: self.send_header("transfer-encoding", "chunked")
        elif not length: self.send_header("content-length", str(len(data)))
        self.end_headers(); sent = data[:len(data) // 2] if cut else data
        if chunked and sent: self.wfile.write(b"%x\r\n%s\r\n" % (len(sent), sent))
        elif not chunked: self.wfile.write(sent)
        if cut: self.close_connection = True; return
        if chunked: self.wfile.write(b"0\r\n\r\n")
        if PROVIDER.offline: self.close_connection = True
    do_POST = do_DELETE = do_GET


def serve_provider():
    d = TOP / "tls"; d.mkdir(); run = lambda *a: subprocess.run(a, check=True, capture_output=True, cwd=d)
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=test ca", "-days", "2", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
    run("openssl", "req", "-newkey", "rsa:2048", "-nodes", "-keyout", "leaf.key", "-out", "leaf.csr", "-subj", "/CN=api.openai.com")
    (d / "ext").write_text("subjectAltName=DNS:api.openai.com\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    run("openssl", "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "leaf.pem", "-days", "2", "-extfile", "ext")
    # Python's stored responses trust certifi's file and no variable. This container is thrown away.
    with open(certifi.where(), "ab") as f: f.write(b"\n" + (d / "ca.pem").read_bytes())
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); context.load_cert_chain(d / "leaf.pem", d / "leaf.key")
    class Server(http.server.ThreadingHTTPServer):
        daemon_threads = True; request_queue_size = 256
        def handle_error(self, *_): pass
        offline = False
        def finish_request(self, request, address):
            if self.offline: return  # Accepted by the kernel, but there is never a TLS session, so no request byte.
            try: request = context.wrap_socket(request, server_side=True)
            except (OSError, ssl.SSLError): return
            self.RequestHandlerClass(request, address, self)
    global PROVIDER; PROVIDER = server = Server(("127.0.0.1", 443), Handler); threading.Thread(target=server.serve_forever, daemon=True).start()
    return str(d / "ca.pem")


class Broken(Exception): pass


class Gate:
    """One running gateway."""
    def __init__(self, language, environ, extra=None):
        self.name, self.port = language, free_port(); self.environ = {k: v for k, v in os.environ.items() if k in ("PATH", "HOME", "LANG")} | {"SSL_CERT_FILE": CA, "PYTHONPATH": ":".join(SHIM), "PYTHONDONTWRITEBYTECODE": "1"} | environ
        self.log = tempfile.NamedTemporaryFile(dir=TOP, prefix=language, suffix=".log", delete=False)
        command = [BINARY, "serve", "--listen", f"127.0.0.1:{self.port}", "--threads", "2"] if language == "native" else [
            sys.executable, "-m", "uvicorn", "forgebench_gateway.standalone:from_environment", "--factory", "--host", "127.0.0.1", "--port", str(self.port), "--log-level", "warning", "--no-access-log"]
        self.process = subprocess.Popen(command, env=self.environ | (extra or {}), cwd="/tmp", stdout=self.log, stderr=self.log)
        for _ in range(600):
            try:
                if self.request("GET", "/health/readiness")[0] == 200: return
            except (OSError, Broken): pass
            if self.process.poll() is not None: break
            time.sleep(.03)
        raise SystemExit(f"{language} did not start\n{self.text()[-3000:]}")
    def text(self): return Path(self.log.name).read_text()
    def request(self, method, path, headers=(), body=None, timeout=40):
        head = f"{method} {path} HTTP/1.1\r\nhost: gateway.test\r\n" + "".join(f"{k}: {v}\r\n" for k, v in headers)
        if body is not None: head += f"content-length: {len(body)}\r\n"
        with closing(socket.create_connection(("127.0.0.1", self.port), 5)) as s:
            s.settimeout(timeout)
            try: s.sendall((head + "\r\n").encode("latin1") + (body or b""))
            except (BrokenPipeError, ConnectionResetError): pass
            return self.read(s, method)
    @staticmethod
    def read(s, method="POST"):
        f = s.makefile("rb"); line = f.readline()
        if not line: raise Broken("no answer")
        headers = []
        while (h := f.readline()) not in (b"\r\n", b""): k, _, v = h.decode("latin1").partition(":"); headers.append((k.lower(), v.strip()))
        length = dict(headers).get("content-length"); chunked = dict(headers).get("transfer-encoding") == "chunked"
        if chunked:
            data = b""
            while size := int(f.readline(), 16): data += f.read(size); f.readline()
        else: data = f.read(int(length or 0))
        if length and len(data) < int(length): raise Broken("short answer")
        return int(line.split()[1]), sorted((k, v) for k, v in headers if k not in ("date", "server", "x-request-id", "connection")), data
    # For routes.py
    def http(self, method, path, key, body=b"", query="", headers=()):
        return self.request(method, path + ("?" + query if query else ""), [("authorization", "Bearer " + key), *headers], body if body or method == "POST" else None)
    def cli(self, command, fields, raw=None):
        words = [BINARY, "ledger", "batches", command] if self.name == "native" else [sys.executable, "-m", "forgebench_gateway.reconcile_batches", command]
        p = subprocess.run(words, input=raw if raw is not None else json.dumps(fields).encode(), env=self.environ, cwd="/tmp", capture_output=True, timeout=60)
        return p.returncode, p.stdout.decode(), p.stderr.decode()
    def reconcile(self, command, **fields):
        code, out, _ = self.cli(command, fields); return {"ok": json.loads(out)} if code == 0 else {"error": code}
    def poll(self):
        found = self.reconcile("inspect", ledger_id=self.ledger)["ok"]["unresolved"]
        return {"ok": [self.reconcile("refresh", ledger_id=self.ledger, attempt=r["attempt"]).get("ok", "error") for r in found]}
    def stop(self, sig=signal.SIGTERM):
        if self.process.poll() is None: self.process.send_signal(sig)
        try: return self.process.wait(40)
        except subprocess.TimeoutExpired: self.process.kill(); raise


def sql(path, statements):
    for text in statements:
        with closing(sqlite3.connect(path, timeout=10)) as db, db: db.execute(text)


# ------------------------------------------------------------------------------------------------ batches
class World(steps.World):
    """routes.py's world, with real processes."""
    def __init__(self, name, languages, seed, poll="0", limits=True, extra=None, tweak=None, max_bytes=20_000, max_lines=6):
        root = TOP / f"{name}-{time.monotonic_ns()}"; root.mkdir(mode=0o700); self.root = root
        self.key = f"sk-provider-{name}-key"; self.up = Upstream(self.key, seed); self.provider = self.up.batches
        self.site = Site(root, max_bytes=max_bytes, max_lines=max_lines); policy = json.loads((root / "policy.json").read_text())
        if limits: policy["client_limits"] = {c: {"rpm": 100_000, "tpm": 1_000_000_000} for c in "abc"}
        if tweak: tweak(policy)
        (root / "policy.json").write_text(json.dumps(policy))
        self.site.environ |= {"OPENAI_API_KEY": self.key, "FORGEBENCH_BATCH_POLL_SECONDS": poll} | (extra or {})
        self.ids = {n: self.site.register(n, c) for n, c in steps.KEYS.items()}
        self.sides = [self.gate(l) for l in languages]
        self.files, self.batches, self.names, self.owner, self.endpoint, self.key = [], [], Names(), {}, {}, None
    def gate(self, language, extra=None):
        g = Gate(language, self.site.environ, extra); g.ledger = self.site.ledger_id; return g
    def close(self):
        codes = [s.stop() for s in self.sides]; shutil.rmtree(self.root); return codes


def show(reply):
    if not isinstance(reply, tuple): return reply
    return reply[0], reply[1], reply[2].decode("latin1")


def log_of(names, up): return names(json.dumps(up.log[-6:]))


def fresh(world):  # The fake asserts one fixed key in its own handler only, so nothing more to do.
    fake.KEY = "unused"; return world


def batches(seed, count, length=60):
    """twin: one installation each. shared: one installation, and both languages take turns, also at restart."""
    seen, codes = collections.Counter(), collections.Counter()
    real = fake.Provider.serve
    for number in range(seed, seed + count):
        for mode in ("twin", "shared"):
            rng = random.Random(number)
            worlds = [World("a", ["native"], number), World("b", ["python"], number)] if mode == "twin" else [World("s", ["native", "python"], number)]
            for w in worlds: assert w.site.schema() == worlds[0].site.schema()
            for at in range(length):
                name, act = steps.step(rng)
                if name in ("poll", "reconcile") and rng.random() < .6: continue  # Each starts Python.
                side = rng.randrange(2); replies = []; where = f"{mode} seed {number} step {at} {name}"
                for w in worlds:
                    if name == "poll":
                        reply = w.sides[side % len(w.sides)].poll()
                    else: reply = act(w, w.sides[side % len(w.sides)])
                    if isinstance(reply, tuple): w.learn((reply[0], dict(reply[1]), reply[2]), w.key, w.endpoint.get(None))
                    replies.append(w.names(repr(show(reply))))
                if len(set(replies)) > 1: raise AssertionError(where + "\n" + "\n".join(replies))
                if mode == "twin":
                    logs = [log_of(w.names, w.up) for w in worlds]; assert logs[0] == logs[1], (where, [p for p in zip(*map(json.loads, logs)) if p[0] != p[1]])
                    if at % 10 == 0 or at == length - 1:
                        dumps = [Names()(w.site.dump()) for w in worlds]
                        assert dumps[0] == dumps[1], ("rows", where, [p for p in zip(*(d.splitlines() for d in dumps)) if p[0] != p[1]][:1])
                seen[name] += 1
                if isinstance(reply, tuple): codes[f"{name} {reply[0]}"] += 1
            for w in worlds:
                steps.recompute(w); seen["settled"] += w.site.sql("SELECT count(*) FROM batch_jobs WHERE phase='done'")[0][0]; w.close()
    print("batches", dict(seen), dict(sorted(codes.items())))


# ------------------------------------------------------------------------------------------------ stored responses
def load_stored():
    """The scenarios of gw-stored-responses, whose module names collide with those of gw-batches."""
    folder = str(CRATES / "gw-stored-responses/tests/py"); own = {n: sys.modules.pop(n) for n in ("common",)}
    sys.path.insert(0, folder)
    try: import common, scenario
    finally: sys.path.remove(folder); mine = sys.modules.pop("common"); sys.modules.update(own)
    return mine, scenario


class Stored:
    def __init__(self, root, languages, source, ledger_id, scenario, lib, key):
        self.lib, self.folder, self.handles, self.bodies = lib, root, [], []
        lib.copy(source, root); c = lib.config(root, ledger_id, **scenario.changes); self.path, self.keys = c["path"], c["keys_db"]
        prices = {m: {"text": {"input_per_token": r["input"], "output_per_token": r["output"]}} for r in c["routes"].values() for m in (r["model"], *r["snapshots"])}
        policy = {"version": 1, "key_db": c["keys_db"], "budget_db": c["path"], "budget_ledger_id": ledger_id, "client_budgets": c["clients"], "model_prices": {"openai": prices},
            "tool_allowlists": {"tooled": ["lookup"]},
            "stored_responses": {a: {"cached_input_per_token": r["cached"], "snapshots": r["snapshots"], "retain_encrypted_text": r["retain"]} for a, r in c["routes"].items()}}
        for name, field in (("teams", "team_budgets"), ("membership", "client_teams"), ("limits", "client_limits"), ("team_models",) * 2, ("team_operations",) * 2):
            if c[name]: policy[field] = c[name]
        file = root / "policy.json"; file.write_text(json.dumps(policy)); file.chmod(0o600)
        self.up = Upstream(key); self.up.script = self.play; self.reply = None
        env = {"FORGEBENCH_GATEWAY_POLICY": str(file), "FORGEBENCH_GATEWAY_MODELS": json.dumps({a: "openai/" + r["model"] for a, r in c["routes"].items()}), "OPENAI_API_KEY": key,
            "FORGEBENCH_STORED_RESPONSES_KEY": lib.LEDGER_KEY, "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S": "20"}
        self.sides = [Gate(l, env) for l in languages]
    def play(self, method, path, body):
        r = self.reply; during = r.get("during", {}); sql(self.keys, during.get("keys", [])); sql(self.path, during.get("ledger", []))
        if r.get("fail") in ("read", "connect"): return None
        return r["status"], r["headers"], r["body"].encode(), r.get("fail") == "cut"
    def place(self, text):
        def put(m): h = self.handles[int(m[2])]; return h if m[1] == "H" else h[:-1] + ("0" if h[-1] != "0" else "1")
        return re.sub(r"@([Hh])(\d+)@", put, text)
    def call(self, side, call):
        self.reply = call["reply"]; before = len(self.up.log); method = call["method"]; body = self.place(call["body"]).encode()
        path = "/v1/responses" + ("" if method == "POST" else "/" + urllib.parse.quote(self.place(call["handle"]), safe="")) + (f"?{call['query']}" if call["query"] else "")
        status, headers, data = side.request(method, path, [("authorization", "Bearer " + call["bearer"]), ("content-type", "application/json"), *call["headers"]], body if body or method == "POST" else None)
        text = data.decode()
        if method == "POST" and status == 200 and '"resp_fb_' in text: self.handles.append(json.loads(text)["id"])
        assert self.up.key not in text and ("resp_up_" not in text or method == "POST" and '"resp_fb_' not in text and b'"store": true' not in body), text
        known = {h: f"@H{n}@" for n, h in enumerate(self.handles)}; name = lambda t: self.lib.HANDLE.sub(lambda m: known.get(m[0], m[0]), t)
        answer = {"status": status, "headers": [(k, name(v)) for k, v in headers], "body": name(text), "sent": self.up.log[before:]}
        if method == "POST" and b'"stored_response' not in data and '"resp_fb_' not in text:
            # An ordinary call. The native gateway passes the text on, so spaces differ. That path has its own tests.
            plain = lambda t: json.loads(t) if t[:1] == "{" and t[-1:] == "}" else t
            answer["headers"] = [h for h in answer["headers"] if h[0] != "content-length"]; answer["ordinary"] = True
            try: answer["body"] = plain(answer["body"]); answer["sent"] = [(m, p, h, plain(b)) for m, p, h, b in answer["sent"]]
            except ValueError: pass
        return answer


def stored(seed, count):
    lib, plays = load_stored(); seen, cipher = collections.Counter(), Fernet(lib.LEDGER_KEY)
    ledger_id, ids = lib.template(TOP / "template")
    for number in range(seed, seed + count):
        s = plays.Scenario(number, ids); (TOP / "x").mkdir(exist_ok=True)
        # All use the key of the scenarios, so one at a time asks the provider. The fingerprints then agree too.
        kinds = [["native"], ["python"]] + ([] if "limits" in s.changes else [["native", "python"]]); sides = []
        for n, languages in enumerate(kinds): sides.append(Stored(TOP / "x" / str(n), languages, TOP / "template", ledger_id, s, lib, lib.PROVIDER_KEY))
        for at in range(s.r.randint(8, 24)):
            step = s.step()
            if "call" not in step:
                for w in sides: sql(w.path, step.get("ledger", [])); sql(w.keys, step.get("keys", []))
                continue
            turn, answers = s.r.randrange(2), []
            for w in sides: UPSTREAMS[lib.PROVIDER_KEY] = w.up; answers.append(w.call(w.sides[turn % len(w.sides)], step["call"]))
            for n, a in enumerate(answers[1:]): assert a == answers[0], (f"seed {number} step {at}", kinds[n + 1], step, answers[0], a)
            kind = step["call"]["method"] if "previous_response_id" not in step["call"]["body"] else "continue"
            seen[f"{kind} {answers[0]['status']}"] += 1; seen["sends"] += len(answers[0]["sent"])
            if kind in ("POST", "continue") and answers[0]["status"] == 200 and "@H" in answers[0]["body"]: s.published()
        dumps = [lib.dump(w.path, cipher) for w in sides]
        for d in dumps[1:]: assert d == dumps[0], (f"seed {number}", [(k, dumps[0][k], d[k]) for k in d if d[k] != dumps[0].get(k)])
        for w in sides: [g.stop() for g in w.sides]
        seen["pending"] += sum(r[3] is None for r in dumps[0]["attempts"]); seen["sequences"] += 1; shutil.rmtree(TOP / "x")
    print("stored", dict(sorted(seen.items())))


if __name__ == "__main__":
    CA = serve_provider(); fake.Provider.route_key = None
    mode, seed, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    if mode in ("batches", "stored"): {"batches": batches, "stored": stored}[mode](seed, count, *map(int, sys.argv[4:]))
    else:
        import objects_more; objects_more.run(mode, seed, count, sys.modules[__name__])
