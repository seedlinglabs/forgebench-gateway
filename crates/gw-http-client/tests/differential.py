"""Compare the crate with the Python transport. Run in the fb-rust image:

PYTHONPATH=/p/src python tests/differential.py /target/debug/examples/probe [cases]
"""
import asyncio, base64, gzip, json, os, random, socket, struct, re, subprocess, sys, threading, zlib
from collections import Counter

import httpx

from forgebench_gateway.gateway_core import errors as core
from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.providers import errors, transport

R = random.Random(7)
PROBE, CASES = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 20000
CLEAN = {k: v for k, v in os.environ.items() if not k.lower().endswith("_proxy")}
os.environ.clear(); os.environ.update(CLEAN)
probe = subprocess.Popen([PROBE], stdin=subprocess.PIPE, stdout=subprocess.PIPE, env=CLEAN)
counts, skipped, bad = Counter(), Counter(), []


def ask_all(questions):
    def feed():
        for q in questions: probe.stdin.write(json.dumps(q).encode() + b"\n")
        probe.stdin.flush()
    t = threading.Thread(target=feed); t.start()
    out = [json.loads(probe.stdout.readline()) for _ in questions]; t.join(); return out


def compare(name, questions, wanted):
    for q, got, want in zip(questions, ask_all(questions), wanted):
        counts[name] += 1
        if got != want:
            if hides_more(name, got, want): skipped[name + ": hides more than Python"] += 1
            else: bad.append((name, q, got, want))


def visible(text):
    """How often each run of 1 to 4 characters is readable. Hiding more can only lower a count."""
    text = re.sub(r"(?i)bearer\s+(?=\*\*\*)", "bearer ", text)
    parts = re.split(r"[*\s]+", text.lower())
    return Counter(p[i:i + n] for p in parts for n in range(1, 5) for i in range(len(p) - n + 1))


def hides_more(name, got, want):
    if name == "error body":
        if len(want["message"]) >= 1900 or {**got, "message": 0, "code": 0, "type": 0} != {**want, "message": 0, "code": 0, "type": 0}: return False
        if any(got[k] not in (None, want[k]) for k in ("code", "type")): return False
        got, want = got["message"], want["message"]
    elif name != "mask": return False
    return not visible(got) - visible(want)


# ---------------------------------------------------------------- masks
SECRETS = ["k-1234567", "k-1234567-long", "sk-secretsecret", "é*key", ""]
BITS = ["Bearer ", "bearer", "BEARER\t", "sk-", "AIza", "abcdefgh", "ABCDEFGHIJKLMNOPQRSTUVWX", "0123456789", " ", "_", "-", ".", "é", "ß", "中", "\n", "\x1c",
        "\x85", "\u2003", "=", "/", "~", "\"", "\\", "*", "{", "x", "Bearer sk-", "\u0301", "²", "\u0345", "\u093e", "\u05b0", "\u24b6", "\u017f", "\u212a", "\u0131", "٣", "\\n", "\\u000a", "%20", "%3D", "==", "+", *SECRETS]
def junk(n=12): return "".join(R.choice(BITS) for _ in range(R.randrange(n)))
def some_secrets(): return sorted(R.sample(SECRETS, R.randrange(4)), key=len, reverse=True)
qs = [{"do": "mask", "text": junk(), "secrets": some_secrets()} for _ in range(CASES)]
compare("mask", qs, [errors.mask(q["text"], q["secrets"]) for q in qs])

# ---------------------------------------------------------------- Retry-After
def date():
    d, y, h, m, s = R.randrange(0, 33), R.choice([R.randrange(1970, 2100), R.randrange(0, 100), 1900]), R.randrange(25), R.randrange(61), R.randrange(61)
    mon = R.choice("Jan Feb Mar Apr May Jun Jul Aug Sep Oct Nov Dec Foo".split()); w = R.choice("Mon Tue Sat Sun Xxx".split()); lw = R.choice(["Monday", "Sunday", "Thursday"])
    t = f"{h:02}:{m:02}:{s:02}"
    return R.choice([f"{w}, {d:02} {mon} {y:04} {t} GMT", f"{lw}, {d:02}-{mon}-{y % 100:02} {t} GMT", f"{w} {mon} {d:2} {t} {y:04}", f"{w} {mon} {d:02} {t} {y:04}", f"{w}, {d:02} {mon} {y:04} {t} UTC"])
def retry():
    v = R.choice([date, date, date, lambda: str(R.randrange(10 ** R.randrange(1, 13))), junk, lambda: "٣", lambda: ""])()
    return R.choice(["", " ", "\t"]) + (v if R.random() < .9 or not v else v[:R.randrange(len(v))]) + R.choice(["", " "])
qs = [{"do": "retry", "text": retry(), "now": R.choice([0, 1.5e9 + R.random(), 8e8])} for _ in range(CASES)]
compare("retry-after", qs, [[core.public_retry_after(q["text"]), core.retry_delay(q["text"], now=q["now"])] for q in qs])

# ---------------------------------------------------------------- error bodies
SCALARS = [None, True, False, 0, -0.0, 1, 1.5, 1e22, 1e-7, 10 ** 30, "", " ", "x", "it's", 'a "q"', "a'b\"c", "tab\t\n", "é\u00a0", "sk-abcdefghij", "invalid_request", "rate-limit", "9x", "a" * 64, "a" * 65, SECRETS[0]]
def value(depth=2):
    if depth and R.random() < .3: return R.choice([lambda: [value(depth - 1) for _ in range(R.randrange(3))], lambda: {R.choice(["a", "it's", "é"]): value(depth - 1) for _ in range(R.randrange(3))}])()
    return R.choice(SCALARS)
def envelope():
    err = {k: value() if R.random() < .5 else R.choice(["slow down", "rate_limit", None]) for k in R.sample(["message", "type", "code", "param", "usage"], R.randrange(5))}
    body = {k: v for k, v in (("error", err if R.random() < .85 else value()), ("type", R.choice(["error", "x", None])), ("request_id", R.choice(["r1", 5])), ("message", value()), ("usage", {})) if R.random() < (.9 if k == "error" else .25)}
    text = json.dumps(body, ensure_ascii=R.random() < .5)
    roll = R.random()
    if roll < .05: text = text.replace('"message"', '"type": "dup", "message"')
    elif roll < .1: text = text[:R.randrange(len(text) + 1)]
    elif roll < .15: text = junk(30)
    elif roll < .17: text = "\ufeff" + text
    elif roll < .2: text = "[" * R.randrange(400) + text
    raw = text.encode("utf-8")
    if R.random() < .05 and raw: i = R.randrange(len(raw)); raw = raw[:i] + bytes([R.randrange(256)]) + raw[i:]
    return raw
def as_dict(e):
    fields = getattr(e, "provider_fields", {})
    return {"status": e.status_code, "message": e.detail, "code": fields.get("code"), "type": fields.get("type"), "retry": core.public_retry_after(e.retry_after), "plain429": getattr(e, "unmetered_429", False), "rejected": e.reply_rejected}
def python_error(q):
    return as_dict(errors.http_error(httpx.Response(q["status"], headers=q["headers"]), q["body"].encode("latin-1"), secrets=q["secrets"]))
qs, want = [], []
while len(qs) < CASES:
    hs = [["retry-after", v] for v in [R.choice(["3", " 5", "x", "sk-abcdefghij"])] * R.choice([0, 1, 1, 2])]
    q = {"do": "error", "status": R.choice([302, 400, 401, 429, 429, 429, 500, 529]), "headers": hs, "body": envelope().decode("latin-1"), "secrets": some_secrets()}
    qs.append(q); want.append(python_error(q))
compare("error body", qs, want)
# Python accepts these in a diagnostic. The shared Rust parser doesn't, and shows the raw text.
for body in (b'{"error":{"message":"a","x":NaN}}', b'{"error":{"message":"a","x":1e999}}', b'{"error":{"message":"a\\ud800"}}', b'{"error":{"message":"a","x":' + b"[" * 600 + b"]" * 600 + b"}}"):
    q = {"do": "error", "status": 400, "headers": [], "body": body.decode("latin-1"), "secrets": []}
    skipped["known: lenient JSON" if ask_all([q])[0] != python_error(q) else "same"] += 1

# ---------------------------------------------------------------- proxies
HOSTS = ["example.com", "a.example.com", "notexample.com", "10.0.0.1", "localhost", "[::1]", "x.y.co", "com"]
def no_proxy(): return R.choice(HOSTS + ["*", ".example.com", "*.example.com", "10.0.0.0/8", "::1", "https://example.com", "http://a.example.com:8080", "example.com:8443", "LOCALHOST", "Example.COM", "", "example.com:443", "all://x.y.co", "://", "co", "2001:db8::/32"])
def env():
    e = {}
    for name in ("http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "ALL_PROXY", "all_proxy", "Https_Proxy"):
        if R.random() < .3: e[name] = R.choice(["http://p1:3128", "https://p2", "p3:80", "http://u:p%40@p4:1/x", "", "HTTP://P5:9"])
    for name in ("NO_PROXY", "no_proxy"):
        if R.random() < .5: e[name] = R.choice([",", ", "]).join(no_proxy() for _ in range(R.randrange(4)))
    if R.random() < .1: e["REQUEST_METHOD"] = "GET"
    return e
def python_proxy(e, urls):
    with_env = {**CLEAN, **e}; os.environ.clear(); os.environ.update(with_env)
    try:
        maps = httpx.AsyncClient(verify=transport._tls())._mounts  # Pattern order and matching are httpx's own.
        proxies = {k.pattern: v for k, v in maps.items()}
        out = []
        for u in urls:
            found = next((t for p, t in maps.items() if p.matches(httpx.URL(u))), None)
            if found is None: out.append(None); continue
            o = found._pool._proxy_url; scheme = o.scheme.decode()
            out.append(f"{scheme}://{o.host.decode()}:{o.port or (443 if scheme == 'https' else 80)}")
        return out
    except Exception: return "refused"
    finally: os.environ.clear(); os.environ.update(CLEAN)
qs = []
for _ in range(CASES // 5):
    qs.append({"do": "proxy", "env": list(env().items()), "urls": [f"{s}://{h}{p}/v1" for h in HOSTS for s, p in (("https", ""), ("http", ""), ("https", ":8443"), ("http", ":8080"))]})
compare("proxy choice", qs, [python_proxy(dict(q["env"]), q["urls"]) for q in qs])

# ---------------------------------------------------------------- whole exchanges
packed, raw_deflate = gzip.compress(b'{"b":2}'), (lambda c: c.compress(b'{"b":2}') + c.flush())(zlib.compressobj(wbits=-15))
err = b'{"error":{"message":"bad secret-key","type":"x"}}'
def cl(head, body): return b"HTTP/1.1 " + head + b"\r\nContent-Length: %d\r\n\r\n" % len(body) + body
CH = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
REPLIES = {
    "plain": cl(b"200 OK\r\nX-Multi: a\r\nx-multi: b\r\nSet-Cookie: s=1", b"{}"), "gzip": cl(b"200 OK\r\nContent-Encoding: gzip", packed), "deflate": cl(b"200 OK\r\nContent-Encoding: deflate", zlib.compress(b'{"b":2}')),
    "raw deflate": cl(b"200 OK\r\nContent-Encoding: deflate", raw_deflate), "bad gzip": cl(b"200 OK\r\nContent-Encoding: gzip", b"{}"), "identity": cl(b"200 OK\r\nContent-Encoding: identity", b"{}"),
    "chunked": CH + b"2\r\n{}\r\n0\r\n\r\n", "trailers": CH + b"2;x=y\r\n{}\r\n0\r\nA: b\r\n\r\n", "bad chunk": CH + b"zz\r\n", "cut chunk": CH + b"5\r\n{}", "cut after chunk": CH + b"2\r\n{}\r\n",
    "204": b"HTTP/1.1 204 No\r\n\r\n", "until close": b"HTTP/1.1 200 OK\r\n\r\n{}", "http/1.0": b"HTTP/1.0 200 OK\r\n\r\n{}", "latin-1": cl(b"200 OK\r\nX-Name: caf\xe9", b"{}"), "utf-8": cl("200 OK\r\nX-Name: café".encode(), b"{}"),
    "cut": b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}", "cut head": b"HTTP/1.1 200 OK\r\nX-Cut: cut", "nothing": b"", "invalid": b"nonsense\r\n\r\n", "two lengths": b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\n{}x",
    "same lengths": b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 2\r\n\r\n{}", "length and chunked": CH[:-2] + b"Content-Length: 9\r\n\r\n2\r\n{}\r\n0\r\n\r\n", "interim": b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 103 Early\r\nA: b\r\n\r\n" + cl(b"200 OK", b"{}"),
    "429": cl(b"429 Slow\r\nRetry-After: 3", err), "gzip error": cl(b"400 No\r\nContent-Encoding: gzip", gzip.compress(err)), "br error": cl(b"400 No\r\nContent-Encoding: br", b"x"), "cut gzip error": cl(b"400 No\r\nContent-Encoding: gzip", packed[:-3]),
    "error with extra": cl(b"400 No\r\nContent-Encoding: gzip", packed + b"x"), "large error": cl(b"500 No", b"x" * 70000), "bomb": cl(b"500 No\r\nContent-Encoding: gzip", gzip.compress(b" " * 10 ** 6)), "edge error": cl(b"500 No", b"x" * 65536),
    "cut error": b"HTTP/1.1 500 No\r\nContent-Length: 99\r\n\r\npart", "redirect": cl(b"307 Go\r\nLocation: http://127.0.0.2/", b""), "304": b"HTTP/1.1 304 Same\r\n\r\n", "reset": (b"", "reset"), "reset in head": (b"HTTP/1.1 500 No\r\nConte", "reset"), "reset after error head": (b"HTTP/1.1 500 No\r\nContent-Length: 99\r\n\r\n", "reset"),
    "reset in error": (b"HTTP/1.1 500 No\r\nContent-Length: 99\r\n\r\npart", "reset"), "reset after error": (cl(b"429 Slow\r\nConnection: close\r\nRetry-After: 3", err), "reset"), "reset in large error": (b"HTTP/1.1 500 No\r\nContent-Length: 70000\r\n\r\nxx", "reset"),
    "reset in reply": (b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}", "reset"), "slow": None, "slow body": (b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}", None),
}
# (message difference only) Python's text comes from h11, ssl or the operating system.
KNOWN = {"bad gzip", "bad chunk", "cut chunk", "cut after chunk", "cut", "cut head", "nothing", "invalid", "two lengths", "cut error", "slow body", "reset", "reset in head", "reset after error head", "reset in error", "reset in reply"}
seen = []
async def serve(reader, writer):
    try:
        path = (await reader.readuntil(b"\r\n")).split(b" ")[1].decode(); head = await reader.readuntil(b"\r\n\r\n")
        size = int(head.lower().split(b"content-length:")[1].split(b"\r\n")[0]); body = await reader.readexactly(size)
        drop = (b"user-agent", b"connection", b"accept-encoding")
        seen.append((path, sorted(l.lower() for l in head[:-4].split(b"\r\n") if not l.lower().startswith(drop)), body))
        reply = REPLIES[path[1:].replace("%20", " ")]
        if isinstance(reply, tuple) and reply[1] == "reset":
            writer.write(reply[0]); await writer.drain(); await asyncio.sleep(.05)
            writer.get_extra_info("socket").setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0)); return
        if isinstance(reply, tuple): writer.write(reply[0]); await writer.drain(); reply = None
        if reply is None: await asyncio.sleep(3)
        else: writer.write(reply); await writer.drain()
    except (asyncio.IncompleteReadError, ConnectionError): pass
    finally: writer.close()
async def exchanges():
    server = await asyncio.start_server(serve, "127.0.0.1", 0); origin = f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}"
    loop = asyncio.get_running_loop()
    for stream in (False, True):
        for name in [*REPLIES, None]:
            url = f"{origin}/{name.replace(' ', '%20')}" if name else "http://127.0.0.1:1/"
            timeout = .3 if name and "slow" in name else 5
            seen.clear()
            with transport.native_attempts(1, stream_idle=5.0 if stream else None), transport.track_dispatch() as tracker:
                args = dict(headers={"content-type": "application/json", "authorization": "Bearer secret-key"}, content=b'{"a":"\xc3\xa9"}', timeout=timeout, secrets=("secret-key",))
                try:
                    if stream:
                        s = await transport.open_stream(url, **args); r = s.response
                        try: body = b"".join([c async for c in s])
                        except httpx.HTTPError as e: raise errors.transport_error(e, accepted=True)
                    else: r = await transport.send(url, **args); body = r.content
                    want = [r.status_code, [list(h) for h in r.headers.multi_items()], body.decode("latin-1")]
                except GatewayError as e: want = as_dict(e)
                want = [want, tracker.started]
            q = {"do": "send", "url": url, "key": "secret-key", "body": '{"a":"é"}', "timeout": timeout, **({"idle": 5.0} if stream else {})}
            got = (await loop.run_in_executor(None, ask_all, [q]))[0]
            counts["exchange"] += 1
            if name and (len(seen) != 2 or seen[0] != seen[1]): bad.append(("request bytes", name, seen[1:], seen[:1]))
            if isinstance(want[0], dict) and isinstance(got[0], dict):
                # The new type gives a rejected reply its status. Python renders the same 502.
                if got[0]["rejected"]: got[0]["status"] = None
                if name in KNOWN or name is None:
                    skipped["message text only"] += got[0]["message"] != want[0]["message"]; got[0]["message"] = want[0]["message"]
            if name == "same lengths" and got[0][1] == want[0][1] * 2:
                skipped["repeated equal Content-Length kept"] += 1; got[0][1] = want[0][1]
            if got != want: bad.append(("exchange", (name, stream), got, want))
    server.close()
    await transport.aclose_clients()
asyncio.run(exchanges())

print("compared", dict(counts), "| declared", dict(skipped), "| different", dict(Counter(b[0] for b in bad)))
for name, q, got, want in bad[-12:]: print(f"\n{name}\n  {str(q)[:600]}\n  rust   {str(got)[:500]}\n  python {str(want)[:500]}")
sys.exit(bool(bad))
