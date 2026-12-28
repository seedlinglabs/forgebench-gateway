"""What an operator meets around serving: wrong configurations, signals, stop times, start time and memory.

    ./run.sh ops.py check|signals|size
"""
import sqlite3, shutil
from lab import *

part = sys.argv[1]; provider = Provider()
chat = lambda text="hi", **k: {"model": "chat", "messages": [{"role": "user", "content": text}], "max_tokens": 64, **k}


def broken():
    """Each case spoils one thing of a working installation. `sure` marks those where Python finds it too."""
    good = Site("good", provider.ca); other = Site("other", provider.ca); r = good.root; files = {f.name: f.read_bytes() for f in r.iterdir() if f.is_file()}
    def policy(**k):
        def change(env): p = json.loads(files["policy.json"]); [p.pop(a, None) if v is None else p.__setitem__(a, v) for a, v in k.items()]; good.policy.write_text(json.dumps(p))
        return change
    env = lambda **k: lambda e: e.update({a: v for a, v in k.items() if v is not None}) or [e.pop(a) for a, v in k.items() if v is None]
    external = lambda **k: lambda e: (policy(key_source="external", key_db=None, stored_responses=None, managed_batches=None)(e), e.update(k))
    used = Gateway("python", good); code, _, body = used.call("POST", RESP, good.keys["reports"], {"model": "answers", "input": "hi", "max_output_tokens": 64, "store": True}); assert code == 200, body; used.stop()
    files = {f.name: f.read_bytes() for f in r.iterdir() if f.is_file()}; key = base64.urlsafe_b64encode(b"z" * 32).decode()
    return good, files, [
        ("nothing wrong", lambda e: None, 0), ("no provider key", env(OPENAI_API_KEY=None), 1), ("models aren't JSON", env(FORGEBENCH_GATEWAY_MODELS="{chat"), 1), ("unknown provider", env(FORGEBENCH_GATEWAY_MODELS='{"chat":"nope/x"}'), 1),
        ("policy file missing", lambda e: good.policy.unlink(), 1), ("policy isn't JSON", lambda e: good.policy.write_text("{"), 1), ("unknown policy field", policy(client_bugdets={}), 1), ("a price is missing", policy(model_prices={"openai": {}}), 1), ("team without a budget entry", policy(client_teams={"reports": "nobody"}), 1),
        ("token and policy together", env(FORGEBENCH_GATEWAY_TOKEN="x" * 40), 1), ("metrics token is a provider key", env(FORGEBENCH_GATEWAY_METRICS_TOKEN="sk-synthetic-openai"), 1), ("timeout isn't a number", env(FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S="soon"), 1),
        ("key database missing", lambda e: (r / "keys.db").unlink(), 1), ("key database is damaged", lambda e: (r / "keys.db").write_bytes(b"not a database, but long enough to look at" * 20), 1), ("key database is readable for all", lambda e: (r / "keys.db").chmod(0o644), 1),
        ("ledger of another installation", lambda e: (r / "spend.db").write_bytes((other.root / "spend.db").read_bytes()), 1), ("saved minute limits differ", policy(client_limits={"reports": {"rpm": 7}, "small": {"rpm": 7}}), 1), ("replay database is damaged", lambda e: (r / "replay.db").write_bytes(b"x" * 9000), 1),
        ("stored responses: no key", env(FORGEBENCH_STORED_RESPONSES_KEY=None), 1), ("stored responses: malformed key", env(FORGEBENCH_STORED_RESPONSES_KEY="abc"), 1), ("stored responses: another key", env(FORGEBENCH_STORED_RESPONSES_KEY=key), 1), ("batches: another key", env(FORGEBENCH_BATCH_STORAGE_KEY=key), 1), ("batches: the keys are swapped", env(FORGEBENCH_BATCH_STORAGE_KEY=STORED, FORGEBENCH_STORED_RESPONSES_KEY=STORAGE), 1),
        ("CA file missing", env(SSL_CERT_FILE="/nowhere.pem"), 1), ("CA file is empty", env(SSL_CERT_FILE="/dev/null"), 1), ("proxy isn't an address", env(HTTPS_PROXY="ftp://x"), 1), ("tokenizer files missing", env(FORGEBENCH_GATEWAY_TOKENIZER_DIR="/tmp"), 1), ("shared batch key", env(FORGEBENCH_BATCH_API_KEY="sk-synthetic-batch"), None),
        ("external keys without a feed", external(), 1), ("external keys with a grant feed", external(FORGEBENCH_GATEWAY_GRANT_FEED="unix:%s/feed.sock" % r), 0), ("grant feed: certificate missing", external(FORGEBENCH_GATEWAY_GRANT_FEED="127.0.0.1:7443", FORGEBENCH_GATEWAY_GRANT_FEED_TOKEN="t" * 40, FORGEBENCH_GATEWAY_GRANT_FEED_TLS_CERT="/nowhere", FORGEBENCH_GATEWAY_GRANT_FEED_TLS_KEY="/nowhere"), 1),
        ("one shared token", env(FORGEBENCH_GATEWAY_POLICY=None, FORGEBENCH_GATEWAY_TOKEN="synthetic-gateway-token-0123456789"), 0), ("one shared token and a shared batch key", env(FORGEBENCH_GATEWAY_POLICY=None, FORGEBENCH_GATEWAY_TOKEN="synthetic-gateway-token-0123456789", FORGEBENCH_BATCH_API_KEY="sk-synthetic-batch"), 0),
    ]


if part == "check":
    good, files, cases = broken(); r = good.root
    for name, spoil, want in cases:
        found = {}
        for side in ("check", "serve", "python"):
            for f in r.iterdir(): f.is_file() and f.unlink()
            for f, data in files.items(): (r / f).write_bytes(data); (r / f).chmod(0o600)
            env = {**base_env(), **good.env}; spoil(env); before = {f.name: f.read_bytes() for f in r.iterdir() if f.is_file()}
            args = {"check": [*NATIVE, "check"], "serve": [*NATIVE, "serve", "--port", str(port())], "python": [*PY, "forgebench_gateway.standalone", "--check"]}[side]
            try: p = subprocess.run(args, env=env, capture_output=True, text=True, timeout=20 if side == "python" else 4); found[side] = p.returncode, (p.stderr + p.stdout).strip()
            except subprocess.TimeoutExpired as e: found[side] = "serves", ((e.stderr or b"") + (e.stdout or b"")).decode().strip()
            if side == "check": changed = [f for f, d in before.items() if not (r / f).exists() or (r / f).read_bytes() != d]
            leaked = [k for k, v in {**good.env, "z": base64.urlsafe_b64encode(b"z" * 32).decode()}.items() if ("KEY" in k or k == "z") and v in found[side][1]]; leaked and check(f"{name}: {side} prints no secret", False, leaked)
        ok = want is None or ((found["check"][0] == 0) == (want == 0) and (found["serve"][0] == "serves") == (want == 0) and not changed)
        check(name, ok, "changed " + str(changed) if changed else ""); [print(f"      {side:6} {code}: {' | '.join(x for x in text.splitlines()[:3])[:230]}") for side, (code, text) in found.items()]
    for line, want in (("serve --check --port 1", 0), ("serve --check --tls-cert /nowhere", 1), ("serve --check --max-body-bytes 100 --max-client-body-memory 5", 1), ("serve --sk-secret", 2), ("lab x.json", 2), ("/tmp/x.json", 2), ("--version", 0), ("health --address 127.0.0.1:1", 1)):
        for f, data in files.items(): (r / f).write_bytes(data); (r / f).chmod(0o600)
        p = subprocess.run([*NATIVE, *line.split()], env={**base_env(), **good.env}, capture_output=True, text=True); check(f"{line}: exit {want}", p.returncode == want and "sk-secret" not in p.stderr, p.returncode, (p.stderr + p.stdout).strip().splitlines()[:1])

    # What isn't supported says so, and sends nothing.
    for f, data in files.items(): (r / f).write_bytes(data); (r / f).chmod(0o600)
    token = "synthetic-gateway-token-0123456789"; alone = Site("alone", provider.ca); alone.env = {k: v for k, v in alone.env.items() if "POLICY" not in k and "STOR" not in k and "POLL" not in k} | {"FORGEBENCH_GATEWAY_TOKEN": token, "FORGEBENCH_BATCH_API_KEY": "sk-synthetic-batch", "GEMINI_API_KEY": "synthetic-gemini", "FORGEBENCH_GATEWAY_MODELS": '{"chat":"openai/gpt-4o-mini","gem":"gemini/gemini-2.5-flash"}'}
    g = Gateway("native", alone); sent = len(provider.calls)
    for method, path, body in (("POST", "/v1beta/interactions", {"model": "gem", "input": "hi"}), ("GET", "/v1/files", None), ("GET", "/v1/batches", None)): got = g.call(method, path, token, body); check(f"not supported: {method} {path} is 503", got[0] == 503 and len(provider.calls) == sent, got[2][:160])
    check("the log says so", "not served by this build" in g.text(), g.text().splitlines()); g.stop()

if part == "signals":
    valkey = Valkey(); import redis; from concurrent.futures import ThreadPoolExecutor as Pool
    def held(site):
        """Units that are still reserved for the client `reports`, as Python's report shows them."""
        code = "import asyncio,sys,datetime as d\nfrom forgebench_gateway.gateway_core.valkey_policy import primary\nfrom forgebench_gateway.gateway_core.valkey_report import read_calendar_report as r\nasync def f():\n async with primary() as c: print(repr(await r(c, sys.argv[1], d.datetime.now(d.UTC).date(), daily=('client:reports',), monthly=('client:reports',))))\nasyncio.run(f())"
        text = subprocess.run([sys.executable, "-c", code, site.ns], env={**base_env(), **site.env}, capture_output=True, text=True, check=True).stdout; return max(int(n) for n in re.findall(r"(?:held|pending)\W+(\d+)", text))
    def world(name): valkey_flush(); return Site(name, provider.ca, valkey.url)
    def valkey_flush():
        with redis.Redis(port=valkey.port) as c: c.flushall()
    def quiet(g, site):
        try: g.call("POST", CHAT, site.keys["reports"], chat())
        except (OSError, http.client.HTTPException): pass
    def attempt(name, language, delay, act, args=(), n=20):
        site = world(name); g = Gateway(language, site, args); provider.delay = delay; pool = Pool(n)
        def one(i):
            try: return g.call("POST", CHAT, site.keys["reports"], chat(str(i)), timeout=60)[0]
            except (OSError, http.client.HTTPException) as e: return type(e).__name__
        jobs = [pool.submit(one, i) for i in range(n)]; time.sleep(1); result = act(g); out = [j.result() for j in jobs]; provider.delay = 0
        if g.p.poll() is None and result is None: result = "still serves", g.call("GET", "/health/readiness")[0]; g.stop()
        time.sleep(.2); counts = {x: out.count(x) for x in set(out)}; left = held(site); return result, counts, left, g.text()
    for language in ("python", "native"):
        result, counts, left, log = attempt(f"hup-{language}", language, 3, lambda g: g.p.send_signal(signal.SIGHUP)); print(f"      {language}: SIGHUP with 20 open requests: {result}, answers {counts}, units still held {left}")
        if language == "native": check("SIGHUP stops nothing and leaves no hold", counts == {200: 20} and not left, [l for l in log.splitlines() if "SIGHUP" in l])
        result, counts, left, log = attempt(f"term-{language}", language, 5, lambda g: g.stop()); check(f"{language}: SIGTERM lets 20 open requests of 5 s finish", result[0] == 0 and counts == {200: 20} and not left, result, counts, left)
        result, counts, left, log = attempt(f"long-{language}", language, 60, lambda g: g.stop()); check(f"{language}: SIGTERM with requests of 60 s ends within 30 s", result[0] != "stuck" and result[1] < 30, result, counts, "units still held", left); print("      " + "\n      ".join(log.splitlines()[-5:]))
        def frozen(g): valkey.p.send_signal(signal.SIGSTOP); out = g.stop(); valkey.p.send_signal(signal.SIGCONT); return out
        result, counts, left, log = attempt(f"frozen-{language}", language, 4, frozen); check(f"{language}: SIGTERM while Valkey hangs ends within 30 s", result[0] != "stuck" and result[1] < 30, result, counts, "units still held", left); print("      " + "\n      ".join(log.splitlines()[-3:])[:600])
        result, counts, left, log = attempt(f"worst-{language}", language, 60, frozen); check(f"{language}: SIGTERM with requests of 60 s while Valkey hangs ends within 30 s", result[0] != "stuck" and result[1] < 30, result, counts, "units still held", left)
    site = world("twice"); g = Gateway("native", site); check("health says ready", subprocess.run([*NATIVE, "health", "--address", f"127.0.0.1:{g.port}"]).returncode == 0); provider.delay = 30; import threading as th; t = th.Thread(target=quiet, args=(g, site)); t.daemon = True; t.start(); time.sleep(.5)
    g.p.send_signal(signal.SIGTERM); time.sleep(.5); check("health says no while it stops", subprocess.run([*NATIVE, "health", "--address", f"127.0.0.1:{g.port}"], capture_output=True).returncode == 1); code = g.stop(); check("a second SIGTERM skips the waiting", code[1] < 9, code)

if part == "size":
    import statistics as st
    site = Site("size", provider.ca); valkey = None
    for language, workers in (("python", 1), ("python", 4), ("native", 1), ("native", 4)):
        starts, idle, after = [], [], []
        for _ in range(5):
            g = Gateway(language, site, ["--workers", str(workers)]); starts.append(g.ready * 1000); time.sleep(1); idle.append(g.memory())
            for i in range(200): g.call("POST", CHAT, site.keys["reports"], chat("x" * 2000))
            after.append(g.memory()); g.stop()
        print(f"      {language} --workers {workers}: ready after {st.median(starts):.0f} ms ({min(starts):.0f} to {max(starts):.0f}), idle {st.median(idle):.1f} MiB, after 200 requests {st.median(after):.1f} MiB (PSS, median of 5)", flush=True)
finish()
