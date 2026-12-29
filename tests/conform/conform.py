"""Black-box conformance suite. README.md has the rules and the config.

  python3 conform.py --cmd "gateway {config}" [--only 2,3.1] [--skip 9] [--json out.json] [--slow] [--list] [-v]
The first part of an item's number is its rule. Exit status is 0 only when nothing failed.
"""
import argparse, collections, json, math, os, random, resource, secrets, socket, statistics, sys, threading, time, traceback
from concurrent.futures import ThreadPoolExecutor
from decimal import Decimal
import lab as L
from lab import *

TESTS = []
def t(num, title, timeout=20, fresh=False, slow=False, main=True):
    def add(f): TESTS.append(dict(num=num, title=title, f=f, timeout=timeout, slow=slow, main=main)); return f
    return add
def each(num, title, cases, timeout=20, **k):
    """One item per case: fn(g, *case[1:]), numbered num.a, num.b ..."""
    def add(f):
        for i, c in enumerate(cases): TESTS.append(dict(num=f"{num}{chr(97 + i) if i < 26 else 'z' + chr(71 + i)}", title=f"{title}: {c[0]}", f=(lambda g, f=f, c=c: f(g, *c[1:])), timeout=timeout, slow=k.get("slow", False), main=True))
        return f
    return add

class Fail(AssertionError): pass
def need(ok, why):
    if not ok: raise Fail(why)
def eq(got, want, what):
    if got != want: raise Fail(f"{what}: got {str(got)[:300]}, expected {str(want)[:300]}")

ACT = 1000 * 2 + 50 * 8  # what the default mock usage costs
LAB = None
def mock(): return LAB.mock
def chat(text="hi", **k): return {"model": CHAT, "messages": [{"role": "user", "content": text}], "max_tokens": 16, **k}
def msgs(text="hi", **k): return {"model": MSGS, "max_tokens": 16, "messages": [{"role": "user", "content": text}], **k}
def body_for(path, text="hi", **k): return (chat if path == P_CHAT else msgs)(text, **k)
BOTH = [("chat", P_CHAT), ("messages", P_MSGS)]
def mark(): return "mark-" + secrets.token_hex(6)

def strings(v):
    if isinstance(v, str): return len(v.encode())
    if isinstance(v, list): return sum(map(strings, v))
    if isinstance(v, dict): return sum(map(strings, v.values()))
    return 0
def estimate(q):
    n = strings(q.get("messages")) + strings(q.get("system")) + strings(q.get("tools"))
    i = math.ceil((n + 32 * len(q["messages"])) / 4); o = q.get("max_tokens", q.get("max_completion_tokens"))
    if type(o) is not int or o <= 0: o = max(16, i // 2)
    return i * 2 + o * 8

class Money:
    """Balance changes of one client: four (committed, held) pairs since the start."""
    def __init__(self, g, client="demo"): self.g, self.c = g, client; self.a = g.snap(client)
    def diff(self):
        d = [(y[0] - x[0], y[1] - x[1]) for x, y in zip(self.a, self.g.snap(self.c))]
        need(len(set(d)) == 1, f"the four balances disagree: {d}"); return d[0]
    def spent(self, amount, held=0, what="ledger (spent, held)"): eq(self.diff(), (amount, held), what)
    def soon(self, amount, held=0, timeout=3):
        end = now() + timeout
        while (d := self.diff()) != (amount, held) and now() < end: time.sleep(.05)
        eq(d, (amount, held), "ledger (spent, held)")
    def pending(self, settle=.4):
        """One hold stays: nothing spent, held > 0, and it does not get released shortly after."""
        end = now() + 3
        while self.diff() == (0, 0) and now() < end: time.sleep(.05)
        time.sleep(settle); d = self.diff(); need(d[0] == 0 and d[1] > 0, f"expected a pending hold and no spend, got (spent, held) = {d}"); return d[1]

def nothing_sent(): time.sleep(.03); eq(len(mock().reqs), 0, "requests that reached the upstream")
def denied(g, r, status, m=None):
    ok = status if isinstance(status, tuple) else (status,)
    need(r.status in ok, f"status {r.status}, expected {' or '.join(map(str, ok))}; body {r.body[:160]!r}"); nothing_sent()
    if m: m.spent(0)
def ok(r, status=200): need(r.status == status, f"status {r.status}, expected {status}; body {r.body[:200]!r}"); return r
def loads(b): return json.loads(b, parse_float=Decimal)
def closes(c, timeout=3): need(c.gone(timeout) is not None, "the connection was left open")
def sane(g): ok(g.call(P_CHAT, chat("still alive")))

# ================================================================ 0 command
@t("0.1", "GET /health/readiness is 200")
def _(g):
    c = g.client(); c.send(head("/health/readiness", method="GET")); ok(c.read(3)); c.close()
def bad_config(make):
    def run(g):
        p = LAB.root / f"bad-{secrets.token_hex(3)}.json"; make(p, dict(g.config, listen=f"127.0.0.1:{free_port()}"))
        import shlex, subprocess
        r = subprocess.Popen(shlex.split(LAB.cmd.replace("{config}", str(p))), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, start_new_session=True, cwd=LAB.cwd)
        try: out, _ = r.communicate(timeout=10)
        except subprocess.TimeoutExpired: os.killpg(r.pid, 9); r.wait(); raise Fail("kept running on a bad config")
        need(r.returncode > 0, f"exit code {r.returncode}"); need(out.strip(), "no message printed")
    return run
def without(k): return lambda p, c: p.write_text(json.dumps({a: b for a, b in c.items() if a != k}))
each("0.2", "bad config exits non-zero with a message", [("missing file", bad_config(lambda p, c: None)), ("not JSON", bad_config(lambda p, c: p.write_text("{nope"))), ("no upstream", bad_config(without("upstream"))),
    ("no keys", bad_config(without("keys"))), ("unknown family", bad_config(lambda p, c: p.write_text(json.dumps(dict(c, models={CHAT: {"family": "nope", "model": "x"}}))))) ])(lambda g, f: f(g))

# ================================================================ 1 credentials and grants
def raw_call(g, hs, path=P_CHAT, body=None):
    b = enc(body or body_for(path)); c = g.client(); c.send(head(path, None, hs, b), b)
    try: return c.read(5)
    finally: c.close()
@each("1.1", "accepts", [(f"{a} on {n}", p, a) for n, p in BOTH for a in ("bearer", "x-api-key")])
def _(g, path, auth): m = Money(g); ok(g.call(path, body_for(path), auth=auth)); m.spent(ACT)
B = lambda s: ("authorization", s)
@each("1.2", "401 for", [("no credential", lambda k: []), ("a wrong token", lambda k: [B("Bearer sk-wrong")]), ("a wrong x-api-key", lambda k: [("x-api-key", "sk-wrong")]), ("both headers", lambda k: [B("Bearer " + k), ("x-api-key", k)]),
    ("repeated authorization", lambda k: [B("Bearer " + k), B("Bearer " + k)]), ("repeated x-api-key", lambda k: [("x-api-key", k), ("x-api-key", k)]), ("a second, wrong authorization", lambda k: [B("Bearer " + k), B("Bearer nope")]),
    ("Basic scheme", lambda k: [B("Basic " + k)]), ("no scheme", lambda k: [B(k)]), ("an empty bearer", lambda k: [B("Bearer ")]), ("an empty x-api-key", lambda k: [("x-api-key", "")]), ("token plus suffix", lambda k: [B("Bearer " + k + "x")]),
    ("the provider key", lambda k: [B("Bearer " + PROVIDER_KEY)]), ("the hash as token", lambda k: [B("Bearer " + hashlib.sha256(k.encode()).hexdigest())])])
def _(g, hs): m = Money(g); denied(g, raw_call(g, hs(g.tokens["demo"])), 401, m)
@t("1.2y", "401 for a token in the query only")
def _(g): b = enc(chat()); c = g.client(); c.send(head(P_CHAT + "?key=" + g.tokens["demo"], None, (), b), b); denied(g, c.read(5), 401); c.close()
@t("1.3", "401 for an expired key")
def _(g): denied(g, g.call(P_CHAT, chat(), "expired"), 401)
@t("1.4", "a key that expires in the future works")
def _(g): ok(g.call(P_CHAT, chat(), "future"))
@t("1.5", "a key expires while the gateway runs")
def _(g):
    k = g.config["keys"][[x["client"] for x in g.config["keys"]].index("soon")]["expires_at"]
    if k > time.time(): time.sleep(k - time.time() + .2)
    denied(g, g.call(P_CHAT, chat(), "soon"), 401)
@t("1.6", "403 for an operation that is not granted")
def _(g): denied(g, g.call(P_MSGS, msgs(), "chatonly"), 403); ok(g.call(P_CHAT, chat(), "chatonly"))
@t("1.7", "401 comes before the body is parsed")
def _(g): denied(g, raw_call(g, [], body=b"{nope"), 401)

# ================================================================ 2 body and framing
def H(g, *extra, path=P_CHAT): return ("\r\n".join([f"POST {path} HTTP/1.1", "host: g", "authorization: Bearer " + g.tokens["demo"], "content-type: application/json", *extra]) + "\r\n\r\n").encode("latin1")
def framing(g, raw, statuses=(400,), closed=True, after=b""):
    m = Money(g); c = g.client(5); c.send(raw)
    r = c.read(4); need(r.status in statuses, f"status {r.status}, expected one of {statuses}; body {r.body[:120]!r}")
    if closed:
        c.timeout = 3
        try: r2 = c.start(now() + 2); raise Fail(f"a second response ({r2.status}) followed: request smuggling")
        except Incomplete as e: need("closed" in str(e), "the connection was left open")
    c.close(); nothing_sent(); m.spent(0)
J = enc(chat()); N = len(J); SMUG = H
def inner(g): return head(P_CHAT, g.tokens["demo"], (), J) + J
@each("2.1", "ambiguous or malformed framing is 400 and close", [
    ("Content-Length and chunked", lambda g: H(g, f"content-length: {N}", "transfer-encoding: chunked") + ch(J) + END),
    ("chunked, then a short Content-Length, with a smuggled request", lambda g: H(g, "transfer-encoding: chunked", "content-length: 5") + END + inner(g)),
    ("two different Content-Length", lambda g: H(g, f"content-length: {N}", f"content-length: {N + 1}") + J),
    ("two different Content-Length, smuggled", lambda g: H(g, "content-length: 0", f"content-length: {N}") + J),
    ("Content-Length list with different values", lambda g: H(g, f"content-length: {N}, {N + 1}") + J),
    ("negative Content-Length", lambda g: H(g, "content-length: -5") + J), ("signed Content-Length", lambda g: H(g, f"content-length: +{N}") + J), ("hex Content-Length", lambda g: H(g, f"content-length: 0x{N:x}") + J),
    ("Content-Length with a space inside", lambda g: H(g, "content-length: 1 2") + J), ("empty Content-Length", lambda g: H(g, "content-length:") + J), ("letters in Content-Length", lambda g: H(g, f"content-length: {N}a") + J)])
def _(g, raw): framing(g, raw(g))
@t("2.1y", "Content-Length beyond 64 bits is refused")
def _(g): framing(g, H(g, "content-length: 184467440737095516170") + J, (400, 413))
@each("2.2", "bad chunked coding is 400 and close", [
    ("size is not hex", lambda g: b"xyz\r\n" + J + b"\r\n" + END), ("empty size", lambda g: b"\r\n" + J + b"\r\n" + END), ("negative size", lambda g: b"-5\r\nhello\r\n" + END), ("0x prefix", lambda g: b"0x%x\r\n%s\r\n" % (N, J) + END),
    ("space before the size", lambda g: b" %x\r\n%s\r\n" % (N, J) + END), ("data longer than its size", lambda g: b"%x\r\n%s\r\n" % (N - 2, J) + END), ("no CRLF after the data", lambda g: b"%x\r\n%s" % (N, J) + END)])
def _(g, raw): framing(g, H(g, "transfer-encoding: chunked") + raw(g))
@t("2.2y", "chunk size beyond 64 bits is refused")
def _(g): framing(g, H(g, "transfer-encoding: chunked") + b"1000000000000000a\r\n" + J + b"\r\n" + END, (400, 413))
@each("2.3", "Transfer-Encoding other than chunked is refused", [("gzip, chunked", "gzip, chunked"), ("xchunked", "xchunked"), ("chunked, identity", "chunked, identity"), ("identity", "identity"), ("chunked repeated", "chunked\r\ntransfer-encoding: chunked")])
def _(g, te): framing(g, H(g, "transfer-encoding: " + te) + ch(J) + END, (400, 501))
@each("2.4", "malformed header section is 400 and close", [("space before the colon", "x-a : 1"), ("folded line", "x-a: 1\r\n folded"), ("no colon", "nonsense"), ("NUL in a value", "x-a: a\0b"), ("space in a name", "x a: 1")])
def _(g, line): framing(g, H(g, line, f"content-length: {N}") + J)
@t("2.5", "broken request line is refused and the gateway survives")
def _(g):
    for raw in (b"NONSENSE\r\n\r\n", b"\x16\x03\x01\x02\0\x01\0\x01\xfc\x03\x03" + bytes(80) + b"\r\n\r\n", b"POST\r\n\r\n", b"POST /v1/chat/completions HTTP/9.9\r\nhost: g\r\n\r\n"):
        c = g.client(4); c.send(raw)
        try: need(c.read(3).status >= 400, f"{raw[:20]!r} was accepted")
        except Incomplete as e: need("closed" in str(e), f"{raw[:20]!r}: no answer and no close")
        c.close()
    nothing_sent(); sane(g)
@t("2.6", "2 MiB of headers is refused, not buffered or fatal")
def _(g):
    c = g.client(6); r = flood(c, H(g, *(f"x-{i}: {'a' * 1000}" for i in range(2000)), f"content-length: {N}") + J)
    need(r is None or 400 <= r.status < 500, f"status {r and r.status}"); nothing_sent(); sane(g)
def flood(c, data, timeout=15):
    """Send while watching for an early answer. None if the peer closed without one."""
    c.s.setblocking(False); v, end = memoryview(data), now() + timeout
    while v and now() < end:
        r, w, _ = select.select([c.s], [c.s], [], 1)
        if r: break
        if w:
            try: v = v[c.s.send(v[:1 << 18]):]
            except BlockingIOError: pass
            except OSError: break
    c.s.setblocking(True)
    try: return c.read(max(1, end - now()))
    except Incomplete as e:
        if "closed" in str(e): return None
        raise
    except OSError: return None
def padded(size, make=chat):
    base = len(enc(make(""))); q = make("x" * (size - base)); b = enc(q); assert len(b) == size; return b
def chunked(b, n=65536): return b"".join(ch(b[i:i + n]) for i in range(0, len(b), n)) + END
@each("2.7", "a body of exactly 16 MiB passes unchanged", [("Content-Length, chat", chat, P_CHAT, False), ("chunked, chat", chat, P_CHAT, True), ("Content-Length, messages", msgs, P_MSGS, False)], timeout=60)
def _(g, make, path, chunks):
    b = padded(LIMIT, make); m = Money(g); c = g.client(40)
    c.send(H(g, "transfer-encoding: chunked" if chunks else f"content-length: {len(b)}", path=path), chunked(b) if chunks else b)
    ok(c.read(40)); c.close(); eq(len(mock().reqs), 1, "upstream requests"); q = mock().reqs[0].json(); want = json.loads(b); want["model"] = UPSTREAM[want["model"]]; need(q == want, "the upstream body differs"); m.spent(ACT)
@each("2.8", "413 above 16 MiB", [("Content-Length", False), ("chunked", True)], timeout=60)
def _(g, chunks):
    b = padded(LIMIT + 1); m = Money(g); c = g.client(30)
    r = flood(c, H(g, "transfer-encoding: chunked" if chunks else f"content-length: {len(b)}") + (chunked(b) if chunks else b), 30); c.close()
    need(r is not None, "closed without an answer"); denied(g, r, 413, m)
@t("2.8c", "413 for a declared 10 GB body without waiting for it")
def _(g): c = g.client(5); c.send(H(g, "content-length: 10000000000")); denied(g, c.read(4), 413); c.close()
@t("2.9", "chunked body in 1-byte chunks, with extensions and trailers")
def _(g):
    b = enc(chat("tiny \u00e9 chunks")); c = g.client(); c.send(H(g, "transfer-encoding: chunked"), b"".join(b"1;a=b\r\n%c\r\n" % x for x in b), b"0\r\nx-trailer: 1\r\n\r\n")
    ok(c.read()); eq(mock().reqs[0].json()["messages"], json.loads(b)["messages"], "messages"); need(b"x-trailer" not in mock().reqs[0].raw, "trailer forwarded")
    ok(g.call(P_CHAT, chat(), conn=c)); c.close()
@t("2.10", "request arriving one byte at a time")
def _(g):
    b = enc(chat("slow")); c = g.client()
    for x in head(P_CHAT, g.tokens["demo"], (), b) + b: c.send(bytes([x])); time.sleep(.0005)
    ok(c.read()); c.close()
@t("2.11", "Expect: 100-continue is answered or the body is accepted anyway")
def _(g):
    b = enc(chat("expect")); c = g.client(); c.send(head(P_CHAT, g.tokens["demo"], [("expect", "100-continue")], b))
    select.select([c.s], [], [], 1); c.send(b); ok(c.read()); c.close()
@t("2.12", "client gone halfway through its body: nothing sent, nothing held")
def _(g): m = Money(g); b = enc(chat()); c = g.client(); c.send(head(P_CHAT, g.tokens["demo"], (), b), b[:20]); time.sleep(.1); c.close(); time.sleep(.3); nothing_sent(); m.spent(0)
@t("2.13", "wrong method or path is 404 or 405")
def _(g):
    for method, path in (("GET", P_CHAT), ("POST", "/v1/nope"), ("GET", "/"), ("DELETE", P_MSGS), ("POST", "/v1/chat/completions/x"), ("POST", "/V1/chat/completions")):
        c = g.client(4); b = b"" if method != "POST" else enc(chat()); c.send(head(path, g.tokens["demo"], (), b, method=method), b); r = c.read(3); c.close(); need(r.status in (404, 405), f"{method} {path}: {r.status}")
    nothing_sent()

# ================================================================ 3 strict JSON
def T(frag): return b'{"model":"%s","max_tokens":16,"messages":[{"role":"user","content":%s}]}' % (CHAT.encode(), frag)
def X(frag): return b'{"model":"%s","max_tokens":16,"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","x":%s}}}]}' % (CHAT.encode(), frag)  # five levels around frag, in a place where every gateway takes any JSON
def x_of(q): return q["tools"][0]["function"]["parameters"]["x"]
G = T(b'"hi"')
@each("3.1", "400 for", [("an empty body", b""), ("blank body", b"  \n"), ("trailing data", G + b"x"), ("a second document", G + G), ("trailing comma", G[:-1] + b",}"), ("truncated", G[:-1]), ("single quotes", G.replace(b'"', b"'")), ("a comment", b"/**/" + G),
    ("NaN", X(b"NaN")), ("Infinity", X(b"Infinity")), ("-Infinity", X(b"-Infinity")), ("leading zero", X(b"01")), ("leading plus", X(b"+1")), ("1.", X(b"1.")), (".5", X(b".5")), ("1e", X(b"1e")), ("a lone minus", X(b"-")), ("True", X(b"True")), ("tru", X(b"tru")),
    ("missing colon", X(b'{"a" 1}')), ("missing comma", X(b"[1 2]")), ("array trailing comma", X(b"[1,]")), ("unquoted key", X(b"{a:1}"))])
def _(g, b): m = Money(g); denied(g, g.call(P_CHAT, b), 400, m)
@each("3.2", "400 for the string", [("bad escape \\x", T(rb'"\x41"')), ("short \\u", T(rb'"\u12"')), ("bad hex in \\u", T(rb'"\u12G4"')), ("lone high surrogate", T(rb'"\ud800"')), ("lone low surrogate", T(rb'"\udc00"')), ("high surrogate then text", T(rb'"\ud800abcdef"')),
    ("high surrogate then \\u0041", T(rb'"\ud800\u0041"')), ("two high surrogates", T(rb'"\ud83d\ud83d"')), ("lone surrogate in a key", X(rb'{"\ud800":1}')), ("raw newline", T(b'"a\nb"')), ("raw NUL", T(b'"a\0b"')), ("raw tab", T(b'"a\tb"')), ("unterminated", T(b'"abc')[:-3]),
    ("byte ff", T(b'"\xff"')), ("overlong c0 80", T(b'"\xc0\x80"')), ("overlong e0 80 80", T(b'"\xe0\x80\x80"')), ("encoded surrogate ed a0 80", T(b'"\xed\xa0\x80"')), ("above U+10FFFF", T(b'"\xf4\x90\x80\x80"')), ("truncated UTF-8", T(b'"\xe2\x82"')), ("stray continuation", T(b'"\x80"')),
    ("bad UTF-8 after 64 ASCII bytes", T(b'"' + b"a" * 64 + b'\xff' + b'b' * 64 + b'"')), ("bad UTF-8 in a key", X(b'{"\xff":1}')), ("bad UTF-8 outside strings", G + b"\xff"), ("UTF-16", G.decode().encode("utf-16"))])
def _(g, b): m = Money(g); denied(g, g.call(P_CHAT, b), 400, m)
@t("3.2y", "400 for a UTF-8 byte order mark")
def _(g): denied(g, g.call(P_CHAT, b"\xef\xbb\xbf" + G), 400)
@each("3.3", "duplicate keys are 400", [("top-level model", b'{"model":"%s",' % OTHER.encode() + G[1:]), ("same model twice", b'{"model":"%s",' % CHAT.encode() + G[1:]), ("escaped spelling of model", rb'{"mod\u0065l":"%s",' % OTHER.encode() + G[1:]), ("escaped, upper-case hex", rb'{"\u006Dodel":"%s",' % OTHER.encode() + G[1:]),
    ("stream", G[:-1] + b',"stream":false,"stream":true}'), ("escaped stream", G[:-1] + rb',"stream":false,"stre\u0061m":true}'), ("max_tokens", G[:-1] + b',"max_tokens":99999}'), ("nested in a message", T(b'"hi","content":"ho"')), ("deep in tools", X(b'[{"a":[{"b":{"c":1,"d":2,"c":3}}]}]')),
    ("escaped, deep", X(rb'{"a":{"k\/y":1,"k/y":2}}')), ("empty key", X(b'{"":1,"":2}')), ("non-ASCII against its escape", X(b'{"\xc3\xa9":1,"\\u00e9":2}')), ("surrogate pair against UTF-8", X(b'{"\xf0\x9f\x98\x80":1,"\\ud83d\\ude00":2}')),
    ("first and last of 1000 keys", X(b"{" + b",".join(b'"k%d":1' % i for i in range(1000)) + b',"k0":2}')), ("long keys that differ only by escape", X(b'{"%s":1,"%s":2}' % (b"k" * 300, b"k" * 299 + rb"\u006b")))])
def _(g, b): m = Money(g); denied(g, g.call(P_CHAT, b), 400, m)
@t("3.4", "keys that only look alike are accepted")
def _(g):
    b = X(rb'{"a":1,"A":2,"a ":3,"\u0061b":4,"b":{"a":1},"c":[{"a":1},{"a":1}],"\\u0061":5,"e\u0301":6,"\u00e9":7}'); ok(g.call(P_CHAT, b)); eq(x_of(mock().reqs[0].json()), x_of(json.loads(b)), "x upstream")
@t("3.5", "nesting to depth 512 passes, beyond is 400")
def _(g):
    deep = lambda d: X(b"[" * (d - 5) + b"]" * (d - 5))
    ok(g.call(P_CHAT, deep(510))); mock().reset(); denied(g, g.call(P_CHAT, deep(515)), 400)
    o = lambda d: X(b'{"a":' * (d - 5) + b"1" + b"}" * (d - 5)); ok(g.call(P_CHAT, o(510))); mock().reset(); denied(g, g.call(P_CHAT, o(515)), 400)
@t("3.6", "nesting of 1,000,000 does not crash")
def _(g):
    for b in (b"[" * 10**6, X(b"[" * 10**6 + b"]" * 10**6), X(b'{"a":' * 10**6)): denied(g, g.call(P_CHAT, b), 400)
    sane(g)
@each("3.7", "404 for", [("an unknown model", enc(chat(model="nope"))), ("a model not granted", enc(chat(model=OTHER))), ("the upstream model name", enc(chat(model="gpt-4o-mini"))), ("no model", enc({"messages": []})), ("a numeric model", enc(chat(model=1))), ("a null model", enc(chat(model=None))),
    ("a list model", enc(chat(model=[CHAT]))), ("an empty model", enc(chat(model=""))), ("another case", enc(chat(model=CHAT.upper()))), ("alias plus NUL", enc(chat(model=CHAT + "\0"))), ("a top-level array", b"[]"), ("a top-level string", b'"x"'), ("top-level null", b"null"), ("model only in a nested object", b'{"x":{"model":"%s"},"messages":[]}' % CHAT.encode())])
def _(g, b): m = Money(g); denied(g, g.call(P_CHAT, b), 404, m)
@t("3.8", "a model of the other family is refused")
def _(g): denied(g, g.call(P_MSGS, msgs(model=CHAT)), (400, 403, 404)); denied(g, g.call(P_CHAT, chat(model=MSGS)), (400, 403, 404))
@t("3.9", "escaped spelling of the model key and value is understood")
def _(g):
    ok(g.call(P_CHAT, G.replace(b'"model":"lab-chat"', rb'"m\u006fdel":"lab\u002dchat"'))); q = json.loads(mock().reqs[0].body, object_pairs_hook=lambda p: p)
    eq([v for k, v in q if k == "model"], [UPSTREAM[CHAT]], "model fields upstream")
@t("3.10", "white space, big numbers, escapes and Unicode survive")
def _(g):
    b = b' \r\n\t' + X(rb'{"n":[123456789012345678901234567890,-0,1.10,1E5,1e-7,0.1,3.141592653589793238],"s":"\"\\\/\b\f\n\r\t\u0000\ud83d\ude00 \u2028 ' + "é漢😀\x7f".encode() + b'","e":[],"o":{},"t":true,"f":false,"z":null}') + b"\n\t "
    ok(g.call(P_CHAT, b)); a, w = x_of(loads(mock().reqs[0].body)), x_of(loads(b))
    for k in w: eq([v if type(v) is int else float(v) for v in a[k]] if k == "n" else a.get(k), [v if type(v) is int else float(v) for v in w[k]] if k == "n" else w[k], "field " + k)

# ================================================================ 4 estimate (seen as the hold while a request is in flight)
def hold_of(g, path, q, client="demo"):
    gate, m, out = threading.Event(), Money(g, client), []
    def h(w, r): gate.wait(8); auto(w, r)
    mock().handler = h; th = threading.Thread(target=lambda: out.append(g.call(path, q, client))); th.start()
    end = now() + 5
    while not mock().reqs and th.is_alive() and now() < end: time.sleep(.005)
    d = m.diff(); gate.set(); th.join(10); need(out, "no answer"); ok(out[0]); m.spent(ACT); eq(d[0], 0, "spent while in flight"); return d[1]
tool = {"type": "function", "function": {"name": "read", "description": "Reads a file", "parameters": {"type": "object", "properties": {"path": {"type": "string", "description": "File path"}}, "required": ["path"]}}}
def even(make):
    for i in range(12):
        q = make("p" * i)
        if math.ceil((strings(q.get("messages")) + strings(q.get("system")) + 32 * len(q["messages"])) / 4) % 2 == 0: return q
@each("4.1", "the hold is exactly the estimate for", [("a plain chat", P_CHAT, chat("hello world")), ("rounding up", P_CHAT, chat("h")), ("many messages", P_CHAT, chat(messages=[{"role": "user", "content": "abc" * i} for i in range(9)])), ("content parts", P_CHAT, chat(messages=[{"role": "user", "content": [{"type": "text", "text": "one"}, {"type": "text", "text": "two two"}]}])),
    ("tools", P_CHAT, chat("x", tools=[tool, tool])), ("system blocks", P_MSGS, msgs("x", system=[{"type": "text", "text": "Be brief. é"}])), ("system string", P_MSGS, msgs("x", system="Be brief.")), ("fields that do not count", P_CHAT, chat("x", user="u" * 400, metadata={"a": "b" * 400})),
    ("multi-byte text", P_CHAT, enc({**chat(), "messages": [{"role": "user", "content": "é漢😀"}]}).replace(b"hi", b"hi")), ("raw UTF-8 text", P_CHAT, json.dumps(chat("é漢😀" * 5), ensure_ascii=False).encode()), ("max_completion_tokens", P_CHAT, {k: v for k, v in chat("x", max_completion_tokens=77).items() if k != "max_tokens"}),
    ("no output limit, small", P_CHAT, {"model": CHAT, "messages": [{"role": "user", "content": "x"}]}), ("no output limit, large", P_CHAT, even(lambda p: {"model": CHAT, "messages": [{"role": "user", "content": "y" * 4000 + p}]})), ("max_tokens 0", P_CHAT, chat("x", max_tokens=0)), ("max_tokens as a string", P_CHAT, chat("x", max_tokens="500"))])
def _(g, path, q): eq(hold_of(g, path, q), estimate(json.loads(q) if isinstance(q, bytes) else q), "held")

# ================================================================ 5 reservation
@t("5.1", "the ledger has the Python layout: marker, attempt entry, terms")
def _(g):
    ok(g.call(P_CHAT, chat())); m = time.strftime("%Y-%m", time.gmtime()); h = LAB.store.cmd("HGETALL", f"{g.ns}:month:{m}"); h = {h[i]: h[i + 1] for i in range(0, len(h), 2)} if isinstance(h, list) else h
    a = {k.decode(): v.decode() for k, v in h.items() if k.startswith(b"a:")}; need(a, "no attempt entries"); day = time.strftime("%Y-%m:%d:", time.gmtime())
    need(all(k[2:].startswith(day) and len(k) >= 13 + 16 for k in a), f"attempt IDs {list(a)[:2]}"); d = time.strftime("%Y-%m-%d", time.gmtime())
    for k, v in a.items():
        spent, est, terms = v.split(":", 2); cl = {c: json.dumps(sorted([f"{p}:{s}" for p in (d, m) for s in ("client:" + c, "team:" + g.team[c])]), separators=(",", ":")) for c in g.team}; need(terms in cl.values(), f"terms {terms}"); need(est.isdigit(), v)
@t("5.2", "at the exact limit it passes, one unit above it is 429", timeout=40)
def _(g):
    q = chat("boundary"); tg = tight(g)
    for c in ("exact", "monthexact"):
        i = tg.H; mock().handler = lambda w, r: auto(w, r, cost_usage(i)); m = Money(tg, c); ok(tg.call(P_CHAT, q, c)); m.spent(i); mock().reset(); denied(tg, tg.call(P_CHAT, q, c), 429, None); m.spent(i)
    for c in ("less", "monthless", "teamless", "teammonthless"): m = Money(tg, c); r = tg.call(P_CHAT, q, c); denied(tg, r, 429, m); need(isinstance(json.loads(r.body), dict) and r.body, "429 without an error body")
@t("5.3", "a team limit is shared by its clients", timeout=40)
def _(g):
    tg = tight(g); mock().handler = lambda w, r: auto(w, r, cost_usage(tg.H)); q = chat("boundary"); ok(tg.call(P_CHAT, q, "mate1")); mock().reset(); denied(tg, tg.call(P_CHAT, q, "mate2"), 429)
@t("5.4", "a burst of 100 with money for 10: exactly 10 pass", timeout=60)
def _(g):
    tg = tight(g); m = Money(tg, "burst")
    def h(w, r): time.sleep(.5); auto(w, r, cost_usage(tg.H))
    mock().handler = h
    with ThreadPoolExecutor(100) as ex: rs = list(ex.map(lambda _: tg.call(P_CHAT, chat("boundary"), "burst", timeout=20).status, range(100)))
    eq(dict(collections.Counter(rs)), {200: 10, 429: 90}, "statuses"); eq(len(mock().reqs), 10, "upstream requests"); m.spent(10 * tg.H)
def cost_usage(units, o=1): return ((units - 8 * o) // 2, o)
TIGHT = {}
def tight(g):
    if TIGHT.get("g") and TIGHT["g"].alive(): return TIGHT["g"]
    h = hold_of(g, P_CHAT, chat("boundary")); mock().reset(); assert h % 2 == 0, h; big = 10**11
    TIGHT["g"] = tg = Gateway(LAB, {"exact": dict(daily=h, monthly=h * 100), "monthexact": dict(daily=h, monthly=h), "less": dict(daily=h - 1, monthly=h * 9), "monthless": dict(daily=h - 1, monthly=h - 1), "teamless": dict(team_daily=h - 1, team_monthly=h * 9), "teammonthless": dict(team_daily=h - 1, team_monthly=h - 1),
        "mate1": dict(team="mates", team_daily=h, team_monthly=h * 9), "mate2": dict(team="mates", team_daily=h, team_monthly=h * 9), "burst": dict(daily=10 * h, monthly=100 * h)}, "tight"); tg.H = h; return tg
def timed(g, lo=0, hi=7, client="demo"):
    s = now(); r = g.call(P_CHAT, chat("store"), client, timeout=hi + 3); d = now() - s; need(d <= hi, f"answered after {d:.1f}s"); return r
def recovers(g, timeout=8):
    end = now() + timeout
    while True:
        r = g.call(P_CHAT, chat("recover"))
        if r.status == 200: return
        need(r.status == 503, f"status {r.status} while recovering"); need(now() < end, "no recovery"); time.sleep(.2)
@t("5.5", "frozen Valkey: 503 in about 2 s, nothing sent, then recovery", timeout=40)
def _(g):
    h = hold(g); m = Money(g); LAB.store.freeze()
    try: rs = list(ThreadPoolExecutor(8).map(lambda _: timed(g), range(8)))
    finally: LAB.store.thaw()
    eq({r.status for r in rs}, {503}, "statuses"); nothing_sent(); recovers(g); time.sleep(1.5); d = m.diff(); need(d[0] == ACT, f"spent {d[0]}"); need(d[1] <= 8 * h, f"held {d[1]}: more than one hold per refused request")
def hold(g):
    if not hasattr(g, "H"): h = hold_of(g, P_CHAT, chat("store")); mock().reset(); g.H = h
    return g.H
@t("5.6", "killed Valkey: 503 at once, nothing sent; restarted: works again", timeout=40)
def _(g):
    hold(g); m = Money(g); LAB.store.kill(); rs = [timed(g) for _ in range(4)]; eq({r.status for r in rs}, {503}, "statuses"); nothing_sent(); LAB.store.up(); recovers(g); d = m.diff(); eq(d, (ACT, 0), "ledger (spent, held)")
@t("5.7", "lost reply to a reservation: 503, nothing sent, at most one hold", timeout=30)
def _(g):
    h = hold(g); ok(g.call(P_CHAT, chat("store"))); mock().reset(); m = Money(g); LAB.store.saw = 0; LAB.store.lose = "EVAL"; r = timed(g); LAB.store.lose = None
    need(LAB.store.saw, "the gateway did not use EVAL or EVALSHA"); denied(g, r, 503); d = m.diff(); need(d[0] == 0 and d[1] in (0, h), f"ledger (spent, held) {d}, one hold is {h}"); recovers(g)
@t("5.8", "SCRIPT FLUSH while running: requests keep working")
def _(g): ok(g.call(P_CHAT, chat())); LAB.store.cmd("SCRIPT", "FLUSH"); m = Money(g); ok(g.call(P_CHAT, chat())); m.spent(ACT)
@t("5.9", "a month that was never provisioned is 503 and is not created", timeout=40)
def _(g):
    x = Gateway(LAB, {"demo": {}}, "nomonth", provision=False, wait=False)
    try:
        end = now() + LAB.start_timeout
        while True:
            try: r = x.call(P_CHAT, chat()); break
            except OSError: need(x.alive() and now() < end, f"gateway did not listen: {x.tail()}"); time.sleep(.1)
        denied(x, r, 503); eq(LAB.store.cmd("EXISTS", f"{x.ns}:month:{time.strftime('%Y-%m', time.gmtime())}"), 0, "month key exists")
    finally: x.stop()
@t("5.10", "a damaged ledger marker is 503")
def _(g):
    k = f"{g.ns}:month:{time.strftime('%Y-%m', time.gmtime())}"; LAB.store.cmd("HSET", k, "zz", "1")
    try: denied(g, g.call(P_CHAT, chat()), 503)
    finally: LAB.store.cmd("HDEL", k, "zz")
    sane(g)
@t("5.11", "Valkey lost between reserve and settle: an answer or an error, never a hang or a lost hold", timeout=30)
def _(g):
    h = hold(g); m = Money(g); LAB.store.saw = 0
    def f(w, r): LAB.store.lose = "EVAL"; auto(w, r)
    mock().handler = f; r = timed(g, hi=9); LAB.store.lose = None; time.sleep(.5); d = m.diff(); need(d in ((ACT, 0), (0, h)), f"ledger (spent, held) {d}"); need(r.status == 200 or r.status >= 500, f"status {r.status}"); mock().reset(); recovers(g)

# ================================================================ 6 forwarding
def up_one(): eq(len(mock().reqs), 1, "upstream requests"); return mock().reqs[0]
@each("6.1", "upstream request line and headers are only those allowed", BOTH)
def _(g, path):
    for stream in (False, True):
        mock().reset(); ok(g.call(path, body_for(path, stream=stream), headers=[("accept", "*/*"), ("user-agent", "secret-agent/1"), ("cookie", "a=b"), ("x-forwarded-for", "1.2.3.4"), ("x-stainless-os", "Lab"), ("anthropic-beta", "beta-1"), ("openai-organization", "org-client"), ("x-request-id", "client-id"), ("te", "trailers")]))
        r = up_one(); eq(r.line, f"POST {path} HTTP/1.1", "request line"); names = [k for k, _ in r.headers]
        allowed = {"host", "content-type", "content-length", "accept"} | ({"authorization"} if path == P_CHAT else {"x-api-key", "anthropic-version"}); extra = set(names) - allowed; need(not extra, f"extra upstream headers {sorted(extra)}"); eq(len(names), len(set(names)), "repeated headers")
        need({"host", "content-type", "content-length"} <= set(names), f"missing headers, got {names}"); eq(r.get("host"), f"127.0.0.1:{mock().port}", "host"); eq(int(r.get("content-length")), len(r.body), "content-length"); need(r.get("content-type").startswith("application/json"), r.get("content-type"))
@each("6.2", "provider credential, and nothing of the client", BOTH)
def _(g, path):
    for auth in ("bearer", "x-api-key"):
        mock().reset(); ok(g.call(path, body_for(path), auth=auth, headers=[("cookie", "leak=1"), ("x-custom", "leak-2"), ("user-agent", "leak-3")])); r = up_one()
        want = {"authorization": "Bearer " + PROVIDER_KEY} if path == P_CHAT else {"x-api-key": PROVIDER_KEY}
        eq({k: v for k, v in r.headers if k in ("authorization", "x-api-key", "proxy-authorization")}, want, "credentials"); need(g.tokens["demo"].encode() not in r.raw + r.body and b"leak" not in r.raw, f"client data leaked: {r.raw!r}")
@t("6.3", "anthropic-version: the client's, else 2023-06-01")
def _(g):
    ok(g.call(P_MSGS, msgs())); eq(vals(up_one().headers, "anthropic-version"), ["2023-06-01"], "default"); mock().reset(); ok(g.call(P_MSGS, msgs(), headers=[("Anthropic-Version", "2024-02-02")])); eq(vals(up_one().headers, "anthropic-version"), ["2024-02-02"], "client's")
rich = {"temperature": 0.7, "tools": [tool], "tool_choice": "auto", "stop": ["\n", "é"], "messages": [{"role": "system", "content": f'Say "model":"{CHAT}"'}, {"role": "user", "content": "a\\\"b\u2028 {}"}]}
@each("6.4", "only the top-level model changes in the body", BOTH)
def _(g, path):
    q = body_for(path, **{**rich, **({} if path == P_CHAT else {"tools": [{"name": "t", "input_schema": {"type": "object", "properties": {"model": {"const": MSGS}}}}], "tool_choice": {"type": "auto"}, "stop": None, "stop_sequences": ["x"], "messages": rich["messages"][1:]})}); q = {k: v for k, v in q.items() if v is not None}; ok(g.call(path, q)); eq(loads(up_one().body), loads(enc({**q, "model": UPSTREAM[q["model"]]})), "upstream body")
@each("6.4y", "unknown fields and nested model fields pass unchanged", BOTH)
def _(g, path): q = body_for(path, unknown_field={"model": CHAT, "n": [1, None, True, 1.5]}); q["messages"][0]["model"] = CHAT; ok(g.call(path, q)); eq(loads(up_one().body), loads(enc({**q, "model": UPSTREAM[q["model"]]})), "upstream body")
@each("6.5", "stream_options.include_usage is true upstream for", [("no stream_options", {}, {}), ("include_usage false", {"stream_options": {"include_usage": False}}, {}), ("include_usage true", {"stream_options": {"include_usage": True}}, {}), ("null stream_options", {"stream_options": None}, {}), ("empty stream_options", {"stream_options": {}}, {}), ("other options kept", {"stream_options": {"include_obfuscation": False, "z": [1]}}, {"include_obfuscation": False, "z": [1]}), ("stream_options first", "first", {})])
def _(g, extra, kept):
    q = {"stream_options": {}, "stream": True, **chat()} if extra == "first" else chat(stream=True, **extra)
    ok(g.call(P_CHAT, q)); u = json.loads(up_one().body, object_pairs_hook=lambda p: need(len(dict(p)) == len(p), f"duplicate keys upstream {p}") or dict(p)); eq(u, {**q, "model": UPSTREAM[CHAT], "stream_options": {**kept, "include_usage": True}}, "upstream body")
@t("6.6", "stream_options is not added to buffered chat or to messages")
def _(g):
    for path, k in ((P_CHAT, {}), (P_CHAT, {"stream": False}), (P_MSGS, {"stream": True})): mock().reset(); ok(g.call(path, body_for(path, **k))); need("stream_options" not in up_one().json(), f"added for {path} {k}")
@t("6.7", "upstream connections are kept alive")
def _(g):
    n = mock().conns; c = g.client()
    for _ in range(40): ok(g.call(P_CHAT, chat(), conn=c))
    c.close(); need(mock().conns - n <= 8, f"{mock().conns - n} new upstream connections for 40 requests in a row")
def dies(how):
    def h(w, r):
        if how == "rst": w.rst()
        elif how == "half": w.send(b"HTTP/1.1 200 OK\r\ncontent-le"); w.close()
        return False
    return h
@each("6.8", "no retry when the upstream takes the request and", [("closes", "close"), ("resets", "rst"), ("closes inside the header", "half")])
def _(g, how):
    ok(g.call(P_CHAT, chat())); time.sleep(.05); mock().reset(); mock().handler = dies(how); m = Money(g); r = g.call(P_CHAT, chat("once")); need(r.status >= 500, f"status {r.status}"); time.sleep(.4); eq(len(mock().reqs), 1, "upstream requests"); m.pending()
@t("6.9", "a pooled connection the upstream closed while idle is replaced")
def _(g):
    c = g.client()
    for i in range(12): ok(g.call(P_CHAT, chat(), conn=c)); mock().drop_all() if i % 2 else [w.close() for w in list(mock().live)]; time.sleep(.05)
    c.close(); eq(len(mock().reqs), 12, "upstream requests")
@t("6.10", "Connection: close from the upstream is honoured")
def _(g):
    def h(w, r): w.send(reply(200, answer(r.path, marker(r)), [("connection", "close")])); time.sleep(.2); return False
    mock().handler = h; c = g.client()
    for _ in range(4): ok(g.call(P_CHAT, chat(), conn=c))
    c.close(); eq(len(mock().reqs), 4, "upstream requests")
@t("6.11", "bytes after an upstream reply never become the next client's reply")
def _(g):
    evil = reply(200, answer(P_CHAT, "EVIL")); mock().handler = lambda w, r: w.send(reply(200, answer(r.path, marker(r))) + evil); c = g.client(); good = 0
    for _ in range(12):
        k = mark(); r = g.call(P_CHAT, chat(k), conn=c); need(b"EVIL" not in r.body, "a reply was desynchronised")
        if r.status == 200: need(k.encode() in r.body, "wrong reply"); good += 1
        time.sleep(.02)
    c.close(); need(good >= 1, "no request succeeded")

# ================================================================ 7 buffered replies
@each("7.1", "status and body pass, alias is restored, settled before the answer", BOTH)
def _(g, path):
    a = answer(path, 'x "model":"gpt-4o-mini" é😀\u2028', (123, 45), extra={"model": "gpt-4o-mini", "n": [1, 2.5, None]}); mock().handler = lambda w, r: w.send(reply(200, a)); m = Money(g); r = ok(g.call(path, body_for(path))); m.spent(123 * 2 + 45 * 8)
    eq(loads(r.body), loads(enc(model_out(path, a))), "body"); need((vals(r.headers, "content-type") or [""])[0].startswith("application/json"), "content-type")
@t("7.1y", "messages: the model field of the reply is left as the upstream sent it")
def _(g):
    eq(json.loads(ok(g.call(P_MSGS, msgs())).body)["model"], CLAUDE, "buffered model"); c = stream(g, P_MSGS); eq(got(c)[0][1]["message"]["model"], CLAUDE, "streamed model"); c.close()
def pieces(w, raw, step=1, gap=0):
    for i in range(0, len(raw), step): w.send(raw[i:i + step]); gap and time.sleep(gap)
@each("7.2", "upstream reply arriving", [("one byte at a time", lambda w, a: pieces(w, reply(200, a))), ("chunked", lambda w, a: w.send(reply(200, b"", [("transfer-encoding", "chunked")], cl=False), chunked(enc(a), 7))), ("chunked, one byte at a time", lambda w, a: pieces(w, reply(200, b"", [("transfer-encoding", "chunked")], cl=False) + chunked(enc(a), 5))),
    ("ended by close", lambda w, a: (w.send(reply(200, a, [("connection", "close")], cl=False)), False)[1]), ("after 100 Continue", lambda w, a: w.send(b"HTTP/1.1 100 Continue\r\n\r\n", reply(200, a))), ("with odd header case and spacing", lambda w, a: w.send(b"HTTP/1.1 200\r\nCONTENT-TYPE:application/json; charset=utf-8\r\nContent-LENGTH:   %d  \r\n\r\n" % len(enc(a)), enc(a)))])
def _(g, send):
    mock().handler = lambda w, r: send(w, answer(P_CHAT, "pieces")); m = Money(g); c = g.client()
    for _ in range(2): r = ok(g.call(P_CHAT, chat(), conn=c)); eq(json.loads(r.body)["choices"][0]["message"]["content"], "pieces", "content")
    c.close(); m.spent(2 * ACT)
@t("7.3", "a 5 MiB reply")
def _(g): big = "z" * (5 << 20); mock().handler = lambda w, r: w.send(reply(200, answer(P_CHAT, big))); m = Money(g); r = ok(g.call(P_CHAT, chat())); need(json.loads(r.body)["choices"][0]["message"]["content"] == big, "content differs"); m.spent(ACT)
@each("7.4", "a cut reply is a 5xx and keeps the hold", [("short of Content-Length", lambda a: reply(200, a)[:-9]), ("inside a chunk", lambda a: reply(200, b"", [("transfer-encoding", "chunked")], cl=False) + chunked(enc(a), 50)[:200]), ("without the last chunk", lambda a: reply(200, b"", [("transfer-encoding", "chunked")], cl=False) + ch(enc(a)))])
def _(g, raw):
    def h(w, r): w.send(raw(answer(P_CHAT))); return False
    mock().handler = h; m = Money(g); r = g.call(P_CHAT, chat()); need(r.status >= 500, f"status {r.status}, body {r.body[:80]!r}"); eq(len(mock().reqs), 1, "upstream requests"); m.pending()
def bad_usage(path): i, o = ("prompt_tokens", "completion_tokens") if path == P_CHAT else ("input_tokens", "output_tokens"); return i, o
@each("7.5", "a full reply without valid usage keeps the hold", [(f"{n}, {w}", p, u) for n, p in BOTH for w, u in (("no usage", None), ("null fields", (None, None)), ("negative", (-1, 5)), ("strings", ("10", "5")), ("fractions", (1.5, 2)), ("booleans", (True, True)), ("output missing", (5,)), ("beyond 2^63", (10**19, 1)))], timeout=20)
def _(g, path, u):
    i, o = bad_usage(path); a = answer(path, usage=None if u is None else {i: u[0], **({o: u[1]} if len(u) > 1 else {})}); mock().handler = lambda w, r: w.send(reply(200, a)); m = Money(g); r = g.call(path, body_for(path)); need(r.status == 200 or r.status >= 500, f"status {r.status}"); m.pending()
@t("7.6", "a 200 that is not JSON keeps the hold")
def _(g): mock().handler = lambda w, r: w.send(reply(200, b"<html>")); m = Money(g); g.call(P_CHAT, chat()); m.pending()
@t("7.7", "messages: cache tokens count as input")
def _(g): mock().handler = lambda w, r: w.send(reply(200, answer(P_MSGS, usage={"input_tokens": 10, "cache_creation_input_tokens": 200, "cache_read_input_tokens": 3000, "output_tokens": 7}))); m = Money(g); ok(g.call(P_MSGS, msgs())); m.spent(3210 * 2 + 7 * 8)
@t("7.8", "zero usage settles zero")
def _(g): mock().handler = lambda w, r: w.send(reply(200, answer(P_CHAT, usage=(0, 0)))); m = Money(g); ok(g.call(P_CHAT, chat())); m.spent(0)
@t("7.9", "actual cost above the hold is settled in full")
def _(g): mock().handler = lambda w, r: w.send(reply(200, answer(P_CHAT, usage=(10**5, 10**4)))); m = Money(g); ok(g.call(P_CHAT, chat())); m.spent(2 * 10**5 + 8 * 10**4)
@t("7.9b", "usage that the model can't have is not charged, the hold stays")
def _(g): mock().handler = lambda w, r: w.send(reply(200, answer(P_CHAT, usage=(10**6, 10**5)))); m = Money(g); ok(g.call(P_CHAT, chat())); m.pending()

# ================================================================ 8 streams
def parse(e):
    kind, d = None, []
    for l in e.replace(b"\r\n", b"\n").split(b"\n"):
        if l.startswith(b"event:"): kind = l[6:].strip().decode()
        elif l.startswith(b"data:"): d.append(l[5:].removeprefix(b" "))
    d = b"\n".join(d); return (kind, d if d == b"[DONE]" else loads(d)) if d else None
def model_out(path, d):
    """The alias for Chat. Messages pass unchanged, but the Python gateway also restores the alias there (item 7.1y)."""
    if path == P_CHAT: return {**d, "model": CHAT}
    if d.get("model") == CLAUDE: return {**d, "model": MSGS}
    if isinstance(d.get("message"), dict): return {**d, "message": model_out(path, d["message"])}
    return d
def expected(path, evs, include=False):
    out = []
    for e in evs:
        p = parse(e)
        if not p: continue
        k, d = p
        if path == P_CHAT and d != b"[DONE]":
            if d.get("choices") == [] and d.get("usage") and not include: continue
        out.append((k, d if d == b"[DONE]" else model_out(path, d)))
    return out
def stream(g, path, conn=None, client="demo", **k):
    c = conn or g.client(); b = enc(body_for(path, stream=True, **k)); c.send(head(path, g.tokens[client], (), b), b); ok(c.start()); return c
def got(c, timeout=5): return [p for e in c.events(timeout) if (p := parse(e))]
def feed(evs, framing=lambda b: ch(b), tail=END, gap=0):
    def h(w, r):
        w.send(SSE_HEAD)
        for e in evs: w.send(framing(e)); gap and time.sleep(gap)
        w.send(tail)
    return h
def same(a, b):
    b = [(k, {x: v for x, v in d.items() if (x, v) != ("usage", None)} if isinstance(d, dict) else d) for k, d in b]  # The gateway drops "usage": null.
    if a != b:
        for i, (x, y) in enumerate(zip(a + [None], b + [None])):
            if x != y: raise Fail(f"event {i}: got {str(x)[:260]}, expected {str(y)[:260]} ({len(a)} events, expected {len(b)})")
@each("8.1", "events pass in order, settled before the end of the response", BOTH)
def _(g, path):
    evs = events(path, ("a", 'b "model":"gpt-4o-mini"', "é😀\n\n", ""), (777, 33)); mock().handler = feed(evs); m = Money(g); c = stream(g, path); r = got(c); m.spent(777 * 2 + 33 * 8); c.close(); same(r, expected(path, evs)); need(vals(c.r.headers, "content-type")[0].startswith("text/event-stream"), "content-type")
@each("8.2y", "the first event is passed on before the second is sent", BOTH)
def _(g, path):
    go = threading.Event(); evs = events(path)
    def h(w, r): w.send(SSE_HEAD, ch(evs[0])); go.wait(6); w.send(*map(ch, evs[1:]), END)
    mock().handler = h; c = g.client(3); b = enc(body_for(path, stream=True)); c.send(head(path, g.tokens["demo"], (), b), b)
    try: c.start(); c.event(2)
    except Incomplete: raise Fail("held back until the second event") from None
    finally: go.set(); c.close()
@each("8.2", "each event is passed on before the next is sent", BOTH, timeout=40)
def _(g, path):
    evs = events(path, tuple(f"w{i} " for i in range(40))); evs = [e for e in evs if not (path == P_CHAT and b'"choices": []' in e)] if path == P_CHAT else evs; ack, sent = threading.Semaphore(0), []
    if path == P_CHAT: usage = [e for e in events(P_CHAT) if b'"choices": []' in e]; evs = evs[:-1] + [usage[0] + evs[-1]]
    def h(w, r):
        w.send(SSE_HEAD)
        for e in evs: sent.append(now()); w.send(ch(e)); len(sent) > 1 and ack.acquire(timeout=3)
        w.send(END)
    mock().handler = h; c = stream(g, path); lat = []
    for i in range(len(evs)):
        e = c.event(2.5); need(e, f"stream ended at event {i}"); lat.append((now() - sent[i]) * 1000); i and ack.release()
    need(c.event(2) is None, "extra event"); c.close(); med = statistics.median(lat); need(med < 30, f"median delay {med:.1f} ms: events are batched"); need(max(lat) < 500, f"event {lat.index(max(lat))} was held back for {max(lat):.0f} ms"); return f"median delay {med:.2f} ms, max {max(lat):.1f}"
CUT = {P_CHAT: events(P_CHAT, ("é😀",), (321, 12)), P_MSGS: events(P_MSGS, ("é😀",), (321, 12))}
@each("8.3", "events split at every byte", [(f"{n}, {w}", p, s) for n, p in BOTH for w, s in (("one byte per chunk", 1), ("three bytes per chunk", 3), ("two parts at every position", 0))], timeout=90)
def _(g, path, step):
    raw = b"".join(CUT[path]); want = expected(path, CUT[path]); m = Money(g); c = g.client()
    if step:
        mock().handler = feed([raw[i:i + step] for i in range(0, len(raw), step)]); same(got(stream(g, path, c)), want); m.spent(321 * 2 + 12 * 8)
    else:
        pos = [0]
        def h(w, r): i = pos[0]; w.send(SSE_HEAD + ch(raw[:i])); time.sleep(.001); w.send(ch(raw[i:]) + END)
        mock().handler = h; n = 0
        for i in range(1, len(raw), 1 if len(raw) < 700 else 2): pos[0] = i; same(got(stream(g, path, c)), want); n += 1
        m.spent(n * (321 * 2 + 12 * 8))
    c.close()
@each("8.4", "HTTP framing split at every byte", BOTH)
def _(g, path):
    mock().handler = lambda w, r: pieces(w, SSE_HEAD + b"".join(map(ch, CUT[path])) + END); m = Money(g); c = stream(g, path); same(got(c), expected(path, CUT[path])); c.close(); m.spent(321 * 2 + 12 * 8)
@each("8.5", "SSE variants", [("CRLF line ends", lambda e: e.replace(b"\n", b"\r\n")), ("no space after data:", lambda e: e.replace(b"data: ", b"data:")), ("comments between events", lambda e: b": ping\n\n" + e)])
def _(g, tr):
    for path in (P_CHAT, P_MSGS): mock().handler = feed([tr(e) for e in CUT[path]]); m = Money(g); c = stream(g, path); same(got(c), expected(path, CUT[path])); c.close(); m.spent(321 * 2 + 12 * 8)
@each("8.6", "everything in one packet", BOTH)
def _(g, path): mock().handler = lambda w, r: w.send(SSE_HEAD + ch(b"".join(CUT[path])) + END); m = Money(g); c = stream(g, path); same(got(c), expected(path, CUT[path])); c.close(); m.spent(321 * 2 + 12 * 8)
@each("8.7", "the usage-only chunk is", [("dropped by default", {}, False), ("dropped for include_usage false", {"stream_options": {"include_usage": False}}, False), ("kept when asked for", {"stream_options": {"include_usage": True}}, True)])
def _(g, k, inc): evs = events(P_CHAT, usage=(5, 6)); mock().handler = feed(evs); m = Money(g); c = stream(g, P_CHAT, **k); same(got(c), expected(P_CHAT, evs, inc)); c.close(); m.spent(58)
@t("8.8", "a usage field in chunks that have choices does not drop them")
def _(g):
    evs = [data(cchunk({"content": "a"}, usage=None)), data(cchunk({"content": "b"}, "stop", usage=usage_of(P_CHAT, 11, 3))), b"data: [DONE]\n\n"]; mock().handler = feed(evs); m = Money(g); c = stream(g, P_CHAT); same(got(c), expected(P_CHAT, evs)); c.close(); m.spent(46)
@t("8.9", "nested model fields and odd content are not rewritten")
def _(g):
    evs = [data(cchunk({"content": 'data: {"model":"gpt-4o-mini"}\\', "model": "gpt-4o-mini", "x": {"model": 1}})), data(b'{"choices":[{"index":0,"delta":{"content":"late"}}],"x":{"model":"gpt-4o-mini"},"model" : "gpt-4o-mini"}'), data(b'{"choices":[],"error_note":"no usage"}')] + events(P_CHAT)[1:]
    want = expected(P_CHAT, evs); want[2] = (None, {"choices": [], "error_note": "no usage"}); mock().handler = feed(evs); c = stream(g, P_CHAT); r = got(c); c.close()
    if len(r) > 2 and isinstance(r[2][1], dict) and r[2][1].get("model") == CHAT: r[2][1].pop("model")
    same(r, want)
@t("8.10", "one event of 1 MiB")
def _(g): evs = events(P_CHAT, ("q" * (1 << 20),)); mock().handler = feed(evs); c = stream(g, P_CHAT); same(got(c), expected(P_CHAT, evs)); c.close()
@each("8.11", "messages usage", [("cache tokens count as input", True, (40,)), ("the last of two message_delta counts", False, (5, 40)), ("both", True, (5, 40))])
def _(g, cache, outs):
    evs = events(P_MSGS); u = {"input_tokens": 10, **({"cache_creation_input_tokens": 200, "cache_read_input_tokens": 3000} if cache else {}), "output_tokens": 1}
    evs[0] = ev({"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "model": CLAUDE, "content": [], "usage": u}})
    evs[-2:-1] = [ev({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": None}, "usage": {"output_tokens": n}}) for n in outs]
    mock().handler = feed(evs); m = Money(g); c = stream(g, P_MSGS); same(got(c), expected(P_MSGS, evs)); c.close(); m.spent((3210 if cache else 10) * 2 + 40 * 8)
@each("8.12", "a stream without usage keeps the hold", BOTH)
def _(g, path): mock().handler = feed(events(path, usage=None)); m = Money(g); c = stream(g, path); got(c); c.close(); m.pending()
def broken(evs, how):
    def h(w, r):
        w.send(SSE_HEAD, *map(ch, evs))
        if how == "chunk": w.send(b"50\r\ndata: {\"id\"")
        time.sleep(.1); w.rst() if how == "rst" else w.close(); return False
    return h
@each("8.13", "an upstream that dies in the stream: visible to the client, hold kept", [(f"{n}, {w}", p, w) for n, p in BOTH for w in ("close", "rst", "chunk")])
def _(g, path, how):
    evs = events(path)[:3]; mock().handler = broken(evs, how); m = Money(g); c = stream(g, path); r = []
    try:
        while (e := c.event(5)) is not None: r.append(e)
        need(any(b"error" in e for e in r) and not any(b"[DONE]" in e or b"message_stop" in e for e in r), "the response ended as if it were complete")
    except Incomplete as e: need("closed" in str(e), f"the client was left waiting ({e})")
    c.close(); need(len(r) >= 3, f"only {len(r)} of 3 events arrived"); eq(len(mock().reqs), 1, "upstream requests"); m.pending()
@each("8.14", "client disconnect cancels the upstream stream, what arrived is charged, nothing stays held", BOTH)
def _(g, path):
    seen = []
    def h(w, r):
        w.send(SSE_HEAD)
        for e in events(path)[:3]: w.send(ch(e))
        seen.append(w.gone(6)); return False
    mock().handler = h; m = Money(g); c = stream(g, path); c.event(); c.event(); c.close(); end = now() + 7
    while not seen and now() < end: time.sleep(.02)
    need(seen and seen[0] is not None, "the upstream request was still open 6 s later"); end = now() + 3
    while (d := m.diff())[1] != 0 and now() < end: time.sleep(.05)
    # The whole reply costs ACT, and only a part of it came. Without reported usage the charge is an estimate.
    need(d[1] == 0 and 0 < d[0] < ACT, f"expected a charge for a part and nothing held, got (spent, held) = {d}"); return f"cancelled after {seen[0]:.2f}s, charged {d[0]}"
@t("8.15", "50 streams at once: no crossed replies, exact ledger", timeout=60)
def _(g):
    def h(w, r):
        k = marker(r); w.send(SSE_HEAD)
        for e in events(r.path, tuple(f"{k}:{i} " for i in range(20))): w.send(ch(e)); time.sleep(random.random() * .01)
        w.send(END)
    mock().handler = h; m = Money(g)
    def one(i):
        path, k = (P_CHAT, P_MSGS)[i % 2], mark(); c = stream(g, path, text=k); r = b"".join(c.events(10)); c.close(); eq(r.count(k.encode()), 20, "own events"); eq(r.count(b"mark-"), 20, "events of others")
    list(ThreadPoolExecutor(50).map(one, range(100))); m.spent(100 * ACT)
# ================================================================ 9 settlement of failures
def err(path, status, **k): return {"error": {"message": f"synthetic {status}", "type": "x"}, **k} if path == P_CHAT else {"type": "error", "error": {"type": "x", "message": f"synthetic {status}"}, **k}
# A hold is released if a connection was never made (9.4 and 9.5), or if
# the provider says in a complete error reply without usage that it is too busy (9.2). Any other status keeps it.
def busy(path, kind="overloaded_error", code=None): e = {"message": "server_is_overloaded", "type": kind, **({"code": code} if code else {})}; return {"error": e} if path == P_CHAT else {"type": "error", "error": e}
OVERLOADED = "server_is_overloaded" # OpenAI's documented code. Its message, other fields and other providers count for nothing.
USED = {P_CHAT: {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10}, P_MSGS: {"input_tokens": 5, "output_tokens": 5}}
def kept(g, path, stream, send, status, sends=1):
    """One call whose cost nobody can know: the client gets `status`, and the whole hold stays."""
    mock().handler = send; m = Money(g); r = g.call(path, body_for(path, stream=stream)); need(r.status in ((status,) if isinstance(status, int) else status), f"status {r.status}, expected {status}; body {r.body[:160]!r}")
    eq(len(mock().reqs), sends, "upstream requests"); m.pending(); return r
@each("9.1", "a refusal passes and keeps the hold", [(f"{s} on {n}{', stream' if st else ''}", p, s, st) for n, p in BOTH for s in (400, 401, 403, 404, 409, 413, 422) for st in (False, True)])
def _(g, path, status, st): r = kept(g, path, st, lambda w, r: w.send(reply(status, err(path, status))), status); need(b"synthetic" in r.body, f"body {r.body[:100]!r}")
@each("9.2", "a provider that is too busy: the status passes, the hold goes back at once", [(f"{w} on {n}{', stream' if st else ''}", p, s, b, st) for n, p in BOTH for w, s, b in (
    ("429", 429, "x"), ("529", 529, "x")) + ((("503 server_is_overloaded", 503, OVERLOADED),) if p == P_CHAT else ()) for st in (False, True)])
def _(g, path, status, what, st):
    mock().handler = lambda w, r: w.send(reply(status, busy(path, code=what if what == OVERLOADED else None))); m = Money(g)
    for n in (1, 2): r = g.call(path, body_for(path, stream=st)); eq(r.status, status, "status"); eq(len(mock().reqs), n, "upstream requests"); m.spent(0)
@each("9.14", "other failures keep the hold and the status", [(f"{w} on {n}{', stream' if st else ''}", p, s, b, st) for n, p in BOTH for w, s, b in (
    ("429 with an empty body", 429, None), ("429 page of a proxy", 429, b"<html>429 Too Many Requests</html>"), ("500", 500, "x"), ("500 server_is_overloaded", 500, OVERLOADED), ("502", 502, "x"), ("503 with other fields", 503, "x"), ("503 without a body", 503, None), ("503 page of a proxy", 503, b"<html>503 Service Unavailable</html>"),
    ("504 server_is_overloaded", 504, OVERLOADED)) + ((("503 server_is_overloaded, not from OpenAI", 503, OVERLOADED),) if p == P_MSGS else ()) for st in (False, True)])
def _(g, path, status, what, st): kept(g, path, st, lambda w, r: w.send(reply(status, b"" if what is None else what if isinstance(what, bytes) else busy(path, code=what if what == OVERLOADED else None))), status)
@each("9.15", "a busy answer that breaks off keeps the hold", [(f"{s} on {n}{', stream' if st else ''}", p, s, st) for n, p in BOTH for s in (429, 529) for st in (False, True)])
def _(g, path, status, st):
    def h(w, r): b = enc(busy(path)); w.send(b"HTTP/1.1 %d X\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n" % (status, len(b) + 9) + b); w.close(); return False
    kept(g, path, st, h, (status, 502))
@each("9.7", "an error that reports usage is neither charged nor released", [(f"{s} on {n}{', stream' if st else ''}", p, s, st) for n, p in BOTH for s in (400, 429, 500, 503, 529) for st in (False, True)])
def _(g, path, status, st): kept(g, path, st, lambda w, r: w.send(reply(status, {**busy(path, code=OVERLOADED), "usage": USED[path]})), status)
def silent(w, r, how):
    if how == "junk": w.send(b"\x00\x01 not HTTP\r\n\r\n")
    w.rst() if how == "rst" else w.close(); return False
@each("9.8", "a provider that took the request and gave no answer keeps the hold", [(f"{n}, {h}{', stream' if st else ''}", p, h, st) for n, p in BOTH for h in ("close", "rst", "junk") for st in (False, True)])
def _(g, path, how, st): kept(g, path, st, lambda w, r: silent(w, r, how), (500, 502, 503, 504))
TOOL_CALL = [{"index": 0, "id": "x", "type": "function", "function": {"name": "f", "arguments": "{}"}}]
@each("9.9", "a tool call that nobody asked for is 502", [("buffered with usage: charged", False, True), ("buffered without usage: hold kept", False, False), ("stream with usage: hold kept", True, True)])
def _(g, st, used):
    a = answer(P_CHAT, usage=(1000, 50) if used else None); a["choices"][0]["message"] = {"role": "assistant", "content": None, "tool_calls": TOOL_CALL}
    evs = [data(cchunk({"tool_calls": TOOL_CALL}))] + events(P_CHAT)[-3:]
    mock().handler = feed(evs) if st else lambda w, r: w.send(reply(200, a)); m = Money(g); r = g.call(P_CHAT, chat(stream=st)); need(r.status == 502, f"status {r.status}; body {r.body[:160]!r}")
    m.spent(ACT) if used and not st else m.pending()
@each("9.10", "a 200 whose usage proves nothing keeps the hold", [(f"{w} on {n}", p, w) for n, p in BOTH for w in ("no usage", "negative counter", "text counter")] + [("wrong total on chat", P_CHAT, "wrong total")])
def _(g, path, what):
    u = usage_of(path, 1000, {"negative counter": -5, "text counter": "50"}.get(what, 50) if what != "wrong total" else 50) if path == P_MSGS else {"prompt_tokens": 1000, "completion_tokens": {"negative counter": -5, "text counter": "50"}.get(what, 50), "total_tokens": 1050}
    if what == "wrong total": u["total_tokens"] = 1051
    kept(g, path, False, lambda w, r: w.send(reply(200, answer(path, usage=None if what == "no usage" else u))), (200, 502))
@each("9.11", "an upstream that dies after its usage report", [(f"{n}, {w}", p, w) for n, p in BOTH for w in ("close", "rst")])
def _(g, path, how):
    evs = events(path)[:-1]; mock().handler = broken(evs, how); m = Money(g); c = stream(g, path)
    try: c.events(5)
    except Incomplete: pass
    # The last message_delta of Messages is final. A Chat stream is final only with its own end.
    c.close(); m.pending() if path == P_CHAT else m.soon(ACT)
@each("9.12", "an error event inside a stream keeps the hold", [(f"{n}, {w}", p, k) for n, p in BOTH for w, k in (("before the usage", -3), ("after the usage", -1))])
def _(g, path, at):
    evs = events(path); e = {"error": {"message": "synthetic", "type": "x"}} if path == P_CHAT else {"type": "error", "error": {"type": "overloaded_error", "message": "synthetic"}}
    mock().handler = feed(evs[:at] + [data(e) if path == P_CHAT else ev(e)]); m = Money(g); c = stream(g, path)
    try: c.events(5)
    except Incomplete: pass
    c.close(); m.pending()
@each("9.13", "refused calls use up a budget, seen without the ledger", [(f"{s}{', stream' if st else ''}", s, st) for s in (400, 500, 503) for st in (False, True)], timeout=60)
def _(g, status, st):
    # Room for two holds and a half. Only the third call may be refused by the gateway itself.
    x = Gateway(LAB, {"demo": dict(daily=hold(g) * 5 // 2)}, f"spent{status}{int(st)}")
    try:
        mock().reset(); mock().handler = lambda w, r: w.send(reply(status, err(P_CHAT, status))); got = [x.call(P_CHAT, chat("store", stream=st)) for _ in range(3)]
        eq(len(mock().reqs), 2, "upstream requests for three calls in a budget for two"); need(got[2].status == 429 and b"budget" in got[2].body.lower(), f"the third call: {got[2].status} {got[2].body[:120]!r}")
    finally: x.stop()
@each("9.16", "busy answers never use up a budget, seen without the ledger", [("429", 429, False), ("529, stream", 529, True)], timeout=60)
def _(g, status, st):
    x = Gateway(LAB, {"demo": dict(daily=hold(g) * 3 // 2)}, f"free{status}{int(st)}") # Room for one hold and a half.
    try:
        mock().reset(); mock().handler = lambda w, r: w.send(reply(status, busy(P_CHAT))); got = [x.call(P_CHAT, chat("store", stream=st)).status for _ in range(5)]
        eq(got, [status] * 5, "statuses"); eq(len(mock().reqs), 5, "upstream requests")
    finally: x.stop()
def told(r):
    e = (r.json() if hasattr(r, "json") else json.loads(r.body))["error"]; return r.status, e.get("code"), len(vals(r.headers, "retry-after")), vals(r.headers, "x-should-retry"), e["message"]
def waits(r, what):
    s, code, n, retry, text = told(r); eq((s, code, n, retry), (429, "budget_busy", 1, []), f"{what}: status, code, retry-after headers, x-should-retry"); w = int(vals(r.headers, "retry-after")[0]); need(5 <= w <= 10, f"{what}: retry-after {w}"); need(text.startswith("Budget is in use by") and "Try again shortly." in text, f"{what}: {text!r}"); return text
def ends(r, what): s, code, n, retry, text = told(r); eq((s, code, n, retry), (429, "insufficient_quota", 0, ["false"]), f"{what}: status, code, retry-after headers, x-should-retry"); return text
class Slow:
    """One call that stays open until `free` is set, whatever the others do."""
    def __init__(self, g, q=None):
        self.free, self.out, first = threading.Event(), [], threading.Event()
        def h(w, r):
            if first.is_set(): return auto(w, r)
            first.set(); self.free.wait(20); return auto(w, r)
        mock().handler = h; self.th = threading.Thread(target=lambda: self.out.append(g.call(P_CHAT, q or chat("store"), timeout=30))); self.th.start(); need(first.wait(5), "the slow call never reached the upstream")
    def end(self): self.free.set(); self.th.join(20); ok(self.out[0])
@each("9.17", "a budget held by running requests says wait, then has room", [("own requests, day", dict(daily=3), "demo", True), ("own requests, month", dict(monthly=3, daily=3), "demo", True), ("the team's day", dict(team_daily=3), "other", False)], timeout=60)
def _(g, room, who, own):
    q = lambda st=False: chat("store", max_tokens=2000, stream=st); h = hold_of(g, P_CHAT, q()); room = {k: h * v // 2 for k, v in room.items()}; x = Gateway(LAB, {"demo": dict(team="t", **room), "other": dict(team="t", **{k: v for k, v in room.items() if k.startswith("team")})}, "inuse")
    try:
        mock().reset(); s = Slow(x, q()); texts = [waits(x.call(P_CHAT, q(st), who), f"stream {st}") for st in (False, True)]; eq(len(mock().reqs), 1, "upstream requests")
        eq([("own" in t) for t in texts], [own] * 2, "says that they are the client's own"); need(own or "demo" not in "".join(texts), "names another client"); s.end(); ok(x.call(P_CHAT, q(), who))
    finally: x.stop()
@each("9.18", "a request above a whole budget says so and never waits", [("nothing runs", False), ("while another runs", True)], timeout=60)
def _(g, running):
    h = hold(g); x = Gateway(LAB, {"demo": dict(daily=h * 3 // 2)}, "large")
    try:
        mock().reset(); s = Slow(x) if running else None; n = len(mock().reqs); text = ends(x.call(P_CHAT, chat("store", max_tokens=4000)), "too large"); need("max_tokens" in text and re.search(r"up to \S+", text) and str(h * 3 // 2).lstrip("0")[:3] in text, text); eq(len(mock().reqs), n, "upstream requests"); s and s.end()
    finally: x.stop()
@each("9.19", "a hold with an unknown cost is spent, not in use", [("500", 500, False), ("400, stream", 400, True)], timeout=60)
def _(g, status, st):
    x = Gateway(LAB, {"demo": dict(daily=hold(g) * 3 // 2)}, "lostcost")
    try:
        mock().reset(); mock().handler = lambda w, r: w.send(reply(status, err(P_CHAT, status))); x.call(P_CHAT, chat("store", stream=st)); mock().handler = None; ends(x.call(P_CHAT, chat("store")), "after a lost cost"); eq(len(mock().reqs), 1, "upstream requests")
    finally: x.stop()
@t("9.20", "the budget is spent, although another request of the team still runs", timeout=60)
def _(g):
    x = Gateway(LAB, {"demo": dict(team="t", team_daily=hold(g) * 2 + ACT), "other": dict(team="t", daily=hold(g) + ACT - 1, team_daily=hold(g) * 2 + ACT)}, "final")
    try: mock().reset(); ok(x.call(P_CHAT, chat("store"), "other")); s = Slow(x); ends(x.call(P_CHAT, chat("store"), "other"), "own day spent, team busy"); s.end()
    finally: x.stop()
@each("9.3", "client disconnect while waiting cancels the upstream, hold kept", BOTH)
def _(g, path):
    seen = []
    def h(w, r): seen.append(w.gone(6)); return False
    mock().handler = h; m = Money(g); c = g.client(); b = enc(body_for(path)); c.send(head(path, g.tokens["demo"], (), b), b); end = now() + 3
    while not mock().reqs and now() < end: time.sleep(.01)
    time.sleep(.1); c.close(); end = now() + 7
    while not seen and now() < end: time.sleep(.02)
    need(seen and seen[0] is not None, "the upstream request was still open 6 s later"); m.pending()
@t("9.4", "refused upstream connection: 5xx, settled 0", timeout=60)
def _(g):
    x = Gateway(LAB, {"demo": {}}, "noupstream", upstream=f"http://127.0.0.1:{free_port()}")
    try:
        m = Money(x)
        for path, st in ((P_CHAT, False), (P_CHAT, True), (P_MSGS, False)): r = x.call(path, body_for(path, stream=st)); need(r.status in (500, 502, 503, 504), f"status {r.status}")
        m.soon(0)
    finally: x.stop()
@t("9.5", "upstream that never accepts: 5xx in about 5 s, settled 0", timeout=60)
def _(g):
    s = socket.socket(); s.bind(("127.0.0.1", 0)); s.listen(0); fill = []
    for _ in range(4):
        q = socket.socket(); q.setblocking(False); q.connect_ex(s.getsockname()); fill.append(q)
    x = Gateway(LAB, {"demo": {}}, "blackhole", upstream=f"http://127.0.0.1:{s.getsockname()[1]}")
    try: m = Money(x); a = now(); r = x.call(P_CHAT, chat(), timeout=12); d = now() - a; need(r.status in (500, 502, 503, 504), f"status {r.status}"); need(d < 9, f"took {d:.1f}s"); m.soon(0); return f"{d:.1f}s"
    finally: x.stop(); s.close(); [q.close() for q in fill]
@t("9.6", "20 mixed outcomes at once add up", timeout=40)
def _(g):
    def h(w, r):
        time.sleep(.05)
        if b"kind-bad" in r.body: w.send(reply(400, err(P_CHAT, 400)))
        elif b"kind-500" in r.body: w.send(reply(500, err(P_CHAT, 500)))
        else: auto(w, r)
    mock().handler = h; q = lambda i: chat("store", user=("kind-bad", "kind-500", "fine", "fine")[i % 4])
    # An estimate can depend on the text, so measure one of each.
    def alone(i): m = Money(g); g.call(P_CHAT, q(i)); return m.pending()
    lost = 20 * (alone(0) + alone(1)); m = Money(g); rs = list(ThreadPoolExecutor(20).map(lambda i: g.call(P_CHAT, q(i)).status, range(80))); eq(dict(collections.Counter(rs)), {400: 20, 500: 20, 200: 40}, "statuses"); m.soon(40 * ACT, lost)

# ================================================================ 10 responses
@t("10.1", "every response has one fresh x-request-id")
def _(g):
    mock().handler = lambda w, r: w.send(reply(400 if b"bad" in r.body else 200, answer(P_CHAT), [("x-request-id", "upstream-id")])); ids = []
    for f in (lambda: g.call(P_CHAT, chat(), headers=[("x-request-id", "client-id")]), lambda: g.call(P_CHAT, chat()), lambda: g.call(P_CHAT, chat("bad")), lambda: raw_call(g, []), lambda: g.call(P_CHAT, b"{"), lambda: g.call(P_CHAT, chat(model="no")), lambda: g.call(P_MSGS, msgs(), "chatonly")):
        r = f(); v = vals(r.headers, "x-request-id"); need(len(v) == 1 and len(v[0]) >= 8 and v[0] not in ("client-id", "upstream-id"), f"x-request-id {v} on status {r.status}"); ids += v
    mock().reset(); c = stream(g, P_CHAT); v = vals(c.r.headers, "x-request-id"); need(len(v) == 1, f"stream: {v}"); c.close(); ids += v; eq(len(set(ids)), len(ids), "distinct IDs")
@t("10.2", "a framing error also carries x-request-id")
def _(g): c = g.client(4); c.send(H(g, "content-length: 5", "content-length: 6") + J); r = c.read(3); c.close(); eq(len(vals(r.headers, "x-request-id")), 1, "x-request-id headers")
@each("10.3", "a 1 MiB upstream error body is cut to 64 KiB", [("500", 500, False), ("400", 400, False), ("400, chunked", 400, True)])
def _(g, status, cut):
    big = enc(err(P_CHAT, status, pad="p" * (1 << 20))); mock().handler = lambda w, r: w.send(reply(status, b"", [("transfer-encoding", "chunked")], cl=False), chunked(big)) if cut else w.send(reply(status, big))
    r = ok(g.call(P_CHAT, chat()), status); need(len(r.body) <= 65536, f"{len(r.body)} bytes"); mock().reset(); sane(g)
@t("10.4", "a redirect is not followed")
def _(g): mock().handler = lambda w, r: w.send(reply(302, b"{}", [("location", f"http://127.0.0.1:{mock().port}/elsewhere")])); g.call(P_CHAT, chat()); eq(len(mock().reqs), 1, "upstream requests")

# ================================================================ 11 connections
@t("11.1", "200 requests on one connection")
def _(g):
    c = g.client(); m = Money(g)
    for i in range(200): k = mark(); path = (P_CHAT, P_MSGS)[i % 2]; r = ok(g.call(path, body_for(path, k), conn=c)); need(k.encode() in r.body, "wrong reply")
    c.close(); m.spent(200 * ACT)
@t("11.2", "pipelined requests are answered in order")
def _(g):
    mock().handler = lambda w, r: auto(w, r, delay=random.random() * .05); ks = [mark() for _ in range(8)]; c = g.client(); m = Money(g); raw = b""
    for i, k in enumerate(ks): b = enc(chat(k, stream=i % 3 == 1)); raw += head(P_CHAT, g.tokens["demo"], (), b) + b
    c.send(raw)
    for k in ks: need(k.encode() in ok(c.read()).body, "out of order or crossed")
    c.close(); m.spent(8 * ACT)
@t("11.3", "a connection stays usable after 401, 404, 429-free errors and streams")
def _(g):
    c = g.client()
    for path, q, want in ((P_CHAT, chat(model="no"), 404), (P_CHAT, chat(), 200), (P_CHAT, b"{", 400), (P_CHAT, chat(stream=True), 200), (P_MSGS, msgs(stream=True), 200), (P_MSGS, msgs(), 200)):
        try: ok(g.call(path, q, conn=c), want)
        except (Incomplete, OSError) as e: raise Fail(f"connection lost before {want}: {e}")
    c.close()
@t("11.4", "Connection: close is honoured")
def _(g):
    for k in ({}, {"stream": True}): c = g.client(); ok(g.call(P_CHAT, chat(**k), headers=[("connection", "close")], conn=c)); closes(c); c.close()
@t("11.5", "1,000 idle connections: requests still work, idle ones too", timeout=90)
def _(g):
    cs = [g.client() for _ in range(1000)]
    try:
        for c in cs[:200]: c.send(b"POST /v1/chat/completions HTTP/1.1\r\nhost:")
        a = now(); m = Money(g); [ok(g.call(P_CHAT, chat())) for _ in range(20)]; d = now() - a; need(d < 3, f"20 requests took {d:.1f}s")
        for c in random.sample(cs[200:], 50): ok(g.call(P_CHAT, chat(), conn=c))
        m.spent(70 * ACT); return f"20 requests in {d * 1000:.0f} ms"
    finally: [c.close() for c in cs]
@t("11.6", "200 concurrent buffered requests: no crossed replies, exact ledger", timeout=60)
def _(g):
    mock().handler = lambda w, r: auto(w, r, delay=.05); m = Money(g)
    def one(i): k = mark(); r = ok(g.call(P_CHAT, chat(k), timeout=20)); need(k.encode() in r.body, "crossed reply")
    list(ThreadPoolExecutor(200).map(one, range(600))); m.spent(600 * ACT)
@t("11.7", "a client that does not read stops the upstream (bounded buffering)", timeout=60)
def _(g):
    sent = [0]
    def h(w, r):
        w.s.settimeout(3); e = ch(data(cchunk({"content": "f" * 60000}))); w.send(SSE_HEAD)
        try:
            for _ in range(3000): w.s.sendall(e); sent[0] += len(e)
        except OSError: return False
    mock().handler = h; c = stream(g, P_CHAT); last = -1
    while sent[0] != last: last = sent[0]; time.sleep(1)
    c.close(); mib = sent[0] / 2**20; need(mib < 64, f"{mib:.0f} MiB were buffered for a stalled client"); return f"{mib:.1f} MiB in flight"
@t("11.8", "an upstream silent for 12 s is not cut off", slow=True, timeout=40)
def _(g): mock().handler = lambda w, r: auto(w, r, delay=12); ok(g.call(P_CHAT, chat(), timeout=20))

# ================================================================ 12 shutdown
def own(name): return Gateway(LAB, {"demo": {}}, name)
def exits(x, timeout, a):
    try: code = x.p.wait(timeout)
    except Exception: raise Fail(f"still running after {timeout} s: {x.tail(200)}")
    eq(code, 0, "exit code"); return f"exit {now() - a:.1f}s after SIGTERM or the last answer"
@t("12.1", "SIGTERM: open stream and waiting request finish, no new work, ledger settled, exit 0", timeout=60)
def _(g):
    x = own("drain")
    try:
        go = threading.Event(); m = Money(x)
        def h(w, r):
            if r.json().get("stream"):
                e = events(r.path); w.send(SSE_HEAD, ch(e[0]), ch(e[1])); go.wait(15); [w.send(ch(b)) for b in e[2:]]; w.send(END)
            else: go.wait(15); auto(w, r)
        mock().handler = h; idle = x.client(); ok(ready(idle)); s = stream(x, P_CHAT); s.event(); b = enc(msgs()); q = x.client(15); q.send(head(P_MSGS, x.tokens["demo"], (), b), b); end = now() + 3
        while len(mock().reqs) < 2 and now() < end: time.sleep(.01)
        x.p.send_signal(signal.SIGTERM); time.sleep(1); need(x.alive(), "exited with requests in flight"); n = len(mock().reqs)
        try: c = x.client(2); b2 = enc(chat()); c.send(head(P_CHAT, x.tokens["demo"], (), b2), b2); r = c.read(2); need(r.status >= 500, f"a new connection got {r.status} while draining")
        except (OSError, Incomplete): pass
        eq(len(mock().reqs), n, "upstream requests after SIGTERM"); go.set(); a = now(); same(got(s), expected(P_CHAT, events(P_CHAT))[1:]); ok(q.read(5)); out = exits(x, 10, a); m.spent(2 * ACT); return out
    finally: x.stop()
def ready(c): c.send(head("/health/readiness", method="GET")); return c.read(3)
@t("12.2", "SIGTERM with only idle connections: exit 0 soon", timeout=60)
def _(g):
    x = own("idle")
    try: cs = [x.client() for _ in range(20)]; [ok(x.call(P_CHAT, chat(), conn=c)) for c in cs[:5]]; m = Money(x); m.spent(0); a = now(); x.p.send_signal(signal.SIGTERM); return exits(x, 8, a)
    finally: x.stop()
@t("12.3", "SIGTERM with a stream that never ends: exit within 30 s, hold kept", slow=True, timeout=80)
def _(g):
    x = own("stuck")
    try:
        def h(w, r): w.send(SSE_HEAD, *map(ch, events(P_CHAT)[:2])); w.gone(60); return False
        mock().handler = h; m = Money(x); c = stream(x, P_CHAT); c.event(); a = now(); x.p.send_signal(signal.SIGTERM); x.p.wait(30); d = now() - a; need(d > 5, f"cut after {d:.1f}s"); m.pending(0); return f"{d:.1f}s"
    finally: x.stop()

# ================================================================ 13 whole-run checks
@t("13.1", "no credential ever reached the upstream or the gateway's output", main=False)
def _(g):
    toks = [t_.encode() for x in GATES for t_ in x.tokens.values()]
    for raw, body in mock().everything: need(not any(k in raw or k in body for k in toks), f"client credential upstream: {raw[:200]!r}")
    for x in GATES: b = x.log.read_bytes(); need(not any(k in b for k in toks), f"client credential in the output of {x.name}"); need(PROVIDER_KEY.encode() not in b, f"provider key in the output of {x.name}")
@t("13.2", "request IDs never repeat", main=False)
def _(g): v = [i for ids, _ in REQUEST_IDS for i in ids]; need(v, "no response had an x-request-id"); eq(len(set(v)), len(v), "distinct IDs"); return f"{len(v)} IDs in {len(REQUEST_IDS)} responses"
@t("13.3", "the main gateway survived the whole run", main=False)
def _(g): need(not CRASHES, f"it died {len(CRASHES)} times: {CRASHES[:5]}")

GATES, CRASHES = [], []
_init = Gateway.__init__
def init(self, *a, **k): GATES.append(self); self.tokens = {}; _init(self, *a, **k)
Gateway.__init__ = init
MAIN = {}
def main_gateway():
    g = MAIN.get("g")
    if g and g.alive(): return g
    MAIN["g"] = g = Gateway(LAB, {"demo": {}, "expired": dict(expires_at=int(time.time()) - 60), "future": dict(expires_at=int(time.time()) + 86400), "soon": dict(expires_at=int(time.time()) + 4), "chatonly": dict(operations=[P_CHAT], models=[CHAT])}); return g

def reason(num):
    for k, why in DIFFERENCES.items():
        if num == k or num.startswith(k) and not num[len(k):len(k) + 1].isdigit() and num[len(k):len(k) + 1] != ".": return why
# Where this gateway differs from a rule on purpose, by the first characters of the item. Anything else fails.
DIFFERENCES = {
    "3.7": "a missing or non-string model is 400 'Expected a model'", "3.8": "it translates between the Chat and Messages formats",
    "4.1": "its own token estimate, and an output limit is mandatory", "6.1": "adds user-agent, accept-encoding and connection, and forwards anthropic-beta",
    "6.4y": "unknown Chat fields are refused with 400", "7.1y": "the alias is restored in Messages replies too", "8.2y": "holds the first Chat event until the second to detect early errors",
    "8.8": "usage in a chunk that also has choices keeps the hold", "9.3": "a buffered upstream call is finished after the client left",
}

def execute(x):
    box = {}
    def body():
        try: g = main_gateway() if x["main"] else None; box["note"] = x["f"](g)
        except AssertionError as e: box["fail"] = str(e) or traceback.format_exc()[-300:]
        except Incomplete as e: box["fail"] = f"response incomplete: {e}"
        except Exception as e: box["fail"] = f"{type(e).__name__}: {e}"; box["trace"] = traceback.format_exc()
    LAB.mock.reset(); th = threading.Thread(target=body, daemon=True); a = now(); th.start(); th.join(x["timeout"]); restart = False
    if th.is_alive(): box = {"fail": f"timed out after {x['timeout']} s"}; restart = True
    LAB.store.heal(); LAB.mock.reset(); g = MAIN.get("g")
    if g and g.p and not g.alive():
        CRASHES.append(x["num"]); box["fail"] = f"THE GATEWAY DIED (exit {g.p.returncode}). {box.get('fail', '')} log: {g.tail(300)}"
        g.stop()
    elif restart and g: g.stop(); LAB.mock.drop_all()
    return {"num": x["num"], "title": x["title"], "result": "FAIL" if "fail" in box else "PASS", "detail": box.get("fail") or box.get("note") or "", "trace": box.get("trace"), "seconds": round(now() - a, 2)}

def main():
    global LAB
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter); a = p.add_argument
    a("--cmd", help='command, "{config}" is replaced by the path of CONFIG.json'); a("--only", default=""); a("--skip", default=""); a("--json"); a("--slow", action="store_true"); a("--list", action="store_true"); a("-v", action="store_true"); a("--start-timeout", type=float, default=30); a("--fail-fast", action="store_true")
    o = p.parse_args(); pick = lambda spec, num: any(num == s or num.startswith(s) and not (num[len(s)].isdigit()) for s in spec.split(",") if s)
    tests = [x for x in TESTS if (not o.only or pick(o.only, x["num"])) and not (o.skip and pick(o.skip, x["num"])) and (o.slow or not x["slow"] or o.only)]
    if o.list: [print(f"{x['num']:7} {x['title']}{'  (--slow)' if x['slow'] else ''}") for x in tests]; print(len(tests), "items"); return
    if not o.cmd: p.error("--cmd is required")
    resource.setrlimit(resource.RLIMIT_NOFILE, (min(65535, resource.getrlimit(resource.RLIMIT_NOFILE)[1]),) * 2)
    LAB = Lab(o.cmd, start_timeout=o.start_timeout); rows = []; began = time.time()
    try:
        try: main_gateway()
        except Exception as e: print(f"CANNOT START: {e}"); sys.exit(2)
        for x in tests:
            r = execute(x)
            if r["result"] == "FAIL" and (why := reason(x["num"])) and "THE GATEWAY DIED" not in r["detail"]: r.update(result="DIFFERS", reason=why)
            rows.append(r); print(f"{r['result']:5} {r['num']:7} {r['title']}" + (f"  [{r['detail'][:500 if o.v or r['result'] == 'FAIL' else 200]}]" if r["detail"] else "") + (f"  ({r['reason']})" if "reason" in r else ""), flush=True)
            if o.v and r["trace"]: print(r["trace"])
            if o.fail_fast and r["result"] == "FAIL": break
    finally: LAB.close()
    c = collections.Counter(r["result"] for r in rows); s = {"items": len(rows), "pass": c["PASS"], "fail": c["FAIL"], "differs": c["DIFFERS"], "seconds": round(time.time() - began, 1), "failed": [r["num"] for r in rows if r["result"] == "FAIL"], "crashes": CRASHES}
    # A listed difference that never shows is either out of date or the very fault it describes.
    s["differences_not_seen"] = [k for k in DIFFERENCES if any(reason(r["num"]) == DIFFERENCES[k] for r in rows) and not any(r["result"] == "DIFFERS" and reason(r["num"]) == DIFFERENCES[k] for r in rows)]
    print(json.dumps(s))
    if o.json: Path(o.json).write_text(json.dumps({"cmd": o.cmd, "summary": s, "items": rows}, indent=1))
    sys.exit(1 if c["FAIL"] else 0)
if __name__ == "__main__": main()
