"""CPU of one event loop that only sends provider requests: micro.py SIZE REQUESTS CONCURRENCY [KEY=VALUE ...]

Isolates the transport. Options: tls, loop (uvloop, asyncio), http (aiohttp, httpx, httpx2), stream, cold, gap, rounds, patch, arms.
"""
import asyncio, json, os, subprocess, sys, tempfile, time

size, count, conc = map(int, sys.argv[1:4])
opt = {"tls": "1.3", "loop": "uvloop", "http": "aiohttp", "stream": "1", "cold": "0", "gap": "5"} | dict(a.split("=", 1) for a in sys.argv[4:])
tls = "" if opt["tls"] == "off" else opt["tls"]
certs = tempfile.mkdtemp()
subprocess.run(["duel", "certs", "-certs", certs], check=True)
os.environ["SSL_CERT_FILE"] = certs + "/ca.pem"
mock = subprocess.Popen(["taskset", "-c", "4,8", "duel", "mock", "-addr", "127.0.0.1:8443", "-delay", "20ms", "-gap", opt["gap"] + "ms", "-tls", tls, "-certs", certs, "-h2=true"], env={**os.environ, "GOGC": "2000"})
time.sleep(.5)
os.sched_setaffinity(0, {3})
import httpx
from forgebench_gateway.providers import transport
PATCH = {}
if opt.get("patch"):
    exec(open(opt["patch"]).read(), PATCH)
base = ("https" if tls else "http") + "://provider.test:8443"
body = json.dumps({"model": "m", "stream": opt["stream"] == "1", "messages": [{"role": "user", "content": "x" * size}]}).encode()
headers = [("host", "provider.test:8443"), ("authorization", "Bearer synthetic-provider"), ("content-type", "application/json"), ("content-length", str(len(body)))]


arms = {}


def make(name):
    """A transport for one arm. A patch file defines arm(name) -> (ssl context, switch(on))."""
    context, switch = httpx.create_ssl_context(), lambda: None
    if name:
        context, switch = PATCH["arm"](name, context)
    limits = httpx.Limits(max_connections=1000, max_keepalive_connections=0 if opt["cold"] == "1" else 1000, keepalive_expiry=120)
    if opt["http"] == "aiohttp":
        from forgebench_gateway.providers.aiohttp_transport import AiohttpTransport
        t = AiohttpTransport(verify=context, limits=limits)
        if opt["cold"] == "1":
            t._kept = asyncio.Semaphore(0)
    else:
        t = httpx.AsyncHTTPTransport(verify=context, limits=limits, http2=opt["http"] == "httpx2", trust_env=False)
    return t, switch


async def main():
    """Alternate the arms in short rounds, because other work on the machine changes CPU time per request."""
    ext = {"timeout": dict(pool=5, connect=5, read=30, write=30)}

    async def one(t, lat):
        r = httpx.Request("POST", base + "/v1/chat/completions", headers=headers, content=body, extensions=dict(ext))
        at = time.perf_counter()
        resp = await t.handle_async_request(r)
        assert resp.status_code == 200, resp.status_code
        n = 0
        async for data in resp.stream:
            if not n:
                lat.append(time.perf_counter() - at)
            n += len(data)
        await resp.stream.aclose()

    async def run(t, n, lat):
        left = iter(range(n))

        async def worker():
            for _ in left:
                await one(t, lat)
        await asyncio.gather(*(worker() for _ in range(conc)))
    names = ["", *filter(None, opt.get("arms", "").split(","))]
    for name in names:
        arms[name] = (*make(name), [], [])
        arms[name][1]()
        await run(arms[name][0], conc * 2, [])
    for i in range(int(opt.get("rounds", 15))):
        for name in names if i % 2 else names[::-1]:
            t, switch, cpu, lat = arms[name]
            switch()
            a = time.process_time()
            await run(t, count, lat)
            cpu.append((time.process_time() - a) / count * 1000)
    for name, (t, _, cpu, lat) in arms.items():
        cpu.sort()
        lat.sort()
        print(f"{' '.join(sys.argv[1:4] + [a for a in sys.argv[4:] if a[:5] not in ('patch', 'arms=')]):45} {name or 'base':12} cpu min {cpu[0]:.3f} q1 {cpu[len(cpu) // 4]:.3f} median {cpu[len(cpu) // 2]:.3f} ms, first p50 {lat[len(lat) // 2] * 1000 - 20:.2f} p10 {lat[len(lat) // 10] * 1000 - 20:.2f} ms", flush=True)
        await t.aclose()

if opt["loop"] == "uvloop":
    import uvloop
    uvloop.run(main())
else:
    asyncio.run(main())
mock.terminate()
