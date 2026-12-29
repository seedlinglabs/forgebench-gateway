"""Building blocks of the conformance suite: mock upstream, raw client, Valkey with a fault proxy, gateway process."""
import asyncio, base64, hashlib, json, os, queue, random, re, resource, secrets, select, shlex, signal, socket, struct, subprocess, sys, tempfile, threading, time
from pathlib import Path

CLAUDE = "claude-sonnet-4-5-20250929"
CHAT, MSGS, OTHER = "lab-chat", "lab-claude", "lab-other"
UPSTREAM = {CHAT: "gpt-4o-mini", MSGS: CLAUDE, OTHER: "gpt-4o"}
PROVIDER_KEY = "synthetic-provider"
P_CHAT, P_MSGS = "/v1/chat/completions", "/v1/messages"
LIMIT = 16 << 20
now = time.monotonic


class Incomplete(Exception): "The peer ended or stalled before the message was complete."


def free_port():
    with socket.socket() as s: s.bind(("127.0.0.1", 0)); return s.getsockname()[1]


def rst(s):
    try: s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
    except OSError: pass
    try: s.shutdown(socket.SHUT_RD)  # wake a thread that is blocked in recv, or the close stays pending
    except OSError: pass
    s.close()


# ---------------------------------------------------------------- raw HTTP reader shared by client and mock
class Wire:
    def __init__(self, sock, timeout=10):
        self.s, self.buf, self.eof, self.timeout = sock, b"", False, timeout
        sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); sock.settimeout(timeout)
    def send(self, *parts): self.s.sendall(b"".join(p.encode() if isinstance(p, str) else p for p in parts))
    def close(self):
        try: self.s.shutdown(socket.SHUT_RDWR)
        except OSError: pass
        self.s.close()
    def rst(self): rst(self.s)
    def fill(self, deadline=None):
        if self.eof: return False
        left = self.timeout if deadline is None else max(.001, deadline - now())
        self.s.settimeout(left)
        try: d = self.s.recv(262144)
        except TimeoutError: raise Incomplete(f"no data for {left:.1f}s") from None
        except OSError as e: self.eof = True; self.error = e; return False
        finally: self.s.settimeout(self.timeout)
        if not d: self.eof = True; return False
        self.buf += d; return True
    def until(self, mark, deadline=None):
        while (i := self.buf.find(mark)) < 0:
            if len(self.buf) > 1 << 20: raise Incomplete("header too large")
            if not self.fill(deadline): raise Incomplete(f"connection closed after {self.buf[:120]!r}")
        out, self.buf = self.buf[:i + len(mark)], self.buf[i + len(mark):]; return out
    def exact(self, n, deadline=None):
        parts, have = [self.buf], len(self.buf); self.buf = b""
        while have < n:
            if not self.fill(deadline): self.buf = b"".join(parts); raise Incomplete(f"connection closed after {have} of {n} bytes")
            parts.append(self.buf); have += len(self.buf); self.buf = b""
        d = b"".join(parts); self.buf = d[n:]; return d[:n]
    def head(self, deadline=None):
        raw = self.until(b"\r\n\r\n", deadline); lines = raw[:-4].split(b"\r\n"); hs = []
        for l in lines[1:]:
            k, _, v = l.partition(b":"); hs.append((k.decode("latin1").lower(), v.strip().decode("latin1")))
        return raw, lines[0].decode("latin1"), hs
    def chunk(self, deadline=None):
        size = self.until(b"\r\n", deadline)
        n = int(size.split(b";")[0], 16)
        d = self.exact(n, deadline) if n else b""
        if n:
            if self.exact(2, deadline) != b"\r\n": raise Incomplete("bad chunk end")
        else:
            while self.until(b"\r\n", deadline) != b"\r\n": pass
        return d
    def gone(self, timeout):
        """Seconds until the peer closed, or None."""
        start = now()
        while (left := start + timeout - now()) > 0:
            r, _, _ = select.select([self.s], [], [], left)
            if r:
                try: d = self.s.recv(65536)
                except OSError: return now() - start
                if not d: return now() - start
        return None


def vals(headers, name): return [v for k, v in headers if k == name]


# ---------------------------------------------------------------- mock upstream
class Req:
    def json(self): return json.loads(self.body)
    def get(self, name): v = vals(self.headers, name); return v[0] if v else None


class Mock:
    def __init__(self):
        self.s = socket.socket(); self.s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); self.s.bind(("127.0.0.1", 0)); self.s.listen(2048)
        self.port = self.s.getsockname()[1]; self.reqs, self.conns, self.live, self.handler, self.lock = [], 0, set(), None, threading.Lock(); self.everything = []
        threading.Thread(target=self._accept, daemon=True).start()
    def reset(self):
        with self.lock: self.reqs, self.handler = [], None
    def drop_all(self):
        for w in list(self.live): w.rst()
    def _accept(self):
        while True:
            c, _ = self.s.accept(); self.conns += 1
            threading.Thread(target=self._serve, args=(c, self.conns), daemon=True).start()
    def _serve(self, c, n):
        w = Wire(c, 900); self.live.add(w)
        try:
            while True:
                r = Req(); r.conn = n
                try: r.raw, r.line, r.headers = w.head()
                except Incomplete: return
                r.method, r.path = (r.line.split(" ") + ["", ""])[:2]; r.done = False; r.t = now()
                with self.lock: self.reqs.append(r); handler = self.handler
                r.body = b""
                if vals(r.headers, "transfer-encoding"):
                    while d := w.chunk(): r.body += d
                elif cl := r.get("content-length"): r.body = w.exact(int(cl))
                r.done = True
                self.everything.append((r.raw, r.body if len(r.body) < 1 << 20 else r.body[:1 << 20]))
                if (handler or auto)(w, r) is False: return
        except (Incomplete, OSError, ValueError): pass
        finally: self.live.discard(w); w.close()


def usage_of(path, i=1000, o=50):
    return {"prompt_tokens": i, "completion_tokens": o, "total_tokens": i + o} if path == P_CHAT else {"input_tokens": i, "output_tokens": o}


def reply(status=200, body=b"", headers=(), ctype="application/json", cl=True):
    if not isinstance(body, bytes): body = json.dumps(body).encode()
    h = f"HTTP/1.1 {status} X\r\ncontent-type: {ctype}\r\n" + "".join(f"{k}: {v}\r\n" for k, v in headers)
    return (h + (f"content-length: {len(body)}\r\n" if cl else "") + "\r\n").encode() + body


def answer(path, text="hello", usage=(1000, 50), **extra):
    u = {} if usage is None else {"usage": usage if isinstance(usage, dict) else usage_of(path, *usage)}
    if path == P_CHAT:
        return {"id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": UPSTREAM[CHAT], "choices": [{"index": 0, "message": {"role": "assistant", "content": text}, "finish_reason": "stop"}], **u, **extra}
    return {"id": "msg_1", "type": "message", "role": "assistant", "model": CLAUDE, "content": [{"type": "text", "text": text}], "stop_reason": "end_turn", "stop_sequence": None, **u, **extra}


def cchunk(delta, finish=None, **extra):
    return {"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": UPSTREAM[CHAT], "choices": [{"index": 0, "delta": delta, "finish_reason": finish}], **extra}


def data(o): return b"data: " + (o if isinstance(o, bytes) else json.dumps(o, ensure_ascii=False).encode()) + b"\n\n"
def ev(o): return b"event: " + o["type"].encode() + b"\n" + data(o)


def events(path, words=("a ", "b ", "c "), usage=(1000, 50), done=True, include=True):
    """The upstream SSE events of a normal stream, one bytes object each."""
    if path == P_CHAT:
        out = [data(cchunk({"role": "assistant", "content": ""}))] + [data(cchunk({"content": w})) for w in words] + [data(cchunk({}, "stop"))]
        if usage and include: out.append(data({**cchunk({}), "choices": [], "usage": usage if isinstance(usage, dict) else usage_of(path, *usage)}))
        return out + ([b"data: [DONE]\n\n"] if done else [])
    u = usage or (None, None)
    start = {"id": "msg_1", "type": "message", "role": "assistant", "model": CLAUDE, "content": [], "stop_reason": None, "stop_sequence": None}
    if usage: start["usage"] = {"input_tokens": u[0], "output_tokens": 1}
    end = {"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}}
    if usage: end["usage"] = {"output_tokens": u[1]}
    return [ev({"type": "message_start", "message": start}), ev({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}), ev({"type": "ping"}),
            *(ev({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": w}}) for w in words),
            ev({"type": "content_block_stop", "index": 0}), ev(end)] + ([ev({"type": "message_stop"})] if done else [])


SSE_HEAD = b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"
def ch(b): return b"%x\r\n%s\r\n" % (len(b), b)
END = b"0\r\n\r\n"


def marker(req):
    m = re.search(rb"mark-[0-9a-f]+", req.body); return m[0].decode() if m else "hello"


def auto(w, r, usage=(1000, 50), text=None, delay=0):
    q = json.loads(r.body); text = text or marker(r)
    if delay: time.sleep(delay)
    if q.get("stream"):
        inc = r.path != P_CHAT or bool((q.get("stream_options") or {}).get("include_usage"))
        w.send(SSE_HEAD)
        for e in events(r.path, (text, " b", " c"), usage, include=inc): w.send(ch(e))
        w.send(END)
    else: w.send(reply(200, answer(r.path, text, usage)))


# ---------------------------------------------------------------- raw client
REQUEST_IDS = []  # (id list, status) for every response read
class Resp: pass


class Client(Wire):
    def __init__(self, port, timeout=10):
        super().__init__(socket.create_connection(("127.0.0.1", port), timeout=5), timeout); self.method = "POST"
    def start(self, deadline=None):
        r = Resp(); r.raw, line, r.headers = self.head(deadline)
        if not re.fullmatch(r"HTTP/1\.[01] \d{3}( .*)?", line): raise AssertionError(f"bad status line {line!r}")
        r.status = int(line.split()[1])
        if r.status == 100: return self.start(deadline)
        REQUEST_IDS.append((vals(r.headers, "x-request-id"), r.status))
        te, cl = vals(r.headers, "transfer-encoding"), vals(r.headers, "content-length")
        if te and cl or len(cl) > 1 or len(te) > 1: raise AssertionError(f"ambiguous response framing {te} {cl}")
        r.chunked, r.length = bool(te), int(cl[0]) if cl else None; r.body = b""; self.r, self.pend, self.ended = r, b"", False
        return r
    def finish(self, deadline=None):
        r = self.r
        if r.chunked:
            parts = [self.pend]; self.pend = b""
            while not self.ended:
                d = self.chunk(deadline); parts.append(d); self.ended = not d
            r.body = b"".join(parts)
        elif r.length is not None: r.body = self.exact(r.length, deadline)
        elif r.status not in (204, 304):
            while self.fill(deadline): pass
            if getattr(self, "error", None): raise Incomplete("connection reset in a close-delimited body")
            r.body, self.buf = self.buf, b""
        return r
    def read(self, timeout=None): d = now() + (timeout or self.timeout); self.start(d); return self.finish(d)
    def event(self, timeout=5):
        """Next SSE event of the response, or None at its clean end."""
        d, r = now() + timeout, self.r
        while True:
            m = re.search(rb"\r?\n\r?\n", self.pend)
            if m: out, self.pend = self.pend[:m.end()], self.pend[m.end():]; return out
            if self.ended:
                out, self.pend = self.pend, b""; return out or None
            if r.chunked:
                c = self.chunk(d); self.ended = not c; self.pend += c
            elif r.length is not None: self.pend += self.exact(r.length, d); self.ended = True
            elif self.buf: self.pend += self.buf; self.buf = b""
            elif not self.fill(d): self.ended = True
    def events(self, timeout=5):
        out = []
        while (e := self.event(timeout)) is not None: out.append(e)
        return out


def head(path, token=None, headers=(), body=None, auth="bearer", method="POST"):
    h = [f"{method} {path} HTTP/1.1", "host: gateway.test"]
    if token: h.append(f"authorization: Bearer {token}" if auth == "bearer" else f"x-api-key: {token}")
    if body is not None: h += ["content-type: application/json", f"content-length: {len(body)}"]
    return ("\r\n".join(h + [f"{k}: {v}" for k, v in headers]) + "\r\n\r\n").encode("latin1")


def enc(o): return o if isinstance(o, bytes) else json.dumps(o).encode()


# ---------------------------------------------------------------- Valkey and a proxy in front of it
class Store:
    """valkey-server with an append-only file, behind a TCP proxy that can lose replies."""
    def __init__(self, root):
        self.dir = Path(root) / "valkey"; self.dir.mkdir(); self.real, self.lose, self.saw = free_port(), None, 0; self.p = None; self.up()
        self.s = socket.socket(); self.s.bind(("127.0.0.1", 0)); self.s.listen(1024); self.port = self.s.getsockname()[1]
        threading.Thread(target=self._accept, daemon=True).start()
    def up(self):
        self.p = subprocess.Popen(["valkey-server", "--port", str(self.real), "--bind", "127.0.0.1", "--dir", str(self.dir), "--save", "", "--appendonly", "yes", "--maxmemory-policy", "noeviction", "--loglevel", "warning"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                with socket.create_connection(("127.0.0.1", self.real), 1) as c:
                    c.settimeout(1); c.sendall(b"PING\r\n")
                    if c.recv(100).startswith(b"+PONG"): return
            except OSError: pass
            time.sleep(.05)
        raise SystemExit("valkey-server did not start")
    def freeze(self): self.p.send_signal(signal.SIGSTOP)
    def thaw(self):
        if self.p.poll() is None: self.p.send_signal(signal.SIGCONT)
    def kill(self): self.p.kill(); self.p.wait()
    def heal(self):
        self.lose = None; self.thaw()
        if self.p.poll() is not None: self.up()
    def _accept(self):
        while True:
            c, _ = self.s.accept(); threading.Thread(target=self._pump, args=(c,), daemon=True).start()
    def _pump(self, c):
        armed = False
        try: u = socket.create_connection(("127.0.0.1", self.real), 5)
        except OSError: rst(c); return
        for x in (c, u): x.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1); x.settimeout(None)
        try:
            while True:
                for s in select.select([c, u], [], [])[0]:
                    d = s.recv(262144)
                    if not d: return
                    if s is c:
                        if self.lose and self.lose.encode() in d: armed = True
                        u.sendall(d)
                    elif armed: self.saw += 1; return  # the script ran, its reply is lost
                    else: c.sendall(d)
        except OSError: pass
        finally: c.close(); u.close()
    def cmd(self, *args):
        import redis
        with redis.Redis(port=self.real, socket_timeout=3) as r: return r.execute_command(*args)


# ---------------------------------------------------------------- ledger, through the Python gateway's own tools
def ledger(port):
    from forgebench_gateway.gateway_core.valkey_policy import primary
    return primary(environ={"FORGEBENCH_GATEWAY_BUDGET_URL": f"redis://127.0.0.1:{port}/0"})


async def provision(port, namespace):
    """Create this month's ledger. A store that is still loading its log is waited for."""
    from datetime import datetime, timezone
    from forgebench_gateway.gateway_core.valkey_budget import provision_month
    from redis.exceptions import BusyLoadingError, ConnectionError
    async with ledger(port) as client:
        for _ in range(300):
            try:
                if not (await client.info("persistence"))["loading"]: break
            except (BusyLoadingError, ConnectionError): pass
            await asyncio.sleep(.1)
        else: raise SystemExit("Valkey is still loading")
        await provision_month(client, namespace, datetime.now(timezone.utc).strftime("%Y-%m"))


# ---------------------------------------------------------------- gateway
class Gateway:
    def __init__(self, lab, clients, name="main", provision=True, upstream=None, config=None, wait=True):
        """clients: {id: dict(team, daily, monthly, team_daily, team_monthly, models, operations, expires_at)}"""
        self.lab, self.name, self.ns = lab, name, "conform-" + secrets.token_hex(4); self.port = free_port(); self.tokens, self.limits, self.team = {}, {}, {}; keys = []
        for c, o in clients.items():
            self.tokens[c] = "sk-lab-" + secrets.token_hex(24); team = o.get("team", "team-" + c); self.team[c] = team
            d = o.get("daily", 10**11); self.limits["client:" + c] = {"daily": d, "monthly": o.get("monthly", max(d, 10**12))}
            d = o.get("team_daily", 10**11); self.limits["team:" + team] = {"daily": d, "monthly": o.get("team_monthly", max(d, 10**12))}
            keys.append({"sha256": hashlib.sha256(self.tokens[c].encode()).hexdigest(), "client": c, "models": o.get("models", [CHAT, MSGS]), "operations": o.get("operations", [P_CHAT, P_MSGS]), "expires_at": o.get("expires_at")})
        self.config = {"listen": f"0.0.0.0:{self.port}", "upstream": upstream or f"http://127.0.0.1:{lab.mock.port}", "workers": 4, "provider_key": PROVIDER_KEY,
            "models": {CHAT: {"family": "openai", "model": UPSTREAM[CHAT]}, MSGS: {"family": "anthropic", "model": CLAUDE}, OTHER: {"family": "openai", "model": UPSTREAM[OTHER]}},
            "keys": keys, "team": self.team, "limits": self.limits, "price": {"input_per_token": 2, "output_per_token": 8}, "valkey": f"127.0.0.1:{lab.store.port}", "namespace": self.ns, **(config or {})}
        self.port = int(self.config["listen"].rpartition(":")[2])
        self.path = lab.root / f"{name}-{self.ns}.json"; self.path.write_text(json.dumps(self.config))
        if provision: asyncio.run(self._provision())
        self.p = None; self.spawn(wait)
    async def _provision(self):
        await provision(self.lab.store.real, self.ns)
    def spawn(self, wait=True):
        self.log = self.path.with_suffix(".log"); f = open(self.log, "ab")
        env = {k: v for k, v in os.environ.items() if k != "FORGEBENCH_GATEWAY_BUDGET_URL"}
        cmd = shlex.split(self.lab.cmd.replace("{config}", str(self.path)))
        self.p = subprocess.Popen(cmd, stdout=f, stderr=f, stdin=subprocess.DEVNULL, env=env, start_new_session=True, cwd=self.lab.cwd); self.lab.running.append(self)
        if not wait: return
        end = now() + self.lab.start_timeout; why = ""
        while now() < end:
            if self.p.poll() is not None: break
            try:
                c = Client(self.port, 2); c.send(head("/health/readiness", method="GET")); r = c.read(2); c.close()
                if r.status == 200: return
                why = f"readiness {r.status}"
            except (OSError, Incomplete, AssertionError, ValueError) as e: why = repr(e)
            time.sleep(.05)
        code = self.p.poll(); self.stop()
        raise RuntimeError(f"gateway {self.name} not ready (exit {code}, {why}); log: {self.tail()}")
    def tail(self, n=600): return self.log.read_text(errors="replace")[-n:]
    def alive(self): return self.p and self.p.poll() is None
    def stop(self):
        if self.p:
            try: os.killpg(self.p.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError): pass
            self.p.wait(10)
        if self in self.lab.running: self.lab.running.remove(self)
    # ledger as the Python tools read it
    def snap(self, client="demo"):
        async def go():
            from datetime import datetime, timezone
            from forgebench_gateway.gateway_core.valkey_budget import ValkeyCalendarBudget
            scopes = ("client:" + client, "team:" + self.team[client])
            async with ledger(self.lab.store.real) as c:
                b = ValkeyCalendarBudget(c, self.ns, daily={s: self.limits[s]["daily"] for s in scopes}, monthly={s: self.limits[s]["monthly"] for s in scopes})
                return [(s.committed, s.held) for s in await b.for_day(datetime.now(timezone.utc).date()).snapshots()]
        return asyncio.run(go())
    # requests
    def client(self, timeout=10): return Client(self.port, timeout)
    def call(self, path, body, client="demo", headers=(), auth="bearer", timeout=10, conn=None):
        c = conn or self.client(timeout)
        try: b = enc(body); c.send(head(path, self.tokens[client], headers, b, auth), b); return c.read(timeout)
        finally:
            if not conn: c.close()


class Lab:
    def __init__(self, cmd, cwd=None, start_timeout=30):
        self.root = Path(tempfile.mkdtemp(prefix="conform-")); self.cmd, self.cwd, self.start_timeout, self.running = cmd, cwd, start_timeout, []
        self.mock, self.store = Mock(), Store(self.root)
    def close(self):
        for g in list(self.running): g.stop()
        self.store.thaw(); self.store.kill()
