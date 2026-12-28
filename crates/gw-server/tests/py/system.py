"""The gateway as a complete system: real processes, TLS, restarts and faults, and then every request is accounted for.

    ../../system.sh bridge|valkey|outage|tls|rolling|switch|soak [SECONDS]      Exit 1 if a check fails.

Every request has a number. An output token costs UNIT and an input token 1. The output limit is `number + 10` and the provider
reports `number` output tokens, so each row of the ledger says which request it belongs to and what it must have cost. The models are ones
whose real limits nobody lists, so that no table of them changes these numbers.

RULES names what the build under test has to do. The default is all of them, and an older build needs fewer, or RULES= for none:
  busy     429, 529 and OpenAI's 503 with server_is_overloaded give the hold back. Any other error keeps it.
  left     A client that leaves a stream pays for the input and for what had arrived, and gets the rest back.
  strict   A hold is at least the bytes of the body plus the whole output limit.
  codes    A full budget is 429 budget_busy with retry-after while calls run, and insufficient_quota with x-should-retry: false when it is spent.
Real Python is wt-rc5. The provider's names lead to this container, and there is no network.
"""
import asyncio, collections, contextlib, hashlib, json, os, random, re, signal, socket, sqlite3, ssl, subprocess, sys, tempfile, time
from datetime import datetime, timezone
from pathlib import Path

import aiohttp, certifi

HERE = Path(__file__).resolve().parent; RC5 = str(HERE.parents[4] / "wt-rc5"); sys.path.insert(0, RC5)
BINARY = os.environ.get("BINARY", "/target/gw-system"); TOP = Path(tempfile.mkdtemp(dir=os.environ.get("SYSTEM_DIR", "/dev/shm"))); TOP.chmod(0o700)
CHAT, MSGS, CLAUDE, UNIT = "/v1/chat/completions", "/v1/messages", "claude-lab-1", 4096
PATHS = {"chat": CHAT, "stream": CHAT, "messages": MSGS, "mstream": MSGS}
CERT = {k: str(TOP / v) for k, v in dict(ca="ca.pem", cert="leaf.pem", key="leaf.key").items()}
failed = []; RULES = os.environ.get("RULES", "busy left strict codes").split()


def check(name, good, *more): print("ok  " if good else "FAIL", name, *more, flush=True); good or failed.append(name)
def free_port():
    with contextlib.closing(socket.socket()) as s: s.bind(("127.0.0.1", 0)); return s.getsockname()[1]


def certificates():
    run = lambda *a: subprocess.run(a, check=True, capture_output=True, cwd=TOP)
    run("openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.pem", "-subj", "/CN=test ca", "-days", "2", "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign")
    run("openssl", "req", "-newkey", "rsa:2048", "-nodes", "-keyout", "leaf.key", "-out", "leaf.csr", "-subj", "/CN=lab")
    (TOP / "ext").write_text("subjectAltName=DNS:api.openai.com,DNS:api.anthropic.com,DNS:gateway.test,DNS:valkey.test\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    run("openssl", "x509", "-req", "-in", "leaf.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-out", "leaf.pem", "-days", "2", "-extfile", "ext")
    with open(certifi.where(), "ab") as f: f.write(b"\n" + (TOP / "ca.pem").read_bytes())  # This container is thrown away.


# ------------------------------------------------------------------------------------------------ provider
def answer(kind, model, n):
    if kind == "chat": return dict(id=f"c-{n}", object="chat.completion", created=1, model=model, choices=[dict(index=0, message=dict(role="assistant", content=f"answer {n}"), finish_reason="stop")], usage=dict(prompt_tokens=1, completion_tokens=n, total_tokens=n + 1))
    return dict(id=f"m-{n}", type="message", role="assistant", model=model, content=[dict(type="text", text=f"answer {n}")], stop_reason="end_turn", stop_sequence=None, usage=dict(input_tokens=1, output_tokens=n))


def events(kind, model, n):
    if kind == "chat":
        base = dict(id=f"c-{n}", object="chat.completion.chunk", created=1, model=model); piece = lambda d, f=None: {**base, "choices": [dict(index=0, delta=d, finish_reason=f)]}
        out = [piece(dict(role="assistant", content="answer ")), piece(dict(content=str(n))), piece({}, "stop"), {**base, "choices": [], "usage": dict(prompt_tokens=1, completion_tokens=n, total_tokens=n + 1)}]
        return [b"data: " + json.dumps(e).encode() + b"\n\n" for e in out] + [b"data: [DONE]\n\n"]
    out = [dict(type="message_start", message=dict(id=f"m-{n}", type="message", role="assistant", model=model, content=[], stop_reason=None, stop_sequence=None, usage=dict(input_tokens=1, output_tokens=1))), dict(type="content_block_start", index=0, content_block=dict(type="text", text="")),
        dict(type="content_block_delta", index=0, delta=dict(type="text_delta", text=f"answer {n}")), dict(type="content_block_stop", index=0), dict(type="message_delta", delta=dict(stop_reason="end_turn", stop_sequence=None), usage=dict(output_tokens=n)), dict(type="message_stop")]
    return [b"event: " + e["type"].encode() + b"\ndata: " + json.dumps(e).encode() + b"\n\n" for e in out]


async def provider(churn):
    """One line in the log for each request, before anything else: time, number, mode. A second one with a reply's end.
    `churn`: every connection ends after a few requests or a short silence, as at a busy load balancer."""
    log = open(TOP / "provider.log", "a", buffering=1); context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); context.load_cert_chain(CERT["cert"], CERT["key"]); r = random.Random(7)
    async def serve(reader, writer):
        log.write("connection 0 -\n"); left = r.randint(1, 20) if churn else 1 << 30
        try:
            while left:
                left -= 1
                try: head = await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), r.uniform(.02, 1) if churn else 300)
                except TimeoutError: return
                size = re.search(rb"content-length: (\d+)", head, re.I); body = await reader.readexactly(int(size[1]) if size else 0)
                mark = re.search(rb"number=(\d+) mode=(\w+) delay=(\d+)", body); n, mode, delay = int(mark[1]), mark[2].decode(), int(mark[3]) / 1000; q = json.loads(body); kind = "chat" if CHAT.encode() in head[:60] else "messages"
                log.write(f"{time.time():.3f} {n} {mode}\n")
                if mode == "silent": return
                if mode == "cut":
                    # Broken off anywhere: in the head, in an event, after the usage or right before the end.
                    if q.get("stream"): parts = [b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"] + [b"%x\r\n%s\r\n" % (len(e), e) for e in events(kind, q["model"], n)]
                    else: data = json.dumps(answer(kind, q["model"], n)).encode(); parts = [b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n" % len(data), data]
                    whole = b"".join(parts); at = r.randrange(len(whole)); told = q.get("stream") and at > whole.rfind(b'_tokens": %d' % n)
                    if told: log.write(f"{time.time():.3f} {n} told\n")
                    writer.write(whole[:at]); await writer.drain(); await asyncio.sleep(delay); return
                await asyncio.sleep(delay)
                if mode[0] == "e": data = json.dumps(dict(error=dict(message="synthetic", type="api_error", **({"code": "server_is_overloaded"} if mode == "e503busy" else {})))).encode(); writer.write(b"HTTP/1.1 " + mode[1:4].encode() + b" X\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n" % len(data) + data)
                elif q.get("stream"):
                    writer.write(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n"); all_ = events(kind, q["model"], n)
                    for at, e in enumerate(all_):
                        writer.write(b"%x\r\n%s\r\n" % (len(e), e)); await writer.drain(); await asyncio.sleep(delay / 4)
                    writer.write(b"0\r\n\r\n")
                else:
                    data = json.dumps(answer(kind, q["model"], n)).encode(); last = b"connection: close\r\n" if not left and r.random() < .5 else b""
                    writer.write(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n" + last + b"content-length: %d\r\n\r\n" % len(data) + data)
                await writer.drain(); log.write(f"{time.time():.3f} {n} done\n")
        except (OSError, asyncio.IncompleteReadError, asyncio.LimitOverrunError, ssl.SSLError): pass
        finally: writer.close()
    server = await asyncio.start_server(serve, "127.0.0.1", 443, ssl=context, backlog=1024); print("provider", flush=True)
    await server.serve_forever()


# ------------------------------------------------------------------------------------------------ processes
class Process:
    def __init__(self, name, command, env=None, ready=None):
        self.name, self.command, self.env, self.ready, self.p, self.stops = name, command, {k: v for k, v in os.environ.items() if k in ("PATH", "HOME", "LANG", "LD_LIBRARY_PATH")} | {"SSL_CERT_FILE": CERT["ca"], "PYTHONPATH": RC5, "PYTHONDONTWRITEBYTECODE": "1", **(env or {})}, ready, None, []
        self.log = TOP / f"{name}.log"
    async def start(self, wait=30):
        self.p = subprocess.Popen(self.command, env=self.env, cwd="/tmp", stdout=open(self.log, "ab"), stderr=subprocess.STDOUT, start_new_session=True); end = time.time() + wait
        while self.ready and not await self.ready():
            if self.p.poll() is not None or time.time() > end: raise SystemExit(f"{self.name} did not start: {self.text()[-3000:]}")
            await asyncio.sleep(.03)
        return self
    def text(self): return self.log.read_text(errors="replace")
    def kick(self, s): os.killpg(self.p.pid, s) if s in (signal.SIGKILL, signal.SIGSTOP, signal.SIGCONT) else self.p.send_signal(s)
    async def stop(self, s=signal.SIGTERM, limit=60):
        start = time.time()
        if self.p.poll() is None: self.kick(s)
        while self.p.poll() is None:
            if time.time() - start > limit: self.kick(signal.SIGKILL); self.p.wait(); self.stops.append(("stuck", limit)); check(f"{self.name} stops in {limit} s", False); return "stuck"
            await asyncio.sleep(.02)
        self.stops.append((self.p.returncode, round(time.time() - start, 1))); return self.p.returncode


def open_port(port):
    async def ready():
        try: (await asyncio.open_connection("127.0.0.1", port))[1].close(); return True
        except OSError: return False
    return ready


class Gateway(Process):
    def __init__(self, name, language, env, tls=False, more=()):
        self.port, self.tls, self.language = free_port(), tls, language
        own = [BINARY, "serve", "--listen", f"127.0.0.1:{self.port}", "--threads", "2", *(["--tls-cert", CERT["cert"], "--tls-key", CERT["key"]] if tls else [])] if language == "native" else [
            sys.executable, "-m", "forgebench_gateway.workers", "--workers", "1", "--port", str(self.port), "--log-level", "warning", *(["--ssl-certfile", CERT["cert"], "--ssl-keyfile", CERT["key"]] if tls else [])]
        self.url = f"{'https' if tls else 'http'}://gateway.test:{self.port}"
        async def ready():
            try:
                async with aiohttp.ClientSession(connector=aiohttp.TCPConnector(ssl=TRUST)) as s, s.get(self.url + "/health/readiness", timeout=aiohttp.ClientTimeout(2)) as r: return r.status == 200
            except (OSError, aiohttp.ClientError, TimeoutError): return False
        super().__init__(name, own + list(more), env, ready)


def python_on(path, env):
    """Real Python on the bridge's socket."""
    async def ready():
        try: (await asyncio.open_unix_connection(str(path)))[1].close(); return True
        except OSError: return False
    return Process("python", [sys.executable, "-m", "uvicorn", "forgebench_gateway.standalone:from_environment", "--factory", "--uds", str(path), "--log-level", "warning", "--no-access-log", "--timeout-graceful-shutdown", "20"], env, ready)


# ------------------------------------------------------------------------------------------------ configuration
BIG = 10**15
CLIENTS = {"a": "t1", "b": "t1", "capped": "t2", "rated": "t2"}


def site(valkey=None, **policy):
    from forgebench_gateway.gateway_core.budget_policy import provision_budget_db
    from forgebench_gateway.gateway_core.client_keys import ClientAccess
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
    root = TOP / "site"; root.mkdir(mode=0o700); keys = SQLiteClientKeys(root / "keys.db")
    for c in CLIENTS: keys.register("key-" + c, ClientAccess(c, frozenset(["chat", "claude"]), None))
    price = {"text": {"input_per_token": 1, "output_per_token": UNIT, "reserve_max_output": True}}; caps = {"daily": BIG, "monthly": BIG}
    store = {"valkey_budget_namespace": "system"} if valkey else {"budget_db": str(root / "spend.db"), "budget_ledger_id": provision_budget_db(root / "spend.db")}
    p = {"version": 1, "key_db": str(root / "keys.db"), **store, "client_budgets": {c: caps for c in CLIENTS}, "client_teams": CLIENTS, "team_budgets": {t: caps for t in set(CLIENTS.values())},
        "model_prices": {"openai": {"gpt-5.5-cyber": price}, "anthropic": {CLAUDE: price}}, **policy}
    (root / "policy.json").write_text(json.dumps(p)); (root / "policy.json").chmod(0o600)
    env = {"FORGEBENCH_GATEWAY_POLICY": str(root / "policy.json"), "FORGEBENCH_GATEWAY_MODELS": json.dumps({"chat": "openai/gpt-5.5-cyber", "claude": "anthropic/" + CLAUDE}), "OPENAI_API_KEY": "sk-synthetic-openai", "ANTHROPIC_API_KEY": "sk-synthetic-anthropic", "FORGEBENCH_GATEWAY_MAX_ATTEMPTS": "1"}
    return root, env | ({"FORGEBENCH_GATEWAY_VALKEY_URL": valkey.url} if valkey else {})


# ------------------------------------------------------------------------------------------------ load
class Load:
    """Sends numbered requests until told to stop. `pick` chooses client, kind, mode and more for each."""
    def __init__(self, gateways, workers, pick, pace=0, balance=False, timeout=60):
        self.gateways, self.pick, self.pace, self.balance, self.timeout, self.next, self.results, self.sent, self.live = gateways, pick, pace, balance, timeout, 1, collections.defaultdict(list), {}, True
        self.sessions = {}; self.tasks = [asyncio.create_task(self.worker(random.Random(k))) for k in range(workers)]
    def session(self, g):
        if g.name not in self.sessions: self.sessions[g.name] = aiohttp.ClientSession(connector=aiohttp.TCPConnector(ssl=TRUST, limit=0, keepalive_timeout=30), timeout=aiohttp.ClientTimeout(self.timeout), headers={"connection": "keep-alive"})
        return self.sessions[g.name]
    async def worker(self, r):
        while self.live:
            n, self.next = self.next, self.next + 1; want = dict(client="a", kind="chat", mode="ok", delay=0, close=False, key=None, copies=1, size=0) | self.pick(r, n); self.sent[n] = want
            await asyncio.gather(*(self.one(r, n, want) for _ in range(want["copies"])))
            if self.pace: await asyncio.sleep(self.pace * r.uniform(.5, 1.5))
    async def one(self, r, n, want):
        kind = want["kind"]; body = dict(model="chat" if "s" not in kind[:1] and kind == "chat" or kind == "stream" else "claude", messages=[dict(role="user", content=f"number={n} mode={want['mode']} delay={want['delay']} " + "x" * (want["size"] % 1000))], max_tokens=n + 10)
        if kind in ("stream", "mstream"): body["stream"] = True
        head = {"authorization": "Bearer key-" + want["client"]} | ({"idempotency-key": want["key"]} if want["key"] else {}) | ({"connection": "close"} if want["close"] else {}); began = time.time()
        # A large body is large with spaces, so that its hold still says which request it is.
        raw = json.dumps(body).encode()[:-1] + b" " * (LARGE - len(json.dumps(body)) if want["size"] > 1000 else 0) + b"}"; want["bytes"] = len(raw); head["content-type"] = "application/json"
        order = r.sample(self.gateways, len(self.gateways)); gone = 0
        for g in order if self.balance else order[:1]:
            status, text, how, wait = 0, b"", "", None
            try:
                async with self.session(g).post(g.url + PATHS[kind], data=raw, headers=head) as reply:
                    status = reply.status; how = reply.headers.get("x-should-retry", ""); wait = reply.headers.get("retry-after")
                    if want.get("leave"): reply.close(); how = "left"; break
                    text = await reply.read()
            except aiohttp.ClientConnectorError: how = "refused"; gone += 1; continue  # Nothing was sent, so a balancer takes the next.
            except asyncio.TimeoutError: how = "timeout"
            except (aiohttp.ClientError, OSError) as e: how = type(e).__name__
            break
        whole = how in ("", "true", "false") and (kind == "chat" or kind == "messages" or status != 200 or b"[DONE]" in text or b"message_stop" in text)
        self.results[n].append(dict(status=status, how=how, whole=whole, gateway=g.name, at=began, took=time.time() - began, text=text[:400], wait=wait))
    async def stop(self):
        refused = collections.Counter(x["text"][:160] for v in self.results.values() for x in v if x["status"] == 400); check("the gateway takes every request of this test", not refused, refused.most_common(3)) if refused else None
        self.live = False; await asyncio.gather(*self.tasks); [await s.close() for s in self.sessions.values()]
    def tally(self, by=lambda n, x: ""):
        seen = collections.Counter()
        for n, all_ in self.results.items():
            for x in all_: seen[" ".join(filter(None, (x["gateway"], by(n, x), str(x["status"] or ""), x["how"] if x["how"] not in ("true", "false") or x["status"] == 502 else "", "" if x["whole"] or x["how"] else "broken")))] += 1
        return dict(sorted(seen.items()))


LARGE = 2_001_100  # With 1,280 more, a strict hold of this has a rest above 2,400 + 20 of UNIT. Small bodies have less than 2,300.
def number(estimate): n, rest = divmod(estimate, UNIT); return n - 10 - (LARGE // UNIT if rest >= 2400 else 0)
def native(name): return not name.startswith("python") and name != "whole"


def mixed(r, n):
    return dict(client=r.choice("ab"), kind=r.choice(["chat", "chat", "stream", "messages", "mstream"]), mode=r.choices(["ok", "e500", "e429", "e529", "e503", "e503busy", "cut", "silent"], [186, 4, 2, 1, 1, 1, 4, 2])[0], delay=r.choice([0, 0, 5, 30, 200]), close=r.random() < .05, size=r.choice([0, 0, 400]), leave=r.random() < .01)


# ------------------------------------------------------------------------------------------------ accounts
TOLD = set()  # Streams that broke off after their final usage. Charging it is right, and so is keeping the hold.
def provider_log():
    seen, done, ends = collections.defaultdict(list), set(), 0; TOLD.clear()
    for line in (TOP / "provider.log").read_text().splitlines():
        at, n, mode = line.split()
        if at == "connection": ends += 1
        elif mode == "done": done.add(int(n))
        elif mode == "told": TOLD.add(int(n))
        else: seen[int(n)].append((float(at), mode))
    return seen, done, ends


def sqlite_rows(after=0):
    with contextlib.closing(sqlite3.connect(TOP / "site/spend.db", timeout=30)) as db:
        rows = db.execute("SELECT DISTINCT attempt, estimate, actual FROM budget_attempts WHERE rowid > ?", (after,)).fetchall(); assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
    return [(a, int(e), None if x is None else int(x)) for a, e, x in rows]


def accounts(rows, load, name, stops=()):
    """Every row of the ledger against what the provider saw and what the client got. `stops`: when a native gateway stopped or died, which may leave holds."""
    seen, done, _ = provider_log(); mine = collections.defaultdict(list); found = collections.Counter(); bad = collections.defaultdict(list)
    holds = {}
    for attempt, estimate, actual in rows: mine[number(estimate)].append(actual); holds[number(estimate)] = estimate
    for n in load.sent:
        calls, held = seen.get(n, []), mine.get(n, []); paid = [x for x in held if x]; pending = held.count(None); got = load.results[n]
        if len(calls) > 1: bad["sent twice"].append(n)
        if len(paid) > 1: bad["charged twice"].append(n)
        want, mode, full = load.sent[n], calls[0][1] if calls else None, UNIT * n + 1; own = want["copies"] == 1 and bool(got) and all(native(x["gateway"]) for x in got); mine_only = own and not any(got[0]["at"] - 1 < t < got[0]["at"] + got[0]["took"] + 15 for t in stops)
        left = mode == "ok" and any(x["how"] == "left" for x in got); part = left and want["kind"] in ("stream", "mstream") and own and "left" in RULES
        # What had arrived is a few words, or the provider's own count, which may be all of it.
        if any(x != full and not (part and 0 < x <= holds[n] - UNIT * (n + 10) + 30 * UNIT) for x in paid): bad["wrong charge"].append(n)
        if left and mine_only and "left" in RULES and pending: bad["a client left and its hold stayed"].append(n)
        if part and paid and paid[0] != full: found["left, paid for a part"] += 1
        if "strict" in RULES and n in holds and mine_only and holds[n] < want["bytes"] + UNIT * (n + 10): bad["a hold is no ceiling"].append(n)
        if paid and not calls: bad["charged, but the provider saw nothing"].append(n)
        # A provider that was too busy did nothing, so its hold goes back. Nothing else that was sent may end at zero.
        busy = mode in ("e429", "e529") or mode == "e503busy" and want["kind"] in ("chat", "stream"); returned = busy and 0 in held and not pending; found["too busy, given back"] += returned
        if busy and mine_only and "busy" in RULES and not returned: bad["too busy, but the hold stayed"].append(n)
        busy = returned
        if calls and not paid and not pending and not busy: bad["the provider was asked, but there is no charge and no hold"].append(n)
        if paid and calls and calls[0][1] != "ok" and n not in TOLD: bad["charged for a failed call"].append(n)
        if any(x["status"] == 200 and x["whole"] and calls and calls[0][1] not in ("ok", "cut") for x in got): bad["a failed call looked complete"].append(n)
        if any(x["status"] == 200 and x["whole"] and not calls for x in got): bad["an answer from nowhere"].append(n)
        if any(x["status"] == 200 and x["whole"] and b"answer" in x["text"] and f"answer {n}".encode() not in x["text"] and f"{n}".encode() not in x["text"] for x in got): bad["another request's answer"].append(n)
        found["settled"] += len(paid); found["asked"] += len(calls); found["holds"] += pending
        if pending: found["holds, " + ("reply was " + calls[0][1] if calls and calls[0][1] != "ok" else "client left" if calls and any(x["how"] == "left" for x in got) else "answer lost" if calls else "never sent")] += pending
    print("  ", name, {k: v for k, v in found.items() if v}, flush=True); [print("   ", k, len(v), v[:5], [load.sent[n] for n in v[:2]], [load.results[n] for n in v[:2]], [seen.get(n) for n in v[:2]], [(holds.get(n), mine.get(n)) for n in v[:5]]) for k, v in bad.items()]
    check(f"{name}: no request sent or charged twice, none without a charge or a hold", not bad, {k: len(v) for k, v in bad.items()} or f"{len(load.sent)} requests")
    return found, seen


# ------------------------------------------------------------------------------------------------ 1. the bridge
async def bridge(seconds):
    """Two native gateways and one real Python on one ledger. `front` serves natively, `whole` sends everything to Python."""
    root, env = site(); path = root / "python.sock"; python = python_on(path, env); await python.start()
    front, whole = Gateway("front", "native", env, more=["--python-socket", str(path)]), Gateway("whole", "native", env, more=["--python-socket", str(path), "--python-only"]); await asyncio.gather(front.start(), whole.start())
    load = Load([front, whole], 24, mixed, pace=.05, timeout=45); down, stops = [], []  # When Python could not answer.
    async def during(name, coming, back):
        began = time.time(); name.startswith(("front", "whole")) and stops.append(began); await coming(); await asyncio.sleep(3)
        await back(); down.append((name, began - .5, time.time() + 1)); await asyncio.sleep(max(2, seconds / 12)); print("  ", name, "for", round(down[-1][2] - began - 1, 1), "s", flush=True)
    async def nothing(): pass
    async def sig(p, s): p.kick(s)
    await asyncio.sleep(seconds / 12)
    for _ in range(2):
        await during("Python killed", lambda: python.stop(signal.SIGKILL), python.start)
        await during("Python hangs", lambda: sig(python, signal.SIGSTOP), lambda: sig(python, signal.SIGCONT))
        await during("Python restarted", python.stop, python.start)
        await during("whole killed", lambda: whole.stop(signal.SIGKILL), whole.start)
        await during("front killed", lambda: front.stop(signal.SIGKILL), front.start)
        await during("front restarted", front.stop, front.start)
    await load.stop(); hung = [x for v in load.results.values() for x in v if x["how"] == "timeout"]; check("nobody waited for ever", not hung, len(hung))
    print("  ", load.tally()); lost = [x for v in load.results.values() for x in v if x["gateway"] == "whole" and x["status"] in (502, 503) and b"Gateway" in x["text"]]
    kinds = collections.Counter((x["status"], json.loads(x["text"])["error"]["message"], x["how"]) for x in lost); print("  ", "from the bridge:", dict(kinds), "slowest", round(max((x["took"] for x in lost if x["status"] == 503), default=0), 2), "s")
    check("a lost connection is 502 and says not to retry, an unreachable Python is a quick 503", set(kinds) <= {(503, "Gateway unavailable", ""), (502, "Gateway connection lost", "false")} and len(kinds) == 2)
    outside = [x for v in load.results.values() for x in v if x["gateway"] == "front" and x["status"] in (502, 503) and b"Gateway" in x["text"]]; check("native calls don't notice Python's trouble", not outside, outside[:2])
    async def both(want):  # Whether `front` and `whole` come to say that they are ready.
        for _ in range(100):
            if [await g.ready() for g in (front, whole)] == want: return True
            await asyncio.sleep(.1)
    python.kick(signal.SIGSTOP); hung = await both([True, False]); python.kick(signal.SIGCONT); back = await both([True, True]); await python.stop(signal.SIGKILL); dead = await both([True, False]); await python.start(); check("an instance that needs Python for everything is ready only with it", hung and back and dead and await both([True, True]), hung, back, dead)
    # Python hangs and its client gives up. Later it wakes up and may still send the call.
    python.kick(signal.SIGSTOP); short = Load([whole], 5, lambda r, n: dict(client="a"), timeout=2); short.next = load.next; await asyncio.sleep(1); short.live = False; await asyncio.gather(*short.tasks); python.kick(signal.SIGCONT); await asyncio.sleep(3); await short.stop()
    print("  ", "clients that left a hung Python:", short.tally()); load.sent |= short.sent; load.results |= short.results
    codes = [await p.stop() for p in (front, whole, python)]; check("all stop cleanly", codes == [0, 0, 0] or codes[:2] == [0, 0], codes, front.stops, whole.stops, python.stops)
    stops.append(time.time()); accounts(sqlite_rows(), load, "bridge", stops); logs(front, whole, python)


def refusals(load, client, name):
    """What a client with a full budget is told by a native gateway."""
    if "codes" not in RULES: return
    kinds = collections.Counter(); wrong = []
    for n, all_ in load.results.items():
        for x in all_:
            if load.sent[n]["client"] != client or not native(x["gateway"]) or x["status"] != 429 or b'"error"' not in x["text"] or b"synthetic" in x["text"]: continue
            busy, spent = b"budget_busy" in x["text"], b"insufficient_quota" in x["text"]; kinds["busy" if busy else "spent" if spent else x["text"][:80]] += 1
            good = busy and (x["wait"] or "").isdigit() and 5 <= int(x["wait"]) <= 10 and not x["how"] or spent and x["how"] == "false" and not x["wait"]; good or wrong.append((x["text"][:120], x["wait"], x["how"]))
    check(f"{name}: a full budget says whether waiting helps", kinds and not wrong, dict(kinds), wrong[:3])


def logs(*gateways):
    for g in gateways:
        lines = collections.Counter(re.sub(r"[0-9a-f]{32}|\d+", "#", l)[:170] for l in g.text().splitlines()); print("  ", g.name, "log:", *(f"\n       {n} x {l}" for l, n in lines.most_common(8)), flush=True)
        check(f"{g.name}: no panic and no key in the log", "panicked" not in g.text() and "sk-synthetic" not in g.text() and "key-" not in g.text())


# ------------------------------------------------------------------------------------------------ 2. Valkey
class Valkey:
    """A primary and a replica, usually with TLS, behind one address, as with a managed service."""
    def __init__(self, tls=True):
        self.port, self.nodes, self.links, self.url, self.tls = free_port(), [], set(), None, tls; self.url = f"{'rediss' if tls else 'redis'}://:synthetic-password@valkey.test:{self.port}/0"
    def node(self, name, of=None):
        port, d = free_port(), TOP / name; d.mkdir(); tls = ["--tls-port", str(port), "--port", "0", "--tls-cert-file", CERT["cert"], "--tls-key-file", CERT["key"], "--tls-ca-cert-file", CERT["ca"], "--tls-auth-clients", "no", "--tls-replication", "yes"] if self.tls else ["--port", str(port)]
        p = Process(name, ["valkey-server", *tls, "--bind", "127.0.0.1", "--dir", str(d), "--save", "", "--appendonly", "yes", "--appendfsync", "always", "--requirepass", "synthetic-password", "--masterauth", "synthetic-password", "--loglevel", "warning"], None, open_port(port)); p.port = port; self.follow(p, of); return p
    @staticmethod
    def follow(p, port):
        """What it is when it starts again."""
        p.command = [x for at, x in enumerate(p.command) if "--replicaof" not in p.command[max(0, at - 2):at + 1]] + (["--replicaof", "127.0.0.1", str(port)] if port else [])
    async def start(self):
        self.one = await self.node("primary").start(); self.two = await self.node("replica", self.one.port).start(); self.now = self.one
        self.server = await asyncio.start_server(self.pump, "127.0.0.1", self.port); await self.ready(self.one)
        from forgebench_gateway.gateway_core.valkey_budget import provision_month
        async with self.client() as c: await provision_month(c, "system", datetime.now(timezone.utc).strftime("%Y-%m"))
        return self
    def client(self, node=None):
        import redis.asyncio as redis
        return redis.Redis(host="valkey.test", port=(node or self.now).port, password="synthetic-password", **(dict(ssl=True, ssl_ca_certs=CERT["ca"], ssl_cert_reqs="required") if self.tls else {}))
    async def ready(self, node):
        for _ in range(200):
            try:
                async with self.client(node) as c:
                    if not (await c.info("persistence"))["loading"]: return
            except Exception: pass
            await asyncio.sleep(.05)
        raise SystemExit("valkey is not ready")
    async def pump(self, r, w):
        try: r2, w2 = await asyncio.open_connection("127.0.0.1", self.now.port)
        except OSError: w.close(); return
        self.links.add((w, w2))
        async def copy(a, b):
            try:
                while d := await a.read(65536): b.write(d); await b.drain()
            except OSError: pass
            finally: w.close(); w2.close()
        await asyncio.gather(copy(r, w2), copy(r2, w)); self.links.discard((w, w2))
    def cut(self): [x.transport.abort() for pair in list(self.links) for x in pair]
    async def restart(self): await self.now.stop(signal.SIGKILL); await asyncio.sleep(1); await self.now.start(); await self.ready(self.now)
    async def freeze(self): self.now.kick(signal.SIGSTOP); await asyncio.sleep(3); self.now.kick(signal.SIGCONT)
    async def failover(self):
        """The primary hands over in order. Then the address leads to the other one."""
        other = self.two if self.now is self.one else self.one
        for _ in range(100):
            async with self.client() as c:
                if (await c.info("replication")).get("connected_slaves"): break
            await asyncio.sleep(.1)
        async with self.client() as c: await c.execute_command("FAILOVER")
        for _ in range(200):
            async with self.client(other) as c:
                if (await c.info("replication"))["role"] == "master": break
            await asyncio.sleep(.02)
        else: raise SystemExit("no failover")
        self.follow(other, None); self.follow(self.now, other.port); self.now = other; self.cut()
    async def rows(self):
        async with self.client() as c: all_ = await c.hgetall("system:month:" + datetime.now(timezone.utc).strftime("%Y-%m"))
        rows, scopes = [], {}
        for k, v in all_.items():
            if m := re.fullmatch(rb"(\d*):(\d+):(\[.*)", v): rows.append((k.decode(), int(m[2]), int(m[1]) if m[1] else None))
            elif k.startswith(b"s:"): scopes[k.decode()] = tuple(map(int, v.split(b":")))
        return rows, scopes


async def valkey(seconds):
    """Two native gateways and a Python one share budgets, minutes and replays. The store restarts, hangs and moves meanwhile."""
    cap, rpm = 240_000_000, 40; store = await Valkey().start(); caps = {"daily": BIG, "monthly": BIG}
    root, env = site(store, client_budgets={"a": caps, "b": caps, "capped": {"daily": cap, "monthly": cap}, "rated": caps}, valkey_limits_namespace="system-minutes", valkey_idempotency_namespace="system-replay", valkey_idempotency_max_entries=10**6, valkey_idempotency_max_replay_bytes=1 << 28,
        client_limits={"a": {"rpm": 10**6}, "b": {"rpm": 10**6}, "capped": {"rpm": 10**6}, "rated": {"rpm": rpm}})
    gates = [Gateway("native-1", "native", env), Gateway("native-2", "native", env), Gateway("python", "python", env)]; await asyncio.gather(*(g.start() for g in gates))
    def pick(r, n):
        x = r.random()
        if x < .3: return dict(client="capped", delay=r.choice([0, 50]), kind=r.choice(["chat", "stream"]))
        if x < .35: return dict(client="rated")
        if x < .55: return dict(client=r.choice("ab"), kind=r.choice(["chat", "messages"]), key=f"idem-{n}", copies=3, delay=r.choice([0, 20, 100]))
        return mixed(r, n)
    load = Load(gates, 24, pick, pace=.05); most = 0; stop = time.time() + seconds
    async def watch():
        """The highest sum of charges and holds that anybody could see under the cap."""
        nonlocal most
        while True:
            with contextlib.suppress(Exception):
                async with store.client() as c:
                    while True: now = datetime.now(timezone.utc); v = await c.hget("system:month:" + now.strftime("%Y-%m"), "s:" + now.strftime("%Y-%m-%d") + ":client:capped"); most = max(most, sum(map(int, (v or b"0:0:0").split(b":")[1:]))); await asyncio.sleep(.02)
            await asyncio.sleep(.1)
    watcher = asyncio.create_task(watch()); faults = [("restart after kill -9", store.restart), ("3 s without an answer", store.freeze), ("orderly failover", store.failover), ("connections cut", lambda: asyncio.sleep(0, store.cut()))]; at = 0
    while time.time() < stop:
        await asyncio.sleep(seconds / 10); name, fault = faults[at % 4]; at += 1; await fault(); print("  ", name, flush=True); await store.ready(store.now)
    await asyncio.sleep(3); watcher.cancel(); await load.stop()
    # Replay after everything is quiet: the same key on every gateway gives one stored answer.
    calm = Load(gates, 6, lambda r, n: dict(client="a", key=f"calm-{n}", copies=1)); calm.next = load.next + 10; await asyncio.sleep(1); calm.live = False; await asyncio.gather(*calm.tasks); same = 0
    for n, want in calm.sent.items():
        for g in gates: calm.gateways = [g]; await calm.one(random, n, want)
        same += len({x["text"] for x in calm.results[n]}) == 1 and all(x["status"] == 200 for x in calm.results[n])
    await calm.stop(); check("a replay is the same answer on all three gateways", same == len(calm.sent), same, len(calm.sent), [[(x["gateway"], x["status"], x["text"][:90]) for x in calm.results[n]] for n in list(calm.sent)[:1]] if same < len(calm.sent) else "")
    load.sent |= calm.sent; load.results |= calm.results; await asyncio.sleep(8); await asyncio.gather(*(g.stop() for g in gates)); print("  ", load.tally(), [g.stops for g in gates])
    rows, scopes = await store.rows(); found, seen = accounts(rows, load, "valkey"); own = [n for n in load.sent if load.sent[n]["client"] == "capped"]; print("  ", {k: v for k, v in scopes.items() if "day" in k or "client" in k})
    most = max([most, *(c + h for k, (_, c, h) in scopes.items() if "client:capped" in k)]); refused = sum(x["status"] == 429 for n in own for x in load.results[n]); check("the cap was reached and never passed", most <= cap and refused > 0, most, "of", cap, refused, "refused")
    ledger = {n: [a for _, e, a in rows if number(e) == n] for n in own}; paid = sum(UNIT * n + 1 for n in own if seen.get(n) and seen[n][0][1] == "ok" and any(ledger[n])); spent = max(c for k, (_, c, h) in scopes.items() if "client:capped" in k); check("its balance is what the provider reported", paid == spent, paid, spent)
    minutes = collections.Counter(int(t[0][0] // 60) for n, t in seen.items() if load.sent.get(n, {}).get("client") == "rated"); tries = sum(want["client"] == "rated" for want in load.sent.values()); check("the minute limit held over all gateways", all(v <= rpm for v in minutes.values()) and tries > sum(minutes.values()), dict(minutes), "of", tries)
    refusals(load, "capped", "valkey"); logs(*gates); await store.one.stop(); await store.two.stop()


async def outage(seconds):
    """Requests keep coming at a fixed rate while the store hangs, drops connections or dies. Reservations lose their replies. Which holds stay?"""
    cap = 1_600_000_000; store = await Valkey(tls=False).start(); caps = {"daily": BIG, "monthly": BIG}; root, env = site(store, client_budgets={"a": caps, "b": caps, "capped": {"daily": cap, "monthly": cap}, "rated": caps}); most = 0
    async def watch():
        nonlocal most
        while True:
            with contextlib.suppress(Exception):
                async with store.client() as c:
                    while True: now = datetime.now(timezone.utc); v = await c.hget("system:month:" + now.strftime("%Y-%m"), "s:" + now.strftime("%Y-%m-%d") + ":client:capped"); most = max(most, sum(map(int, (v or b"0:0:0").split(b":")[1:]))); await asyncio.sleep(.02)
            await asyncio.sleep(.1)
    watcher = asyncio.create_task(watch())
    async def freeze_and_cut(): store.now.kick(signal.SIGSTOP); await asyncio.sleep(1); store.cut(); await asyncio.sleep(2); store.now.kick(signal.SIGCONT)
    async def cuts():
        for _ in range(20): store.cut(); await asyncio.sleep(.1)
    faults = [("hangs 3 s", store.freeze), ("connections reset", cuts), ("hangs, then resets", freeze_and_cut), ("killed and restarted", store.restart), ("fails over", store.failover)]
    for part, language in enumerate(("native", "python")):
        g = await Gateway(language, language, env).start(); load = Load([g], 0, None); load.next = 1 + part * 500_000; tasks, r = [], random.Random(part); went = asyncio.Event()
        async def arrive():
            while not went.is_set():
                n, load.next = load.next, load.next + 1; load.sent[n] = want = dict(client=r.choice(["a", "b", "b", "capped"]), kind=r.choice(["chat", "chat", "stream", "messages"]), mode="ok", delay=0, close=False, key=None, copies=1, size=0); tasks.append(asyncio.create_task(load.one(r, n, want))); await asyncio.sleep(.004)
        going = asyncio.create_task(arrive())
        for name, fault in faults * max(1, seconds // 60): await asyncio.sleep(3); await fault(); print("  ", language, name, flush=True); await store.ready(store.now)
        await asyncio.sleep(4); went.set(); await going; await asyncio.gather(*tasks); await asyncio.sleep(12); before = (await store.rows())[0]; await load.stop(); code = await g.stop(); print("  ", language, load.tally(), "exit", code)
        rows = [x for x in (await store.rows())[0] if (number(x[1]) >= 500_000) == bool(part)]; found, _ = accounts(rows, load, language); lost = [e for _, e, a in rows if a is None]; released = sum(a == 0 for _, _, a in rows); print("  ", language, "holds left", len(lost), "of", sum(lost), "units; settled with 0:", released)
        print("  ", language, "holds left by what the client got:", dict(collections.Counter(str(load.results[number(e)][0]["status"]) + " " + load.results[number(e)][0]["text"][:90].decode() for e in lost)))
        if language == "native": first = load
        if language == "native": check("native: no hold is left for a request that was never sent", not found["holds, never sent"], found["holds, never sent"])
        text = g.text(); told = sum("is uncertain" in l for l in text.splitlines()); print("  ", language, "lines about uncertain reservations:", told, "released:", text.count("was released")); logs(g)
    watcher.cancel(); refusals(first, "capped", "outage"); refused = sum(x["status"] == 429 for v in load.results.values() for x in v); check("the cap was never passed", most <= cap and refused, most, "of", cap, refused, "refused"); await store.one.stop(); await store.two.stop()


# ------------------------------------------------------------------------------------------------ 3. TLS on both sides
async def tls(seconds):
    """TLS in and out. Clients and the provider keep closing connections. Python under the same load for comparison."""
    root, env = site(); total = {}
    for language in ("native", "python"):
        g = await Gateway(language, language, env, tls=True).start(); pick = lambda r, n: dict(client=r.choice("ab"), kind=r.choice(["chat", "stream", "messages", "mstream"]), delay=r.choice([0, 0, 5]), close=r.random() < .5, size=r.choice([0, 400, 400]))
        load = Load([g], 24, pick, pace=.03); load.next = 1 if language == "native" else 500_000; before = provider_log()[2]; await asyncio.sleep(seconds / 2); await load.stop(); code = await g.stop(); total[language] = load; print("  ", language, load.tally(), provider_log()[2] - before, "provider connections, exit", code)
        accounts([x for x in sqlite_rows() if (number(x[1]) >= 500_000) == (language == "python")], load, language); logs(g)
    bad = {k: sum(x["status"] != 200 or not x["whole"] for v in l.results.values() for x in v) / len(l.results) for k, l in total.items()}; check("native fails no more often than Python", bad["native"] <= bad["python"] + .001, {k: f"{v:.3%}" for k, v in bad.items()})


# ------------------------------------------------------------------------------------------------ 4. a rolling restart
async def rolling(seconds):
    """Two instances behind a balancer that takes the other one if a connection is refused. One after the other restarts, many times."""
    root, env = site(); worst = {}
    for part, language in enumerate(("native", "python")):
        gates = [Gateway(f"{language}-{k}", language, env) for k in (1, 2)]; await asyncio.gather(*(g.start() for g in gates)); pick = lambda r, n: dict(client=r.choice("ab"), kind=r.choice(["chat", "stream", "messages", "mstream"]), delay=r.choice([0, 5, 30, 300, 2000]), close=r.random() < .1)
        load = Load(gates, 40, pick, pace=.02, balance=True); load.next = 1 + part * 500_000; end = time.time() + seconds / 2; rounds = 0
        while time.time() < end: g = gates[rounds % 2]; rounds += 1; await asyncio.sleep(1.5); code = await g.stop(); check(f"{g.name} exits with 0", code == 0, code) if code else None; await g.start()
        await load.stop(); await asyncio.gather(*(g.stop() for g in gates)); print("  ", language, rounds, "restarts", load.tally(), "seconds to stop:", sorted(s for g in gates for _, s in g.stops))
        found, _ = accounts([x for x in sqlite_rows() if (number(x[1]) >= 500_000) == bool(part)], load, language); logs(*gates)
        worst[language] = (sum(x["status"] != 200 or not x["whole"] for v in load.results.values() for x in v), found["holds"], len(load.results)); print("  ", language, "failed, holds, requests:", worst[language])
    check("no more failures than Python has", worst["native"][0] <= worst["python"][0], worst); check("no hold is left behind", worst["native"][1] == 0, worst)


# ------------------------------------------------------------------------------------------------ 5. from Python to native and back
async def switch(seconds):
    """Python, both at once, native, both, Python again, under load and on the same files. With OLD=BINARY an older native build stands in for a while too."""
    for part, store in enumerate((None, "valkey")):
        if store: store = await Valkey().start(); (TOP / "site").rename(TOP / "site-sqlite")
        root, env = site(store, **({} if not store else dict(valkey_limits_namespace="system-minutes", valkey_idempotency_namespace="system-replay", client_limits={c: {"rpm": 10**6} for c in CLIENTS})))
        kinds = ["python", *(["old"] if os.environ.get("OLD") else []), "native", "python"]; make = lambda k, at: Gateway(f"{k}-{at}", "native" if k == "old" else k, env); now = await make(kinds[0], 0).start(); gates = [now]
        load = Load(gates, 24, lambda r, n: dict(client=r.choice("ab"), kind=r.choice(["chat", "stream", "messages", "mstream"]), delay=r.choice([0, 5, 30, 300]), key=f"switch-{n}" if store and r.random() < .2 and n % 2 else None, copies=1), pace=.04, balance=True); load.next = 1 + part * 500_000
        for at, kind in enumerate(kinds[1:], 1):
            await asyncio.sleep(seconds / 2 / len(kinds) / 2)
            was, now = now, make(kind, at)
            if kind == "old": now.command[0] = os.environ["OLD"]
            await now.start(); gates.append(now); await asyncio.sleep(seconds / 2 / len(kinds) / 2); gates.remove(was); code = await was.stop(); check(f"{was.name} leaves with 0", code == 0, code); print("  ", was.name, "->", now.name, flush=True)
        await asyncio.sleep(seconds / 2 / len(kinds) / 2); await load.stop(); await now.stop(); print("  ", load.tally()); rows = (await store.rows())[0] if store else sqlite_rows()
        found, _ = accounts(rows, load, "switch on " + ("Valkey" if store else "SQLite")); wrong = [x for v in load.results.values() for x in v if x["status"] != 200 or not x["whole"]]; # Python closes idle connections when it stops. A request that crosses that gets no answer, and reached nobody.
        check("no request failed, except where a stopping Python closed its connection, and no hold is left", not found["holds"] and all(x["gateway"].startswith("python") and not x["status"] for x in wrong), found["holds"], [(x["gateway"], x["status"], x["how"]) for x in wrong[:5]])
        if store: await store.one.stop(); await store.two.stop()


# ------------------------------------------------------------------------------------------------ 6. a long mix
async def soak(seconds):
    """One gateway with TLS, a Python behind it, SQLite, under everything at once. What it holds may not grow. The accounts are checked every ten minutes. For a day: SYSTEM_DIR=/target system.sh soak 86400."""
    root, env = site(chat_cache={"ttl_seconds": 30, "max_entries": 500}, client_limits={c: {"rpm": 10**6} for c in CLIENTS}, client_limits_db=str(TOP / "site/minutes.db"), idempotency_db=str(TOP / "site/replay.db")); path = root / "python.sock"; python = await python_on(path, env).start()
    g = await Gateway("soak", "native", env, tls=True, more=["--python-socket", str(path)]).start(); pid = g.p.pid; samples = []; tasks = lambda: [int(x) for x in re.findall(r"alive tasks (\d+)", g.text())]
    def pick(r, n):
        x = r.random()
        if x < .03: return dict(size=2_000_000, client="b")
        if x < .1: return dict(key=f"soak-{n}", copies=2)
        return mixed(r, n)
    def look(): return int(Path(f"/proc/{pid}/statm").read_text().split()[1]) * 4 // 1024, len(os.listdir(f"/proc/{pid}/fd")), len(os.listdir(f"/proc/{pid}/task")), (tasks() or [0])[-1]
    other = aiohttp.ClientSession(connector=aiohttp.TCPConnector(ssl=TRUST, force_close=True), headers={"authorization": "Bearer key-a"}); start = time.time(); bridged = collections.Counter(); first, done, total = 1, 0, collections.Counter(); longest = max(1, round(seconds / 600))
    for part in range(longest):
        load = Load([g], 32, pick, pace=.08); load.next = first; end = start + seconds * (part + 1) / longest
        while time.time() < end:
            for p in ("/v1/unknown", "/v1/models", "/v1/usage/self"):
                async with other.get(g.url + p) as r: bridged[p, r.status] += 1; await r.read()
            await asyncio.sleep(1)
            if not samples or time.time() - samples[-1][0] - start > min(60, seconds / 20): samples.append((round(time.time() - start), *look(), load.next)); len(samples) % max(1, len(samples) // 40) or print("  ", "s %d: RSS %d MiB, %d descriptors, %d threads, %d tasks, %d requests" % samples[-1], flush=True)
        await load.stop(); await asyncio.sleep(2); found, _ = accounts(sqlite_rows(done), load, f"soak, part {part + 1} of {longest}"); total += collections.Counter(load.tally())
        with contextlib.closing(sqlite3.connect(TOP / "site/spend.db", timeout=30)) as db: done = db.execute("SELECT max(rowid) FROM budget_attempts").fetchone()[0]
        first = load.next; os.truncate(TOP / "provider.log", 0)
    await other.close(); await asyncio.sleep(130 if seconds > 900 else 12); print("  ", "after the load: RSS %d MiB, %d descriptors, %d threads, %d tasks" % look(), dict(bridged)); print("  ", dict(sorted(total.items()))); half = len(samples) // 2; mean = lambda rows, k: sum(x[k] for x in rows) / len(rows)
    early, late = samples[half // 2:half + 1], samples[-(half - half // 2 + 1):]
    for k, name, room in ((1, "memory", 1.1), (2, "descriptors", 1.15), (3, "threads", 1.1), (4, "tasks", 1.15)): print("   tasks: not measured, this build doesn't log them") if k == 4 and not mean(samples, 4) else check(f"{name} stays flat", mean(late, k) <= mean(early, k) * room + 5, round(mean(early, k), 1), "then", round(mean(late, k), 1))
    code = await g.stop(); await python.stop(); check("it stops cleanly", code == 0, code, g.stops); logs(g)


async def main(names, seconds):
    for n in names:
        what = globals()[n]; print("==", n, what.__doc__, flush=True); p = subprocess.Popen([sys.executable, __file__, "provider", "churn" if n == "tls" else "steady"], stdout=subprocess.PIPE, start_new_session=True, env=os.environ | {"SYSTEM_TOP": str(TOP)}); assert p.stdout.readline(); began = time.time()
        try: await what(seconds or dict(bridge=100, valkey=100, outage=60, tls=60, rolling=100, switch=120, soak=540)[n])
        finally: p.kill(); p.wait(); print("  ", n, "took", round(time.time() - began), "s", flush=True)


if __name__ == "__main__":
    if sys.argv[1] == "provider":
        TOP.rmdir(); TOP = Path(os.environ["SYSTEM_TOP"]); CERT = {k: str(TOP / Path(v).name) for k, v in CERT.items()}
        try: import uvloop; uvloop.run(provider(sys.argv[2] == "churn"))
        except ImportError: asyncio.run(provider(sys.argv[2] == "churn"))
    certificates(); TRUST = ssl.create_default_context(cafile=CERT["ca"]); asyncio.run(main([sys.argv[1]], int(sys.argv[2]) if len(sys.argv) > 2 else 0)); print(len(failed), "failed", *failed); sys.exit(bool(failed))
