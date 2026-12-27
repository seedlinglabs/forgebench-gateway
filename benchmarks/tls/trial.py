"""One trial in one container. trial.py ARM API SIZE RATE SECS [KEY=VALUE ...]

ARM is forge, bifrost or direct. Options: tls (off, 1.2, 1.3), h2, idle (mock closes idle connections after),
warm (seconds), wave (requests that arrive together), delay (ms), gap (ms), nogc.
"""
import json, os, secrets, signal, subprocess, sys, tempfile, time, urllib.request

CLAUDE = "claude-sonnet-4-5-20250929"
arm, api, size, rate, secs = sys.argv[1], sys.argv[2], int(sys.argv[3]), float(sys.argv[4]), float(sys.argv[5])
opt = {"tls": "off", "h2": "0", "idle": "0s", "warm": "4", "wave": "1", "gap": "5", "clients": "100"} | dict(a.split("=", 1) for a in sys.argv[6:])
short = size < 1000
delay = opt.get("delay", "0" if short else "100") + "ms"
gap = opt["gap"] + "ms"
tls = "" if opt["tls"] == "off" else opt["tls"]
certs = tempfile.mkdtemp()
subprocess.run(["duel", "certs", "-certs", certs], check=True)
# The private CA is trusted by this container's processes only.
env = {**os.environ, "SSL_CERT_FILE": certs + "/ca.pem", "MESSAGES_MODEL": CLAUDE, "BENCH_APP": "app:gateway", "GW_CPUS": "0-3", "VALKEY_CPU": "5",
       "MOCK_URL": ("https" if tls else "http") + "://provider.test:8443", "GOGC": "2000", "PYTHONPATH": "/app"}
subprocess.Popen(["taskset", "-c", "4,8", "duel", "mock", "-addr", "127.0.0.1:8443", "-delay", delay, "-gap", gap, "-tls", tls,
                  "-certs", certs, "-h2=" + ("true" if opt["h2"] == "1" else "false"), "-idle", opt["idle"]], env=env)
model = {"chat": "gpt-4o-mini", "messages": CLAUDE}[api]
token = ("sk-bf-" if arm == "bifrost" else "") + secrets.token_hex(24)
path = "/v1/chat/completions" if api == "chat" else "/v1/messages"
if arm == "bifrost":
    path = path if api == "chat" else "/anthropic/v1/messages"
    model = ("openai/" if api == "chat" else "anthropic/") + model
log_file = open(certs + "/log", "w+")  # not a pipe, which valkey-server would hold open
gw = subprocess.Popen([sys.executable, "gw.py", arm, token], env={k: v for k, v in env.items() if k != "GOGC"}, stdout=log_file, stderr=subprocess.STDOUT)
served = 0


def load(*args, stream=not short):
    global served
    out = subprocess.run(["taskset", "-c", "6,7,9", "duel", "load", "-url", "http://127.0.0.1:8080" + path, "-api", api, "-size", str(size), "-delay", delay, "-gap", gap,
                          "-clients", opt["clients"], *([] if stream else ["-stream=false"]), *map(str, args)],
                         env={**env, "GOGC": "1000", "BENCH_TOKEN": token, "BENCH_MODEL": model}, capture_output=True, text=True)
    if out.returncode:
        raise RuntimeError(out.stderr[-500:])
    r = json.loads(out.stdout)
    served += r["ok"]
    return r


def stop():
    gw.send_signal(signal.SIGTERM)
    gw.wait(60)
    log_file.seek(0)
    return log_file.read()


edge = lambda: json.load(urllib.request.build_opener(urllib.request.ProxyHandler({})).open("http://127.0.0.1:9000/"))
stat = lambda: json.loads(subprocess.check_output([sys.executable, "gw.py", "stat"], env=env))
for _ in range(240):
    time.sleep(.25)
    try:
        r = load("-burst", 1, stream=False)
        if r["ok"]:
            break
    except RuntimeError as exc:
        r = str(exc)
else:
    raise SystemExit(f"not ready {r}\n{stop()[-3000:]}")
row = dict(arm=arm, api=api, size=size, rate=rate, secs=secs, **opt)
wave = ("-wave", opt["wave"])
if float(opt["warm"]):
    load("-rate", rate, "-secs", opt["warm"], *wave)
a, ea = stat(), edge()
row |= load("-rate", rate, "-secs", secs, *wave)
b, eb = stat(), edge()
for k in b:
    row[k + "_cpu_ms"] = round((b[k]["cpu_s"] - a[k]["cpu_s"]) * 1000 / row["sent"], 3)
    row[k + "_rss"] = b[k]["rss_mib"]
row["edge"] = {k: eb[k] - (ea[k] if k != "open" else 0) for k in eb}
log = stop()
if arm == "forge":
    led = [line for line in log.splitlines() if line.startswith("LEDGER")]
    row["ledger_ok"] = bool(led) and json.loads(led[0][7:led[0].rindex("]") + 1]) == [served * int(led[0].split()[-1])] * 4
    if not row["ledger_ok"]:
        row["log"] = log[-1500:]
print(json.dumps(row))
