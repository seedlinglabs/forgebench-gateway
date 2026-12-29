"""end_to_end.py BINARY [SECONDS]: the Python client, two real gateways, load, revocations, restarts.

BINARY is a lab build of gw-server with this feed. Synthetic keys, a fake provider, no network.
Exit status 1 if a request passed that began after its revocation was confirmed.
"""
import http.client, json, os, random, signal, socket, statistics, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "client"))
from grant_feed import Change, FeedError, Gateway, Grant, Publisher, Snapshot, digest_of

LEASE, TOKEN = 4, "synthetic-feed-token-0123456789abcdef"
CHAT = "/v1/chat/completions"
random.seed(30)
root = Path(tempfile.mkdtemp(prefix="p30-"))
root.chmod(0o700)


class Provider(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    body = json.dumps({"id": "c", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini", "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}).encode()

    def do_POST(self):
        self.rfile.read(int(self.headers["content-length"]))
        self.wfile.write(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n" % len(self.body) + self.body)

    def log_message(self, *_): ...


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


provider = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
provider.daemon_threads, provider.handle_error = True, lambda *_: None
threading.Thread(target=provider.serve_forever, daemon=True).start()


class Real:
    """One gateway process."""

    def __init__(self, name, tcp):
        self.port, self.name = port(), name
        self.feed = f"127.0.0.1:{port()}" if tcp else f"unix:{root}/{name}.sock"
        policy = root / f"{name}.policy.json"
        policy.write_text(json.dumps({"version": 1, "key_source": "external"}))
        env = {
            "FORGEBENCH_GATEWAY_POLICY": str(policy), "FORGEBENCH_GATEWAY_MODELS": json.dumps({"chat": "openai/gpt-4o-mini"}),
            "OPENAI_API_KEY": "synthetic-provider-key", "FORGEBENCH_GATEWAY_GRANT_FEED": self.feed, "FORGEBENCH_GATEWAY_GRANT_LEASE_S": str(LEASE),
        }
        if tcp:
            env["FORGEBENCH_GATEWAY_GRANT_FEED_TOKEN"] = TOKEN
        self.config = root / f"{name}.json"
        self.config.write_text(json.dumps({
            "listen": f"127.0.0.1:{self.port}", "upstream": f"http://127.0.0.1:{provider.server_port}", "workers": 2, "provider_key": "unused",
            "models": {}, "keys": [], "limits": {}, "price": {}, "valkey": "", "namespace": "", "env": env,
        }))
        self.address = f"http://{self.feed}" if tcp else self.feed
        self.gateway = Gateway(self.address, token=TOKEN if tcp else None, timeout=1.0, plain_loopback=tcp)
        self.start()

    def start(self):
        self.process = subprocess.Popen([sys.argv[1], "lab", str(self.config)], stderr=open(root / f"{self.name}.log", "a"))
        end = time.time() + 20
        while time.time() < end:
            try:
                return self.ask("GET", "/healthz")
            except OSError:
                time.sleep(0.02)
        raise SystemExit("the gateway did not start: " + (root / f"{self.name}.log").read_text()[-500:])

    def ask(self, method, path, key="", body=None):
        c = http.client.HTTPConnection("127.0.0.1", self.port, timeout=10)
        c.request(method, path, body, {"authorization": f"Bearer {key}", "content-type": "application/json"})
        r = c.getresponse()
        out = r.status, r.read()
        c.close()
        return out


class Database:
    """The control plane's. One counter numbers every change and every renewal."""

    def __init__(self):
        self.lock, self.revision, self.keys = threading.Lock(), 1, {f"key-{i}" for i in range(8)} | {f"idle-{i}" for i in range(2000)}

    def read(self):
        with self.lock:
            return Snapshot(self.revision, [self.grant(key) for key in self.keys])

    @staticmethod
    def grant(key):
        return Grant(digest_of(key), "client-" + key, ["chat"], [CHAT])

    def commit(self, add=(), revoke=()):
        with self.lock:
            self.keys |= set(add)
            self.keys -= set(revoke)
            self.revision += 1
            return Change(self.revision - 1, self.revision, add=[self.grant(k) for k in add], revoke=[digest_of(k) for k in revoke])


BODY = json.dumps({"model": "chat", "messages": [{"role": "user", "content": "hi"}]})
lock, stop = threading.Lock(), threading.Event()
confirmed: dict[str, float] = {}   # when the revocation of a key that is still revoked was confirmed
log: list[tuple[str, str, float, float, int]] = []
wrong: list[object] = []


def load(gateway, seed):
    pick, c = random.Random(seed), None
    while not stop.is_set():
        key = f"key-{pick.randrange(8)}"
        with lock:
            since = confirmed.get(key)
        begun = time.monotonic()
        try:
            c = c or http.client.HTTPConnection("127.0.0.1", gateway.port, timeout=10)
            c.request("POST", CHAT, BODY, {"authorization": f"Bearer {key}", "content-type": "application/json"})
            r = c.getresponse()
            r.read()
            status = r.status
        except (OSError, http.client.HTTPException):
            c, status = None, 0
            time.sleep(0.01)
        log.append((gateway.name, key, begun, time.monotonic(), status))
        if since is not None and status == 200:
            with lock:  # It counts unless the key was granted again meanwhile.
                if confirmed.get(key) == since:
                    wrong.append((gateway.name, key, begun - since))


def check(what, ok, detail=""):
    print(("ok    " if ok else "WRONG ") + what, detail, flush=True)
    if not ok:
        wrong.append(what)


gates = [Real("one", False), Real("two", True)]
db = Database()
for g in gates:
    check(f"{g.name}: not ready and 503 without grants", (g.ask("GET", "/health/readiness")[0], g.ask("POST", CHAT, "key-0", BODY)[0]) == (503, 503))
publisher = Publisher([g.gateway for g in gates], db.read, lease_seconds=LEASE, margin=1.0, patience=1.0)
check("first snapshot", len(publisher.sync().confirmed) == 2)
for g in gates:
    check(f"{g.name}: ready and serving", (g.ask("GET", "/health/readiness")[0], g.ask("POST", CHAT, "key-0", BODY)[0]) == (200, 200))
    check(f"{g.name}: no feed on the customer port", g.ask("GET", "/v1/grants", "key-0")[0] == 404 and g.ask("POST", CHAT, TOKEN, BODY)[0] == 401)
try:
    Gateway(gates[1].address, token="key-0" + "x" * 30, plain_loopback=True).status()
    check("a wrong token on the feed", False)
except FeedError as error:
    check("a wrong token on the feed", error.code == "token")

publishing = threading.Lock()


def renew():
    while not stop.wait(LEASE / 4):
        with publishing:
            publisher.send(db.commit())


threads = [threading.Thread(target=load, args=(g, i), daemon=True) for i in range(3) for g in gates] + [threading.Thread(target=renew, daemon=True)]
[t.start() for t in threads]


def revoke(key, timeout=20.0):
    begun = time.monotonic()
    with publishing:
        report = publisher.send(db.commit(revoke=[key]))
    if not report.done:
        report = publisher.wait(report.revision, timeout)
    now = time.monotonic()
    if report.done:
        with lock:
            confirmed[key] = now
    return report, begun, now


def grant(key):
    with lock:
        confirmed.pop(key, None)
    with publishing:
        publisher.send(db.commit(add=[key]))


seconds, times, last, rounds = float(sys.argv[2]) if len(sys.argv) > 2 else 20, [], [], 0
end = time.monotonic() + seconds
while time.monotonic() < end:
    key = f"key-{random.randrange(8)}"
    report, begun, now = revoke(key)
    check("revocation confirmed", report.done, report) if not report.done else None
    times.append(now - begun)
    time.sleep(0.05)
    late = [b - begun for _, k, b, _, s in log[-4000:] if k == key and s == 200 and b > begun]
    last.append(max(late, default=0.0))
    grant(key)
    rounds += 1
    time.sleep(0.02)
times.sort()
print(f"{rounds} revocations under load: to confirmed by both p50 {times[rounds // 2] * 1e3:.2f} p99 {times[int(rounds * 0.99)] * 1e3:.2f} max {times[-1] * 1e3:.2f} ms; last request let in p50 {statistics.median(last) * 1e3:.2f} max {max(last) * 1e3:.2f} ms after the decision")

# A slow upload that began while the key was good.
s = socket.create_connection(("127.0.0.1", gates[0].port))
s.sendall(f"POST {CHAT} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer key-1\r\ncontent-type: application/json\r\ncontent-length: {len(BODY)}\r\nconnection: close\r\n\r\n{BODY[:20]}".encode())
time.sleep(0.2)
revoke("key-1")
s.sendall(BODY[20:].encode())
check("an upload across the revocation is refused", s.makefile("rb").read(12).endswith(b"401"))
grant("key-1")

# Killed at any moment, with a revocation under way or not.
for i in range(6):
    victim, key = gates[i % 2], f"key-{i}"
    timer = threading.Timer(random.random() * 0.02, victim.process.send_signal, [signal.SIGKILL])
    timer.start()
    report, *_ = revoke(key, 0.3)
    timer.join()
    victim.process.wait()
    victim.start()
    with publishing:
        # Confirmed before the crash counts: until its next snapshot the new process refuses everything.
        report = publisher.wait(db.revision, 10)
        with lock:
            confirmed.setdefault(key, time.monotonic())
        before = victim.ask("POST", CHAT, key, BODY)[0]
        report = publisher.sync()
    after = [g.ask("POST", CHAT, key, BODY)[0] for g in gates] + [victim.ask("POST", CHAT, "idle-1", BODY)[0]]
    check(f"restart {i}: refused at once, then all have it again", before in (401, 503) and after == [401, 401, 200], f"{before} {after} {report.waiting}")
    grant(key)

# Stopped, not dead: it can't answer, and its lease goes on until its end.
gates[1].process.send_signal(signal.SIGSTOP)
report, begun, now = revoke("key-7", 0.5)
check("a stopped gateway is not taken for done", list(report.waiting) == [gates[1].address] and report.confirmed == (gates[0].address,), report)
report = publisher.wait(report.revision, 20)
with lock:
    confirmed["key-7"] = time.monotonic()
check("done when its lease is over", report.lapsed == (gates[1].address,), f"after {time.monotonic() - begun:.1f} s")
gates[1].process.send_signal(signal.SIGCONT)
status = gates[1].ask("POST", CHAT, "key-7", BODY)[0]
check("back, it refuses", status in (401, 503), status)
time.sleep(LEASE)
check("and catches up", gates[1].gateway.status().revision == db.revision or gates[1].gateway.status().fresh)
check("the other client was served by both", all(g.ask("POST", CHAT, "key-6", BODY)[0] == 200 for g in gates))

# The control plane is gone.
stop.set()
time.sleep(LEASE + 1.2)
check("no renewal: 503 and not ready", all((g.ask("POST", CHAT, "key-6", BODY)[0], g.ask("GET", "/health/readiness")[0]) == (503, 503) for g in gates))
for g in gates:
    g.process.send_signal(signal.SIGTERM)
    check(f"{g.name}: clean end", g.process.wait(30) == 0 and not (root / f"{g.name}.sock").exists())
    text = (root / f"{g.name}.log").read_text()
    check(f"{g.name}: nothing secret in the log", not any(x in text for x in ("key-", TOKEN, digest_of("key-1")[:16])))
counts = {}
for name, _, _, _, status in log:
    counts[status] = counts.get(status, 0) + 1
print(f"{len(log)} requests by status {counts}")
print("WRONG " + repr(wrong[:5]) if wrong else "no request passed after its revocation was confirmed")
sys.stdout.flush()
os._exit(bool(wrong))
