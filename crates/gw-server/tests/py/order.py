"""For every pair of faults in one request, the same error wins as in Python. And revocation counts at once.

    BINARY=... python order.py [-v]      needs valkey-server

The native gateway runs alone, so nothing can come from Python by way of the bridge. Both get the same configuration
and the same bytes. Status, body and the headers that clients act on must be equal.
"""
import asyncio, collections, copy, hashlib, itertools, json, os, subprocess, sys, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent; P = HERE.parents[4]
os.environ.setdefault("GATEWAY_SRC", str(P / "wt-rc5")); os.environ.setdefault("BENCH_DECODER", "stdlib")
sys.path[:0] = [os.environ["GATEWAY_SRC"], str(P / "blood/conform"), str(P / "blood/hybrid/tests")]
import lab, hybrid_gate

ROOT = Path(tempfile.mkdtemp()); MOCK, STORE = lab.Mock(), lab.Store(ROOT)
MODELS = {"chat": "openai/gpt-4o-mini", "claude": "anthropic/" + lab.CLAUDE, "bridged": "openai/gpt-4o-mini", "tools": "openai/gpt-4o-mini", "hidden": "openai/gpt-4o",
    "embed": "openai/text-embedding-3-small", "google": "gemini/gemini-2.5-flash"}
OPS = ["/v1/chat/completions", "/v1/messages", "/v1/messages/count_tokens", "/v1/responses", "/v1/responses/input_tokens", "/v1/responses/compact", "/v1/embeddings", "/v1/models", "/v1beta/models/{model:path}:generateContent"]
SEEN = [a for a in MODELS if a != "hidden"]
CLIENTS = {"demo": (SEEN, OPS), "broke": (SEEN, OPS), "narrow": (SEEN, ["/v1/models"]), "expired": (SEEN, OPS), "gone": (SEEN, OPS)}
TOKENS = {c: f"sk-order-{c}-0123456789abcdef" for c in CLIENTS}


def config(name, port):
    big = {"daily": 10**11, "monthly": 10**12}; ns = "order-" + name
    return {"listen": f"127.0.0.1:{port}", "upstream": f"http://127.0.0.1:{MOCK.port}", "workers": 2, "provider_key": lab.PROVIDER_KEY, "models": {a: dict(zip(("family", "model"), r.split("/", 1))) for a, r in MODELS.items()},
        "keys": [{"sha256": hashlib.sha256(TOKENS[c].encode()).hexdigest(), "client": c, "models": m, "operations": o, "expires_at": 1 if c == "expired" else None} for c, (m, o) in CLIENTS.items()],
        "team": {c: "t" for c in CLIENTS}, "limits": {**{f"client:{c}": {"daily": 1, "monthly": 1} if c == "broke" else big for c in CLIENTS}, "team:t": big},
        "price": {"input_per_token": 2, "output_per_token": 8, "reserve_max_output": False}, "valkey": f"127.0.0.1:{STORE.real}", "namespace": ns,
        "policy": {"messages_via_chat": ["bridged"], "tool_allowlists": {"tools": ["lookup"]}, "valkey_idempotency_namespace": ns + "-replay"},
        "env": {"GEMINI_API_KEY": lab.PROVIDER_KEY + "-g", "FORGEBENCH_GATEWAY_VALKEY_URL": f"redis://127.0.0.1:{STORE.real}/0"}}


async def provision(ns):
    import policy
    policy.NAMESPACE = ns; os.environ["FORGEBENCH_GATEWAY_BUDGET_URL"] = f"redis://127.0.0.1:{STORE.real}/0"; await policy.initialize(); os.environ.pop("FORGEBENCH_GATEWAY_BUDGET_URL")


def start(name):
    port = lab.free_port(); c = config(name, port); root = ROOT / name; root.mkdir(mode=0o700); asyncio.run(provision(c["namespace"])); env = hybrid_gate.configure(c, root); env.pop("FORGEBENCH_GATEWAY_BUDGET_URL")
    log = open(ROOT / f"{name}.log", "wb")
    if name == "native":
        own = {k: v for k, v in env.items() if k.startswith("FORGEBENCH_GATEWAY_") or k.endswith("_API_KEY")}
        (root / "c.json").write_text(json.dumps({**{k: v for k, v in c.items() if k not in ("policy", "env")}, "env": own})); p = subprocess.Popen([os.environ["BINARY"], str(root / "c.json")], stdout=log, stderr=log)
    else:
        # Python alone, on TCP.
        code = "import sys; sys.path.insert(0, %r); import forgebench_gateway; print('gateway', forgebench_gateway.__file__, flush=True); import backend, forgebench_gateway.workers as w; sys.exit(w.serve(w.Options(app='backend:gateway', workers=1, host='127.0.0.1', port=%d, keep_alive=75, proxy_headers=False, log_level='warning')))" % (str(HERE / "half"), port)
        p = subprocess.Popen([sys.executable, "-c", code], env={**os.environ, **env, "PYTHONPATH": f"{HERE / 'half'}:{env['PYTHONPATH']}"}, stdout=log, stderr=log, cwd=ROOT)  # Not /app: an older gateway is there.
    for _ in range(400):
        try:
            x = lab.Client(port, 2); x.send(lab.head("/health/readiness", method="GET")); ok = x.read(2).status == 200; x.close()
            if ok: return p, port, root
        except (OSError, lab.Incomplete): pass
        if p.poll() is not None: break
        time.sleep(.05)
    raise SystemExit(f"{name} did not start: " + (ROOT / f"{name}.log").read_text()[-2000:])


msgs = [{"role": "user", "content": "hi"}]
ROUTES = {
    "chat": ("/v1/chat/completions", {"model": "chat", "messages": msgs, "max_tokens": 16}),
    "chat-tools": ("/v1/chat/completions", {"model": "tools", "messages": msgs, "max_tokens": 16}),
    "messages": ("/v1/messages", {"model": "claude", "messages": msgs, "max_tokens": 16}),
    "bridged": ("/v1/messages", {"model": "bridged", "messages": msgs, "max_tokens": 16}),
    "count": ("/v1/messages/count_tokens", {"model": "claude", "messages": msgs}),
    "responses": ("/v1/responses", {"model": "chat", "input": "hi", "store": False, "max_output_tokens": 16}),
    "input-tokens": ("/v1/responses/input_tokens", {"model": "chat", "input": "hi"}),
    "compact": ("/v1/responses/compact", {"model": "chat", "input": [{"role": "user", "content": "hi"}]}),
    "embeddings": ("/v1/embeddings", {"model": "embed", "input": "hi"}),
    "google": ("/v1beta/models/google:generateContent", {"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}),
}


class R:
    def __init__(self, path, body): self.path, self.body, self.raw, self.auth, self.headers, self.method = path, copy.deepcopy(body), None, "demo", [], "POST"
def who(c): return lambda r: setattr(r, "auth", c)
def put(**k): return lambda r: r.body.update(k)
def hdr(n, v): return lambda r: r.headers.append((n, v))
def raw(f): return lambda r: setattr(r, "raw", f)
FAULTS = {
    "no key": who(None), "wrong key": who("wrong"), "expired": who("expired"), "no grant": who("narrow"), "no money": who("broke"), "two keys": hdr("x-api-key", "sk-other"), "wrong method": lambda r: setattr(r, "method", "GET"),
    "query": lambda r: setattr(r, "path", r.path + "?x=1"), "not json": raw(lambda b: b"{nope"), "array": raw(lambda b: b"[]"), "no model": lambda r: r.body.pop("model", None), "number model": put(model=1), "unknown model": put(model="nope"),
    "hidden model": put(model="hidden"), "other family": put(model="claude"), "source": put(source=5), "operator field": put(api_base="x"), "client id": put(client_id="x"), "team id": put(team_id="x"), "unknown field": put(zzz=1),
    "bad stream": put(stream="yes"), "stream": put(stream=True), "no messages": put(messages=[]), "bad tools": put(tools=[{"type": "function", "function": {"name": "other"}}]), "bad gemini history": put(messages=[{"role": "assistant", "content": None, "provider_specific_fields": {"thought_signatures": ["s"]}, "tool_calls": [{"id": "a__thought__b", "type": "function", "function": {"name": "f", "arguments": "{}"}}]}]),
    "session": put(previous_response_id="r"), "store": put(store=True), "key": hdr("idempotency-key", "k-{n}"), "bad key": hdr("idempotency-key", ""), "two idempotency keys": lambda r: r.headers.extend([("idempotency-key", "a"), ("idempotency-key", "b")]),
    "beta": hdr("anthropic-beta", "x"), "version": hdr("anthropic-version", "2023-06-01"), "retry": hdr("x-stainless-retry-count", "1"), "litellm": hdr("x-litellm-tags", "x"), "no limit": lambda r: [r.body.pop(k, None) for k in ("max_tokens", "max_output_tokens")],
}
KEEP = ("content-type", "retry-after", "x-should-retry", "allow", "idempotent-replayed", "cache-control", "location")


def send(port, r, n):
    body = lab.enc(r.body) if r.raw is None else r.raw(r.body); token = TOKENS.get(r.auth, r.auth and "sk-wrong"); c = lab.Client(port, 15)
    try:
        c.send(lab.head(r.path, token, [(k, v.replace("{n}", str(n))) for k, v in r.headers], body, method=r.method), body); x = c.read(15)
        try: shown = json.loads(x.body)
        except ValueError: shown = [json.loads(l[6:]) if l.startswith("data: {") else l for l in x.body.decode("latin1").split("\n")]
        if isinstance(shown, dict): shown.pop("id", None); shown.pop("created", None)
        return x.status, shown, tuple((k, v.lower()) for k in KEEP for v in lab.vals(x.headers, k))
    except (lab.Incomplete, AssertionError) as e: return "broken", str(e)[:80], ()
    finally: c.close()


def expected(route, a, b):
    """Differences with a cause outside the order of checks. Anything else fails."""
    text = json.dumps(b[1])
    if a[0] == 400 and b[0] == 503 and "Embeddings pricing unavailable" in text: return "ruling: refused before admission"
    # Python's provider addresses can't all be moved to the lab. It got as far as sending, and so did native.
    if route in ("responses", "compact") and "ConnectError: Provider connection failed" in text and a[0] in (200, 502): return "lab: Python can't reach the provider"
    if route == "google" and a[:2] == b[:2] and a[0] == 502: return "lab: Python can't reach the provider"
    return None


def main():
    native, python = start("native"), start("python"); print((ROOT / 'python.log').read_text().split(chr(10))[0]); count, bad, n = collections.Counter(), {}, 0
    for route, (path, body) in ROUTES.items():
        for names in [(), *itertools.combinations(FAULTS, 1), *itertools.combinations(FAULTS, 2)]:
            r = R(path, body); [FAULTS[f](r) for f in names]; n += 1
            a, b = send(native[1], r, n), send(python[1], r, n); count["pairs" if len(names) == 2 else "single"] += 1
            why = a != b and expected(route, a, b)
            if why: count[why] += 1
            elif a != b: bad[route, names] = (a, b)
    # A key revoked by Python's own registry, on the native gateway.
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
    r = R(*ROUTES["chat"]); r.auth = "gone"; before = send(native[1], r, 0)[0]; SQLiteClientKeys(native[2] / "keys.db").revoke(TOKENS["gone"]); after = send(native[1], r, 0)[0]
    for p in (native[0], python[0]): p.terminate(); p.wait(20)
    text = (ROOT / "native.log").read_text() + "".join(f.read_text() for f in native[2].glob("*.log")); secrets = [*TOKENS.values(), lab.PROVIDER_KEY, '"hi"']
    alone = {k for k in bad if len(k[1]) < 2}; caused = collections.Counter()
    for (route, names), (a, b) in bad.items(): caused[route, *(f for f in names if (route, (f,)) in alone)] += 1
    group = collections.defaultdict(list)
    for k, (a, b) in bad.items(): group[k[0], str(a)[:170], str(b)[:170]].append("+".join(k[1]) or "nothing")
    for (route, a, b), names in sorted(group.items(), key=lambda x: -len(x[1])): print(f"{len(names)} {route}: {', '.join(names[:5])}\n    native {a}\n    python {b}")
    print(json.dumps({**count, "different": len(bad), "revoked key": [before, after], "secrets in the log": sum(s in text for s in secrets), "log lines": text.count("\n")}))
    STORE.kill(); return 1 if bad or (before, after) != (200, 401) else 0


if __name__ == "__main__": sys.exit(main())
