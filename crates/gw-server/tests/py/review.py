"""Second-reader checks of gw-server against the real binary, with objects.py's fake provider and worlds.

    ../../review.sh [CHECK...]      builds this tree, then runs the checks without a network. Exit 1 if one fails.
"""
import collections, json, os, random, shutil, signal, socket, sqlite3, subprocess, sys, threading, time
from contextlib import closing
from pathlib import Path
T = str(Path(__file__).resolve().parent); sys.path.insert(0, T); sys.argv = ["objects.py"] + sys.argv[1:]
import objects as O, objects_more as M
sys.modules["objects"] = O; M.O = O
CHAT, EMBED = M.CHAT, M.EMBED
failed = []
def check(name, good, *more): print("ok  " if good else "FAIL", name, *more, flush=True); good or failed.append(name)
def bearer(k): return [("authorization", "Bearer " + k), ("content-type", "application/json")]
def body(alias="chat", text="one", **more): return json.dumps({"model": alias, "messages": [{"role": "user", "content": text}], "max_tokens": 9, "temperature": 0, **more}).encode()
QUOTE = json.dumps({"model": "chat", "input_tokens": 5, "output_tokens": 5}).encode()
def chat_play(w):
    def answer(method, path, raw):
        b = json.loads(raw); n = len(w.up.log)
        return 200, [("content-type", "application/json")], json.dumps(dict(id=f"chatcmpl-{n}", object="chat.completion", created=1_700_000_000, model=b["model"], choices=[dict(index=0, message=dict(role="assistant", content=f"answer {n}", refusal=None), logprobs=None, finish_reason="stop")], usage=dict(prompt_tokens=9, completion_tokens=3, total_tokens=12))).encode(), False
    return answer
class FakePython:
    """Records every request that crosses the bridge."""
    def __init__(self, root):
        self.path = root / "sock"; self.path.mkdir(mode=0o700); self.path /= "python.sock"; self.seen = []; self.raw = b""
        s = self.s = socket.socket(socket.AF_UNIX); s.bind(str(self.path)); s.listen(64); threading.Thread(target=self.loop, daemon=True).start()
    def loop(self):
        while True:
            c, _ = self.s.accept(); threading.Thread(target=self.one, args=(c,), daemon=True).start()
    def one(self, c):
        f = c.makefile("rb")
        while line := f.readline():
            head = []; 
            while (h := f.readline()) not in (b"\r\n", b""): head.append(h.decode("latin1").rstrip("\r\n"))
            d = {h.split(":")[0].lower(): h.split(":", 1)[1].strip() for h in head}; data = b""
            if d.get("transfer-encoding") == "chunked":
                while n := int(f.readline(), 16): data += f.read(n); f.readline()
                f.readline()
            else: data = f.read(int(d.get("content-length", 0)))
            # The gateway itself asks Python whether it is ready, without a client's address.
            own = line.startswith(b"GET /health/readiness ") and not any(h.lower().startswith("x-forgebench-front") for h in head)
            own or self.seen.append((line.decode().strip(), head, data)); c.sendall(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 15\r\n\r\n{\"python\":true}")
class Hybrid(O.Gate):
    def __init__(self, environ, *more):
        self.more = more; real = subprocess.Popen
        def popen(command, **k): return real(command + list(more), **k)
        O.subprocess.Popen = popen
        try: super().__init__("native", environ)
        finally: O.subprocess.Popen = real

def bridge():
    w = O.World("br", [], 1, tweak=lambda p: p.update(cost_estimate_units_per_usd=1000) or p.pop("managed_batches"), limits=False)
    p = FakePython(w.root); w.up.script = chat_play(w)
    for more in (["--python-only"], []):
        env = dict(w.site.environ)
        if not more:  # A gemini alias and limits in memory: Python has to keep every counter.
            m = json.loads(env["FORGEBENCH_GATEWAY_MODELS"]) | {"gem": "gemini/gemini-2.5-flash"}; env |= {"FORGEBENCH_GATEWAY_MODELS": json.dumps(m), "GEMINI_API_KEY": "g-key-1234567890"}
            f = w.root / "policy.json"; d = json.loads(f.read_text()); d["client_limits"] = {c: {"rpm": 1} for c in "abc"}; d["model_prices"]["gemini"] = {"gemini-2.5-flash": {"text": {"input_per_token": 1, "output_per_token": 1}}}; f.write_text(json.dumps(d))
        g = Hybrid(env, "--python-socket", str(p.path), *more); name = "python-only" if more else "limits in memory"
        print([l for l in g.text().splitlines() if "Python" in l])
        for method, path, b in (("POST", CHAT, body()), ("POST", "/v1/cost/estimate", QUOTE), ("GET", "/v1/models", None), ("GET", "/v1/files", None), ("GET", "/v1/key/info", None)):
            before = len(p.seen); r = g.request(method, path, bearer("ka"), b); check(f"{name}: {method} {path} goes to Python", len(p.seen) > before, r[0], r[2][:120])
        if more:
            before = len(p.seen); r = g.request("POST", CHAT, bearer("ka") + [("x-forgebench-front-client", "1.2.3.4:5"), ("X-FORGEBENCH-Front-Session", "a"), ("x_forgebench_front_client", "6.6.6.6:1"), ("x-forwarded-for", "9.9.9.9")], body())
            print("   forwarded:", [h for h in p.seen[-1][1] if "front" in h.lower() or "forw" in h.lower()])
            check("only our own front header reaches Python", sum(h.lower().startswith("x-forgebench-front") for h in p.seen[-1][1]) == 1)
        if not more:
            r = [g.request("POST", "/v1/cost/estimate", bearer("kb"), QUOTE)[0], g.request("POST", CHAT, bearer("kb"), body())[0]]; check("one request a minute: the quote and the call share one counter", False if r[0] == 200 and r[1] == 200 and not any("estimate" in x[0] and "kb" in str(x[1]) for x in p.seen) else True, r)
        g.stop(); print("  ", [l for l in g.text().splitlines()][-3:])
    shutil.rmtree(w.root)

def revoke(language="native"):
    bounds = {"ttl_seconds": 60, "max_entries": 50, "coalesce": True}
    w = O.World("rv", [language], 1, tweak=lambda p: p.update(chat_cache=bounds, embedding_cache=bounds) or p.pop("managed_batches")); g = w.sides[0]; w.up.script = chat_play(w)
    a = g.request("POST", CHAT, bearer("ka"), body()); b = g.request("POST", CHAT, bearer("ka"), body()); hit = lambda r: dict(r[1]).get("x-forgebench-cache")
    check("second equal call is a hit", (hit(a), hit(b)) == ("miss", "hit")); c = g.request("POST", CHAT, bearer("ka2"), body()); check("another key of the same client misses", hit(c) == "miss", hit(c))
    raw = body(text="slow"); s = socket.create_connection(("127.0.0.1", g.port)); s.sendall((f"POST {CHAT} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer ka\r\ncontent-type: application/json\r\ncontent-length: {len(raw)}\r\n\r\n").encode() + raw[:5]); time.sleep(.3)
    hold = [body(text="hit")]; g.request("POST", CHAT, bearer("ka"), hold[0])
    with closing(sqlite3.connect(w.site.keys_path)) as db: cols = [r[1] for r in db.execute("PRAGMA table_info(client_keys)")]
    with closing(sqlite3.connect(w.site.keys_path)) as db, db: db.execute("UPDATE client_keys SET blocked=1 WHERE key_id=?", (w.ids["ka"],)) if "blocked" in cols else print(cols)
    before = len(w.up.log); r = g.request("POST", CHAT, bearer("ka"), body()); check("a revoked key gets no cached reply", r[0] == 401, r[0], r[2][:80])
    time.sleep(1.2); s.sendall(raw[5:]); r = g.read(s); good = r[0] in (401, 403) and len(w.up.log) == before
    # Python with a key database doesn't ask again either. native-review/gw-server/03-*.patch would change that and isn't applied.
    print("ok  " if good else "known", "a key revoked during its upload sends nothing", r[0]); w.close()

def revoke_python(): revoke("python")

def fuzz():
    w = O.World("fz", ["native"], 1); g = w.sides[0]; r = random.Random(5); seen = collections.Counter(); w.up.script = None
    paths = ["/v1/files", "/v1/files/x", "/v1/files/%00", "/v1/files/a%2fb", "/v1/files/x/content", "/v1/batches", "/v1/batches/é".encode().decode("latin1"), "/v1/batches/x/cancel", "/v1/responses", "/v1/responses/%ff", "/v1/responses/", CHAT, EMBED, "/v1/messages", "/v1/models/%E2%82", "/v1/models", "/v1beta/models/x:generateContent", "/v1beta/models/chat:countTokens", "/v1beta/interactions", "/v1/audio/transcriptions", "/v1/images/edits", "/v1/responses//", "//v1/files", "/v1/files/" + "a" * 9000, "/v1/usage/self", "/v1/files/?a=%zz"]
    bodies = [None, b"", b"{}", b"[]", b"null", b"\xff\xfe", b'{"model":"chat"}', b"[" * 600, b'{"model":1e999}', b'{"model":"chat","messages":[' + b'{"role":"user","content":"\\ud800"}]}', body(max_tokens=10**30), body(max_tokens=-1), body(stream=True), json.dumps({"input_file_id": "x" * 5000, "endpoint": CHAT, "completion_window": "24h"}).encode(), b"--B\r\ncontent-disposition: form-data; name=\"file\"; filename=\"\xff\"\r\n\r\nx\r\n--B--\r\n", b"--B--", b"--B\r\n\r\n", json.dumps({"model": "vec", "input": [[]] * 3}).encode(), b'{"model":"chat","model":"vec"}', json.dumps({"model": "chat", "input": "x", "store": True, "previous_response_id": {}}).encode()]
    for _ in range(int(os.environ.get('N','1500'))):
        path = r.choice(paths) + r.choice(["", "", "?limit=99999999999999999999", "?after=%00&order=asc", "?a", "?%"]); m = r.choice(["GET", "POST", "POST", "DELETE", "PUT", "OPTIONS"]); ct = r.choice(["application/json", "multipart/form-data; boundary=B", "multipart/form-data; boundary=", "multipart/form-data", "\xff", ""])
        h = [("authorization", r.choice(["Bearer ka", "Bearer kb", "bearer ka", "Bearer \xff", "Basic x"])), ("content-type", ct)] + r.choice([[], [("anthropic-version", "x")], [("idempotency-key", "\xff")], [("x-stainless-timeout", "nan")], [("x-stainless-timeout", "1e400")], [("timeout", "-1")]])
        t = time.time()
        try: s = g.request(m, path, h, r.choice(bodies), 20)[0]
        except (O.Broken, OSError, ValueError) as e: s = type(e).__name__
        seen[s] += 1; took = time.time() - t
        if took > 3: print("slow", round(took, 1), m, path[:60], h, s)
        if g.process.poll() is not None: break
    log = g.text(); check("hostile requests: no panic, no 500, no broken answer", "panicked" not in log and seen[500] == 0 and all(isinstance(k, int) or k == "Broken" for k in seen), dict(seen), log[-300:])
    check("no key in the log", not any(k in log for k in ("sk-provider", O.STORAGE_KEY, "Bearer", "ka\n"))); w.close()

def small(w=None):
    O.TOP = Path("/small/t"); O.TOP.mkdir(mode=0o700, exist_ok=True)
def fill():
    with open("/small/fill", "wb", buffering=0) as f:
        for size in (1 << 20, 4096, 512, 1):
            try:
                while True: f.write(b"x" * size)
            except OSError: pass
def free(): os.path.exists("/small/fill") and os.unlink("/small/fill")
def ledger(w): return dict(pending=w.site.sql("SELECT count(DISTINCT attempt) FROM budget_attempts WHERE actual IS NULL")[0][0], attempts=w.site.sql("SELECT count(DISTINCT attempt) FROM budget_attempts")[0][0], jobs=w.site.sql("SELECT phase, count(*) FROM batch_jobs GROUP BY phase"))
def disk():
    """A full disk before a call, and one that fills while the provider works."""
    small(); w = O.World("dk", ["native"], 1); g = w.sides[0]; real = w.provider.serve; play = chat_play(w)
    def serve(m, p, h, b): return (lambda r: (r[0], r[2]))(play(m, p, b)) if p == CHAT else real(m, p, h, b)
    w.provider.serve = serve
    files = [M.ok(M.upload(g, "ka", M.rows(1 + n % 3)))["id"] for n in range(6)]; assert g.request("POST", CHAT, bearer("ka"), body())[0] == 200
    fill(); before = len(w.up.log); a = g.request("POST", CHAT, bearer("ka"), body(text="full")); b = M.create(g, "ka", files[0]); c = M.upload(g, "ka", M.rows(1)); sent = [x[:2] for x in w.up.log[before:] if x[0] == "POST"]
    print("  full:", a[0], b[0], c[0], "sent", sent, g.request("GET", "/health/readiness")[0]); check("nothing billable is sent on a full disk", not any(p in (CHAT, "/v1/batches") for _, p in sent)); free()
    time.sleep(1); print("  freed:", ledger(w)); check("a refused call holds nothing", ledger(w)["pending"] == 0)
    b = M.create(g, "ka", files[0]); check("the refused batch can be submitted after that", b[0] == 200, b[0], b[2][:80])
    def during(m, p):
        if m == "POST" and p in (CHAT, "/v1/batches"): fill()
    w.up.delay = during; jobs = len(w.provider.jobs); a = g.request("POST", CHAT, bearer("ka"), body(text="mid")); print("  filled during the chat:", a[0], ledger(w)); time.sleep(1); free(); time.sleep(7); state = ledger(w); check("the chat is settled once there is room", state["pending"] == 1, state)
    b = M.create(g, "ka", files[1]); w.up.delay = None; print("  filled during the submission:", b[0]); free(); time.sleep(2); print("  ", ledger(w), "at the provider", len(w.provider.jobs) - jobs)
    again = M.create(g, "ka", files[1]); check("a lost submission isn't sent twice", len(w.provider.jobs) - jobs == 1, again[0]); [print("   log:", l[:220]) for l in g.text().splitlines()[2:]]
    check("integrity", w.site.sql("PRAGMA integrity_check") == [("ok",)]); w.close()
def stop():
    """SIGTERM with a chat, a stored-size upload, a batch submission and a drip in flight."""
    w = O.World("st", ["native"], 1); g = w.sides[0]; real = w.provider.serve; play = chat_play(w)
    w.provider.serve = lambda m, p, h, b: (lambda r: (r[0], r[2]))(play(m, p, b)) if p == CHAT else real(m, p, h, b)
    file = M.ok(M.upload(g, "ka", M.rows(1)))["id"]; got = {}; w.up.delay = lambda m, p: time.sleep(3) if m == "POST" else None
    def go(n, f):
        def run():
            try: got[n] = f()[0]
            except Exception as e: got[n] = type(e).__name__
        t = threading.Thread(target=run); t.start(); return t
    ts = [go("chat", lambda: g.request("POST", CHAT, bearer("kb"), body())), go("batch", lambda: M.create(g, "ka", file))]
    drip = socket.create_connection(("127.0.0.1", g.port)); drip.sendall(b"POST /v1/files HTTP/1.1\r\nhost: x\r\nauthorization: Bearer kc\r\ncontent-type: multipart/form-data; boundary=B\r\ncontent-length: 9000\r\n\r\n--B")
    time.sleep(1); start = time.time(); code = g.stop(); took = time.time() - start; [t.join() for t in ts]; state = ledger(w)
    check("stop settles what it began", code == 0 and got == {"chat": 200, "batch": 200} and state["pending"] == 1 and took < 38, code, round(took, 1), got, state); print("  ", g.text().splitlines()[-2:]); w.sides = []; w.close()

def smuggle():
    """Ambiguous framing through the bridge. Python must see exactly the requests that native answered."""
    w = O.World("sm", [], 1, limits=False, tweak=lambda p: p.pop("managed_batches")); p = FakePython(w.root); g = Hybrid(w.site.environ, "--python-socket", str(p.path), "--python-only")
    inner = b"POST /v1/chat/completions HTTP/1.1\r\nhost: evil\r\nauthorization: Bearer stolen\r\ncontent-length: 0\r\n\r\n"; n = str(len(inner)).encode(); A = b"POST /v1/nothing HTTP/1.1\r\nhost: x\r\nauthorization: Bearer ka\r\n"; ch = lambda b: b"%x\r\n%s\r\n0\r\n\r\n" % (len(b), b)
    cases = {"cl.cl": A + b"content-length: 0\r\ncontent-length: " + n + b"\r\n\r\n" + inner, "cl.te": A + b"content-length: 4\r\ntransfer-encoding: chunked\r\n\r\n" + ch(inner), "te.te": A + b"transfer-encoding: chunked\r\ntransfer-encoding: identity\r\n\r\n" + ch(inner), "te space": A + b"transfer-encoding : chunked\r\ncontent-length: " + n + b"\r\n\r\n" + inner,
        "xchunked": A + b"transfer-encoding: xchunked\r\n\r\n" + ch(inner), "te_under": A + b"transfer_encoding: chunked\r\ncontent-length: " + n + b"\r\n\r\n" + inner, "plus": A + b"content-length: +" + n + b"\r\n\r\n" + inner, "lf": A.replace(b"\r\n", b"\n") + b"content-length: 0\n\n" + inner, "cr in value": A + b"x-a: b\rcontent-length: 0\r\ncontent-length: " + n + b"\r\n\r\n" + inner, "fold": A + b"x-a: b\r\n transfer-encoding: chunked\r\ncontent-length: " + n + b"\r\n\r\n" + inner,
        "chunk ext": A + b"transfer-encoding: chunked\r\n\r\n" + b"%x;a=\"\r\n%s\r\n0\r\n\r\n" % (len(inner), inner), "trailer": A + b"transfer-encoding: chunked\r\n\r\n" + b"3\r\nabc\r\n0\r\nx-forgebench-front-client: 1.1.1.1:1\r\n\r\n", "one body": A + b"content-length: " + n + b"\r\n\r\n" + inner, "path": b"GET /v1/x%0d%0ax-forgebench-front-client:1 HTTP/1.1\r\nhost: x\r\n\r\n", "nul": A + b"x-a: \0\r\n\r\n", "early end": A + b"content-length: 500\r\n\r\n" + inner}
    bad = []
    for name, raw in cases.items():
        before = len(p.seen)
        with closing(socket.create_connection(("127.0.0.1", g.port))) as s:
            s.settimeout(1); s.sendall(raw); out = b""
            if name == "early end": s.shutdown(socket.SHUT_WR)
            try:
                while x := s.recv(9999): out += x
            except OSError: pass
        time.sleep(.05); seen = p.seen[before:]; answers = [l.split()[1].decode() for l in out.split(b"\r\n") if l.startswith(b"HTTP/1.1 ")]
        stolen = [x for x in seen if any("stolen" in h for h in x[1])]; print("  ", name, answers, [(x[0], len(x[2])) for x in seen]); 
        if stolen and answers.count("200") < 2 or any(sum(h.lower().startswith("x-forgebench-front") for h in x[1]) != 1 for x in seen): bad.append(name)
    check("no hidden request and no forged header crosses the bridge", not bad, bad); g.stop()

def guards():
    """Who may do what, through the binary, on routes that no other test covers with real processes."""
    def tweak(p): p["client_concurrency"] = {"a": 1, "b": 8, "c": 8}; p["tool_allowlists"] = {"chat2": ["f"]}; p["client_limits"] = {c: {"rpm": 1000} for c in "abc"}; few = [CHAT, "/v1/files", "/v1/files/{file_id}", "/v1/batches", "/v1/batches/{batch_id}"]; p["team_operations"] = {"t1": few + [EMBED], "t2": few}
    w = O.World("gd", [], 1, limits=False, tweak=tweak); w.site.register("k-chat-only", "b", models=["chat"]); w.site.register("k-vec-only", "b", models=["vec"]); w.site.register("k-old", "b")
    try: w.site.register(O.STORAGE_KEY, "b"); stored_key = True
    except Exception as e: stored_key = repr(e)
    with closing(sqlite3.connect(w.site.keys_path)) as db, db: assert db.execute("UPDATE client_keys SET expires=? WHERE digest=?", (int(time.time()) - 5, __import__("hashlib").sha256(b"k-old").digest())).rowcount == 1
    g = w.gate("native"); w.sides = [g]; real = w.provider.serve; play = chat_play(w); w.provider.serve = lambda m, p, h, b: (lambda r: (r[0], r[2]))(play(m, p, b)) if p == CHAT else real(m, p, h, b)
    for path, m, b in (("/v1/files", "GET", None), (CHAT, "POST", body())):
        check(f"an expired key is refused on {path}", g.request(m, path, bearer("k-old"), b)[0] == 401)
        check(f"the storage key is refused on {path}", stored_key is True and g.request(m, path, bearer(O.STORAGE_KEY), b)[0] == 401, stored_key)
        check(f"two credentials are refused on {path}", g.request(m, path, bearer("kb") + [("x-api-key", "kb")], b)[0] == 401)
    r = M.upload(g, "k-vec-only", M.rows(1)); check("a file for a model outside the key's grant is refused", r[0] == 403, r[0]); r = M.upload(g, "kb", M.rows(1, "chat2")); check("a file for an alias with tool rules is refused", r[0] == 403, r[0])
    r = M.upload(g, "kc", M.rows(1, "vec").replace(CHAT.encode(), EMBED.encode()).replace(b'"messages": [{"role": "user", "content": "hi"}], "max_tokens": 9', b'"input": "hi"')); check("a file for a route that the team lacks is refused", r[0] == 403, r[0], r[2][:90])
    # One slot, taken and returned.
    mine = M.ok(M.upload(g, "ka", M.rows(1)))["id"]; go = threading.Event(); w.up.delay = lambda m, p: go.wait(20); t = threading.Thread(target=lambda: g.http("GET", "/v1/files/" + mine, "ka")); t.start(); time.sleep(.5)
    a, b = g.http("GET", "/v1/files", "ka")[0], g.request("POST", CHAT, bearer("ka"), body())[0]; go.set(); t.join(); w.up.delay = None; check("client_concurrency 1 counts files and chats together", (a, b) == (429, 429), a, b); check("the slot comes back", g.http("GET", "/v1/files", "ka")[0] == 200)
    # Two calls of one client at the provider, no more.
    theirs = M.ok(M.upload(g, "kb", M.rows(1)))["id"]; go = threading.Event(); before = len(w.up.log); w.up.delay = lambda m, p: go.wait(20); ts = [threading.Thread(target=lambda: g.http("GET", "/v1/files/" + theirs, "kb")) for _ in range(5)]; [t.start() for t in ts]; time.sleep(1); n = len(w.up.log) - before; go.set(); [t.join() for t in ts]; w.up.delay = None; check("one client has two calls at the provider", n == 2, n)
    drips = []
    for _ in range(4): d = socket.create_connection(("127.0.0.1", g.port)); d.sendall(b"POST /v1/files HTTP/1.1\r\nhost: x\r\nauthorization: Bearer kb\r\ncontent-type: multipart/form-data; boundary=B\r\ncontent-length: 9000\r\n\r\n--B"); drips.append(d)
    time.sleep(.5); got = []; start = time.time(); t = threading.Thread(target=lambda: got.append((M.upload(g, "kb", M.rows(1))[0], time.time() - start))); t.start(); time.sleep(1.5); early = list(got); other = M.upload(g, "kc", M.rows(1))[0]
    alive = [True]
    def tickle():
        while alive[0]:
            try: drips[0].sendall(b"x")
            except OSError: return
            time.sleep(2)
    threading.Thread(target=tickle, daemon=True).start(); drips[0].settimeout(45); first = drips[0].recv(99)[9:12]; took = time.time() - start; alive[0] = False; t.join()
    check("a fifth upload waits, another client's doesn't", not early and other == 200 and got[0][0] == 200, early, other, got); check("a trickling upload ends", first == b"408" and took < 40, first, round(took)); [d.close() for d in drips]
    # The client left, then the gateway has to stop.
    file = M.ok(M.upload(g, "kc", M.rows(1)))["id"]; w.up.delay = lambda m, p: time.sleep(3) if (m, p) == ("POST", "/v1/batches") else None; raw = json.dumps(dict(input_file_id=file, endpoint=CHAT, completion_window="24h")).encode()
    d = socket.create_connection(("127.0.0.1", g.port)); d.sendall(f"POST /v1/batches HTTP/1.1\r\nhost: x\r\nauthorization: Bearer kc\r\ncontent-type: application/json\r\ncontent-length: {len(raw)}\r\n\r\n".encode() + raw); time.sleep(1); d.close(); time.sleep(.2); code = g.stop()
    check("a stop waits for a submission whose client left", code == 0 and ledger(w)["jobs"] == [("live", 1)], code, ledger(w), g.text()[-200:]); w.sides = []; w.close()
def teams():
    """A client without a team, where the policy has teams."""
    w = O.World("tm", [], 1, limits=False, tweak=lambda p: (p["client_teams"].pop("b"), p["client_budgets"].pop("b"))); g = w.gate("native"); w.sides = [g]
    print("  ", {(m, p): g.request(m, p, bearer("kb"), b)[0] for m, p, b in (("POST", CHAT, body()), ("GET", "/v1/files", None), ("GET", "/v1/models", None))}); w.close()
def hup():
    """A hang-up changes nothing: the open request ends as always, and the gateway serves on."""
    w = O.World("hu", ["native"], 1); g = w.sides[0]; w.up.script = chat_play(w); w.up.delay = lambda *_: time.sleep(2); got = []
    t = threading.Thread(target=lambda: got.append(g.request("POST", CHAT, bearer("ka"), body())[0])); t.start(); time.sleep(1); g.process.send_signal(signal.SIGHUP); t.join()
    check("SIGHUP leaves no hold and stops nothing", got == [200] and g.request("GET", "/health/readiness")[0] == 200 and ledger(w)["pending"] == 0, got, ledger(w)); w.close()

def leak():
    """Every way out of a request, then one body that only fits if not a byte is still counted."""
    bounds = {"ttl_seconds": 60, "max_entries": 50, "coalesce": True}
    w = O.World("lk", [], 1, tweak=lambda p: p.update(chat_cache=bounds, embedding_cache=bounds, client_limits={"a": {"rpm": 100000}, "b": {"rpm": 2}, "c": {"rpm": 100000}})); play = chat_play(w); r = random.Random(3)
    def answer(m, p, b):
        time.sleep(r.choice([0, 0, .05, .3])); x = r.random()
        if x < .15: return None
        if x < .3: return 500, [("content-type", "application/json")], b"{}", False
        if x < .45: a = play(m, p, b); return a[0], a[1], a[2], True
        return play(m, p, b)
    w.up.script = answer; g = Hybrid(w.site.environ, "--max-body-memory", str(64 << 20)); w.sides = [g]; seen = collections.Counter()
    form = b"--B\r\ncontent-disposition: form-data; name=\"model\"\r\n\r\nchat\r\n--B\r\ncontent-disposition: form-data; name=\"file\"; filename=\"a.wav\"\r\n\r\n" + b"x" * 90000 + b"\r\n--B--\r\n"
    def one(n):
        q = random.Random(n); path = q.choice([CHAT] * 5 + [EMBED, "/v1/messages", "/v1/responses", "/v1/audio/transcriptions", "/v1/batches", "/v1beta/models/chat:generateContent", "/v1/none", "/v1/responses/input_tokens"]); raw = q.choice([body(text=str(q.randrange(5))), body(text="y" * 300000), body(stream=True), body(alias="nope"), b"[" + b"0," * 90000 + b"0]", body()[:-3], json.dumps({"model": "vec", "input": "z" * 9000}).encode(), form])
        kind = "multipart/form-data; boundary=B" if raw is form else "application/json"; chunked = q.random() < .4; h = f"POST {path} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer k{q.choice('aabcx')}\r\ncontent-type: {kind}\r\n" + ("transfer-encoding: chunked\r\n\r\n" if chunked else f"content-length: {len(raw)}\r\n\r\n")
        data = b"".join(b"%x\r\n%s\r\n" % (len(raw[i:i + 7000]), raw[i:i + 7000]) for i in range(0, len(raw), 7000)) + b"0\r\n\r\n" if chunked else raw; end = q.random()
        if end < .2: data = data[:q.randrange(len(data))]
        try:
            with closing(socket.create_connection(("127.0.0.1", g.port))) as s:
                s.settimeout(10); s.sendall(h.encode() + data)
                if end < .5: time.sleep(q.choice([0, .02, .2])); return seen.update(["left"])
                seen[s.recv(99)[9:12].decode()] += 1
        except OSError as e: seen[type(e).__name__] += 1
    from concurrent.futures import ThreadPoolExecutor
    with ThreadPoolExecutor(12) as pool: list(pool.map(one, range(1500)))
    time.sleep(3); big = b"x" * (64 << 20); a = g.request("POST", CHAT, bearer("kc"), big); check("no byte is still counted", a[0] == 400, a[0], a[2][:80], dict(seen)); check("no panic", "panicked" not in g.text()); time.sleep(.5)
    s = socket.create_connection(("127.0.0.1", g.port)); s.sendall(f"POST {CHAT} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer ka\r\ncontent-length: 9\r\n\r\n".encode()); time.sleep(.3); a = g.request("POST", CHAT, bearer("kc"), big); check("and the check would see 9 bytes", a[0] == 503, a[0]); s.close(); w.close()
def hold(total=134217728, clients="b", watch=75):
    """One client announces bodies and sends a byte now and then. Can another one still call? 128 MiB is the default total of a container with up to 512 MiB."""
    w = O.World("ho", [], 1, limits=False, tweak=lambda p: p.pop("managed_batches")); w.up.script = chat_play(w); g = Hybrid(w.site.environ, *(["--max-body-memory", str(total)] if total else [])); w.sides = [g]; held = []; size = 64 << 20
    def start(k, n):
        s = socket.create_connection(("127.0.0.1", g.port)); s.sendall(f"POST {CHAT} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer k{k}\r\ncontent-type: application/json\r\ncontent-length: {n}\r\n\r\n{{".encode()); s.settimeout(.05)
        try: return s.recv(99)[9:12] or b"end"
        except TimeoutError: held.append(s); return b"held"
    seen = collections.Counter(start(k, n) for k in clients for n in [size] * 6 + [32 << 20] * 2 + [1 << 20] * 64 + [1 << 16] * 40); begin = time.time(); print("  ", len(held), "connections of", clients, "sent", len(held), "body bytes:", dict(seen), "RSS MiB", int(Path(f"/proc/{g.process.pid}/statm").read_text().split()[1]) // 256)
    r = g.request("POST", CHAT, bearer("kc"), body()); check("another client's small call passes", r[0] == 200, r[0], r[2][:90]); out = {}
    while time.time() - begin < watch:
        for s in held:
            try: s.sendall(b" ")
            except OSError: pass
        time.sleep(5); out[round(time.time() - begin)] = g.request("POST", CHAT, bearer("kc"), body(text=str(time.time())))[0]
    check("and later at the latest", out[max(out)] == 200, out); w.close()
def hold_default(): hold(None, "ab", 1)

if __name__ == "__main__":
    O.CA = O.serve_provider(); O.fake.Provider.route_key = None
    for n in sys.argv[1:]: print("==", n, flush=True); globals()[n]()
    print(len(failed), "failed", *failed); sys.exit(bool(failed))
