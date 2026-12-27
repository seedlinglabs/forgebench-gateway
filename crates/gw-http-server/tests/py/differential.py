"""Paths, aliases, health routes and response IDs against the Python code. Run in the image with PYTHONPATH=/p/src."""
import asyncio, http.client, json, os, random, re, subprocess, sys, time
from pathlib import Path
from urllib.parse import unquote

import httpx
from forgebench_gateway import standalone
from forgebench_gateway.standalone_http import UnversionedRoutes, _with_request_ids, record_granted_alias

OUT = Path(__file__).resolve().parents[2] / "out"
rng = random.Random(7)
count = 0


def start(port, **env):
    p = subprocess.Popen([OUT / "echo", f"127.0.0.1:{port}", "2"], env={**os.environ, **env}, stdout=subprocess.DEVNULL)
    while subprocess.run(["bash", "-c", f"exec 3<>/dev/tcp/127.0.0.1/{port}"], stderr=subprocess.DEVNULL).returncode: time.sleep(0.05)
    return p, http.client.HTTPConnection("127.0.0.1", port, timeout=10)


def native(c, method, target, headers=()):
    c.putrequest(method, target, skip_accept_encoding=True)
    for k, v in headers: c.putheader(k, v)
    c.endheaders(); r = c.getresponse()
    return r.status, [(k.lower(), v) for k, v in r.getheaders()], r.read()


async def python(app, method, target, **extra):
    """The response of an ASGI application, called as Uvicorn calls it."""
    raw, _, query = target.partition("?"); out = {"body": b""}
    async def receive(): return {"type": "http.request", "body": b"", "more_body": False}
    async def send(m):
        if m["type"] == "http.response.start": out.update(status=m["status"], headers=[(k.decode("latin1").lower(), v.decode("latin1")) for k, v in m["headers"]])
        else: out["body"] += m.get("body", b"")
    await app({"type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1", "method": method, "scheme": "http", "path": unquote(raw), "raw_path": raw.encode(),
               "query_string": query.encode(), "root_path": "", "headers": [(b"host", b"t")], "client": ("127.0.0.1", 1), "server": ("127.0.0.1", 80), **extra}, receive, send)
    return out["status"], out["headers"], out["body"]


def same(what, a, b):
    global count; count += 1
    if a != b: sys.exit(f"DIFFERENT {what}\n native {a}\n python {b}")


off, c0 = start(9001); on, c1 = start(9002, LITELLM="1")

# 1. Decoding and unversioned aliases
async def show(scope, receive, send):
    await send({"type": "http.response.start", "status": 200, "headers": []}); await send({"type": "http.response.body", "body": scope["path"].encode()})
known = [p for p in UnversionedRoutes._paths] + ["/v1/models", "/models/a", "/responses/x", "/files/x/content", "/files/x", "/batches/b/cancel", "/batches", "/chat", "/key", "/healthz", "/v1", "/v1/"]
bits = ["%2F", "%2f", "%0A", "%0D", "%", "%4", "%zz", "%C3%A9", "%ff", "%E2%82", "%F0%9F%98%80", "%ED%A0%80", "%25", "/", "//", "a", ".", "..", ";", "%00", "%20", "+", "content", "cancel", "/v1", "%76"]
for _ in range(20000):
    t = rng.choice(known)
    for _ in range(rng.randrange(4)):
        i = rng.randrange(1, len(t) + 1); t = t[:i] + rng.choice(bits) + t[i:]
    if rng.random() < .2: i = rng.randrange(1, len(t)); t = t[:i] + "%%%02X" % ord(t[i]) + t[i + 1:]
    if t.startswith("//"): continue  # http.client and proxies read these as host names
    if rng.random() < .2: t += "?x=%2F"
    if "health" in unquote(t): continue
    for c, app in ((c0, show), (c1, UnversionedRoutes(show))):
        same(t, native(c, "GET", t, [("x-make", "200|")])[2], asyncio.run(python(app, "GET", t))[2])

# 2. IDs and correlation headers around any response
names = ["x-request-id", "X-Request-ID", "request-id", "x-litellm-call-id", "X-LiteLLM-Model-Group", "x-other", "retry-after", "content-type"]
paths = ["/v1/messages", "/v1/messages/", "/v1/messages/count_tokens", "/v1/responses/compact", "/responses/compact", "/v1/responses/compact//", "/v1/chat/completions", "/v1%2Fmessages", "/x"]
for _ in range(6000):
    status, path = rng.choice([200, 201, 400, 404, 409, 429, 500, 503]), rng.choice(paths)
    alias = rng.choice(["", "gpt-4", "a~b", "~a", "a~", "é", "x" * 512, "x" * 513, "a\x7f", "~"]); heads = [(rng.choice(names), "v%d" % i) for i in range(rng.randrange(4))]
    async def app(scope, receive, send):
        if alias: record_granted_alias(scope, alias.replace("~", " "))
        await send({"type": "http.response.start", "status": status, "headers": [(k.encode(), v.encode()) for k, v in heads]}); await send({"type": "http.response.body", "body": b""})
    if "\x7f" in alias: continue
    make = "|".join([str(status), alias, *(f"{k}={v}" for k, v in heads)])
    for c, litellm in ((c0, False), (c1, True)):
        a, b = native(c, "GET", path, [("x-make", make.encode("latin1"))]), asyncio.run(python(_with_request_ids(app, litellm_correlation=litellm), "GET", path))
        def plain(headers):
            ids = {v for k, v in headers if k == "x-request-id"}; assert len(ids) == 1 and re.fullmatch("[0-9a-f]{32}", min(ids)), headers
            return sorted((k, "ID" if v in ids else v) for k, v in headers if k not in ("date", "content-length"))
        same((make, path), (a[0], plain(a[1])), (b[0], plain(b[1])))

# 3. Health routes of the real application
real = standalone.create_app(environ={"FORGEBENCH_GATEWAY_MODELS": '{"a":"openai/gpt-4o-mini"}', "FORGEBENCH_GATEWAY_TOKEN": "t" * 40, "OPENAI_API_KEY": "synthetic"})
async def health():
    async with real.router.lifespan_context(real):
        for path in ("/healthz", "/health/liveliness", "/health/liveness", "/health/readiness", "/health%2Freadiness?x=1"):
            for method in ("GET", "POST", "PUT", "DELETE", "HEAD", "OPTIONS"):
                keep = lambda r: (r[0], sorted(h for h in r[1] if h[0] in ("content-type", "allow", "content-length")), b"" if method == "HEAD" else r[2])
                same((method, path), keep(native(c0, method, path)), keep(await python(real, method, path)))
asyncio.run(health())
for p in (off, on): p.terminate()
print(count, "comparisons, all the same")
