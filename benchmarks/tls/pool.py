"""Connection reuse at the transport, with real round trip time. pool.py SCENARIO [KEY=VALUE ...]

expiry: a burst, then steady traffic, to an edge that closes idle connections. Counts failed requests and handshakes.
upload: time to first byte for a warm, idle or cold connection.
Options: rtt (ms), idle (edge timeout, s), order (fifo, lifo), rate, secs, burst, kept, size.
"""
import asyncio, collections, json, os, subprocess, sys, tempfile, time, urllib.request

opt = {"rtt": "20", "idle": "1", "order": "", "rate": "80", "secs": "20", "burst": "100", "kept": "500", "size": "1000", "resp": "20"} | dict(a.split("=", 1) for a in sys.argv[2:])
certs = tempfile.mkdtemp()
subprocess.run(["duel", "certs", "-certs", certs], check=True)
os.environ["SSL_CERT_FILE"] = certs + "/ca.pem"
subprocess.run("ip link set lo mtu 1500", shell=True, check=True)  # so the congestion window counts real segments
subprocess.run(f"tc qdisc add dev lo root netem delay {float(opt['rtt']) / 2}ms limit 100000", shell=True, check=True)
mock = subprocess.Popen(["duel", "mock", "-addr", "127.0.0.1:8443", "-delay", opt["resp"] + "ms", "-tls", "1.3", "-certs", certs, "-idle", opt["idle"] + "s"])
time.sleep(1)
import httpx, uvloop
from forgebench_gateway.providers import transport
from forgebench_gateway.providers.aiohttp_transport import AiohttpTransport, _Connector
if opt["order"]:
    def _release(self, key, protocol, *, should_close=False):
        super(_Connector, self)._release(key, protocol, should_close=should_close)
        conns = self._conns.get(key)
        if opt["order"] == "lifo" and conns and conns[-1][0] is protocol:
            conns.appendleft(conns.pop())
    _Connector._release = _release
body = json.dumps({"model": "m", "messages": [{"role": "user", "content": "x" * int(opt["size"])}]}).encode()
headers = [("host", "provider.test:8443"), ("authorization", "Bearer synthetic-provider"), ("content-type", "application/json"), ("content-length", str(len(body)))]


def edge():
    return json.load(urllib.request.build_opener(urllib.request.ProxyHandler({})).open("http://127.0.0.1:9000/"))


async def main():
    t = AiohttpTransport(verify=transport._tls(), limits=httpx.Limits(max_connections=500, max_keepalive_connections=int(opt["kept"]), keepalive_expiry=120))
    seen = collections.Counter()

    async def one():
        r = httpx.Request("POST", "https://provider.test:8443/v1/chat/completions", headers=headers, content=body, extensions={"timeout": dict(pool=5, connect=5, read=30, write=30)})
        at = time.perf_counter()
        try:
            resp = await t.handle_async_request(r)
            await resp.aread()
            seen[resp.status_code] += 1
        except httpx.HTTPError as exc:
            seen[type(exc).__name__] += 1
        return (time.perf_counter() - at) * 1000
    if sys.argv[1] == "upload":
        out = {"cold": round(await one())}
        for _ in range(8):
            warm = await one()
        out["warm"] = round(warm)
        await asyncio.sleep(1.5)
        out["after 1.5 s idle"] = round(await one())
    else:
        await asyncio.gather(*(one() for _ in range(int(opt["burst"]))))
        first = await asyncio.to_thread(edge)
        jobs, loop, begin = [], asyncio.get_running_loop(), time.perf_counter()
        n = int(float(opt["rate"]) * float(opt["secs"]))
        for i in range(n):
            await asyncio.sleep(max(0, begin + i / float(opt["rate"]) - time.perf_counter()))
            jobs.append(asyncio.create_task(one()))
        took = sorted(await asyncio.gather(*jobs))
        last = await asyncio.to_thread(edge)
        out = {"requests": n, "p50": round(took[n // 2]), "p90": round(took[n * 9 // 10]), "results": dict(seen), "new connections": last["accepted"] - first["accepted"], "open": last["open"]}
    print(" ".join(sys.argv[1:]), out, flush=True)
    await t.aclose()
uvloop.run(main())
mock.terminate()
subprocess.run("tc qdisc del dev lo root", shell=True)
