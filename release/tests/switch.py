"""An operator with a working Python setup changes only the command, and changes it back.

    ./run.sh switch.py sqlite|valkey [ROUNDS]

Key registry, ledger and month are made with the Python commands of the guide. Both gateways get the same environment, policy.json and
arguments; the only difference is `python -m forgebench_gateway.workers ARGS` against `forgebench-gateway serve ARGS`.
1. Compare: the same requests on the same starting state, every status, header and body.
2. Switch: python, native, python ... on one state. Money, keys, replays, stored responses, files and batches carry over.
"""
import hashlib, random, shutil
from lab import *

store = sys.argv[1]; rounds = int(sys.argv[2]) if len(sys.argv) > 2 else 6
provider = Provider(); valkey = Valkey() if store == "valkey" else None; site = Site("site", provider.ca, valkey and valkey.url)
env_before, policy_before = json.dumps(site.env, sort_keys=True), site.policy.read_bytes(); key, small = site.keys["reports"], site.keys["small"]
chat = lambda text="hi", **k: {"model": "chat", "messages": [{"role": "user", "content": text}], "max_tokens": 64, **k}
claude = lambda text="hi", **k: {"model": "claude", "messages": [{"role": "user", "content": text}], "max_tokens": 64, **k}

# Different on purpose, see docs/differences.md. Everything else must be the same.
INTENDED = {"repeated JSON key": "duplicate JSON keys are refused", "one model": "native adds cache-control, as on the other answers"}
REQUESTS = [
    ("ready", "GET", "/health/readiness", None, None, {}), ("alive", "GET", "/health/liveliness", None, None, {}), ("healthz", "GET", "/healthz", None, None, {}),
    ("models", "GET", "/v1/models", key, None, {}), ("models, small client", "GET", "/v1/models", small, None, {}), ("one model", "GET", "/v1/models/chat", key, None, {}), ("models for Anthropic", "GET", "/v1/models", key, None, {"anthropic-version": "2023-06-01"}),
    ("model not granted", "GET", "/v1/models/claude", small, None, {}), ("model info", "GET", "/v1/model/info", key, None, {}), ("model group info", "GET", "/v1/model_group/info", key, None, {}), ("key info", "GET", "/v1/key/info", key, None, {}),
    ("chat", "POST", CHAT, key, chat(), {}), ("chat stream", "POST", CHAT, key, chat(stream=True), {}), ("chat stream with usage", "POST", CHAT, key, chat(stream=True, stream_options={"include_usage": True}), {}), ("chat on Claude", "POST", CHAT, key, {**chat(), "model": "claude"}, {}),
    ("chat, x-api-key", "POST", CHAT, None, chat(), {"x-api-key": key}), ("messages", "POST", MSGS, key, claude(), {"anthropic-version": "2023-06-01"}), ("messages stream", "POST", MSGS, key, claude(stream=True), {"anthropic-version": "2023-06-01"}),
    ("embeddings", "POST", EMBED, key, {"model": "embed", "input": "hello"}, {}), ("responses", "POST", RESP, key, {"model": "answers", "input": "hi", "max_output_tokens": 64}, {}), ("quote", "POST", "/v1/cost/estimate", key, chat(), {}),
    ("no key", "POST", CHAT, None, chat(), {}), ("wrong key", "POST", CHAT, "sk-wrong", chat(), {}), ("alias not granted", "POST", CHAT, small, {**chat(), "model": "claude"}, {}), ("unknown alias", "POST", CHAT, key, {**chat(), "model": "nope"}, {}), ("no model", "POST", CHAT, key, {"messages": []}, {}),
    ("not JSON", "POST", CHAT, key, b"{nope", {"content-type": "application/json"}), ("unknown field", "POST", CHAT, key, chat(surprise=1), {}), ("no output limit", "POST", CHAT, key, {k: v for k, v in chat().items() if k != "max_tokens"}, {}),
    ("provider 400", "POST", CHAT, key, chat("make-400"), {}), ("provider 500", "POST", CHAT, key, chat("make-500"), {}), ("Messages provider 400", "POST", MSGS, key, claude("make-400"), {}), ("over budget", "POST", CHAT, small, chat("x" * 9000), {}), ("no such route", "GET", "/v1/nothing", key, None, {}), ("wrong method", "GET", CHAT, key, None, {}),
    ("first with an idempotency key", "POST", CHAT, key, chat("once"), {"idempotency-key": "compare-1"}), ("the same again", "POST", CHAT, key, chat("once"), {"idempotency-key": "compare-1"}), ("another request with that key", "POST", CHAT, key, chat("twice"), {"idempotency-key": "compare-1"}), ("usage", "GET", "/v1/usage/self", key, None, {}),
    ("metrics without the token", "GET", "/metrics", key, None, {}), ("repeated JSON key", "POST", CHAT, key, b'{"model":"nope","model":"chat","messages":[{"role":"user","content":"hi"}],"max_tokens":64}', {"content-type": "application/json"}),
]
SKIP = {"date", "server", "x-request-id", "request-id", "content-length", "connection", "x-ratelimit-reset-requests", "x-ratelimit-reset-tokens", "keep-alive"}
def seen(answer, body):
    status, headers, data = answer; names = lambda t: re.sub(r'"(created|created_at)": ?\d+', '"created":0', t)
    try: data = json.dumps(json.loads(names(data.decode())), sort_keys=True)
    except ValueError: data = re.sub(r"\s+", " ", re.sub(r"data: (\{.*\})", lambda m: "data: " + json.dumps(json.loads(names(m[1])), sort_keys=True), data.decode()))
    return {"status": status, "headers": [(k, v) for k, v in headers if k not in SKIP], "body": data}


def ledger():
    """Committed and held units of the client `reports` today, as the Python code reads them."""
    from datetime import datetime, timezone
    if valkey:
        import asyncio; from forgebench_gateway.gateway_core.valkey_policy import primary; from forgebench_gateway.gateway_core.valkey_report import read_calendar_report
        os.environ |= {k: v for k, v in site.env.items() if "URL" in k}
        async def read():
            async with primary() as c: return await read_calendar_report(c, site.ns, datetime.now(timezone.utc).date(), daily=("client:reports",), monthly=("client:reports",))
        return str(asyncio.run(read()))
    import sqlite3
    with sqlite3.connect(f"file:{site.root}/spend.db?mode=ro", uri=True) as db: return {t: db.execute(f"SELECT * FROM {t}").fetchall() for (t,) in db.execute("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE '%key%' AND name NOT LIKE 'batch%' AND name NOT LIKE 'response%'").fetchall()}
def spent(g):
    status, _, body = g.call("GET", "/v1/usage/self", key); assert status == 200, body
    return json.loads(body)


# 1. ------------------------------------------------------------------------------------------------ compare
def snapshot():
    if valkey:
        import redis
        with redis.Redis(port=valkey.port) as r: keys = {k: r.dump(k) for k in r.scan_iter()}
    shutil.copytree(site.root, TOP / "copy", dirs_exist_ok=True); return keys if valkey else None
def restore(keys):
    for f in site.root.iterdir(): f.unlink() if f.is_file() else shutil.rmtree(f)
    shutil.copytree(TOP / "copy", site.root, dirs_exist_ok=True)
    if valkey:
        import redis
        with redis.Redis(port=valkey.port) as r: r.flushall(); [r.restore(k, 0, v) for k, v in keys.items()]
state = snapshot(); answers, sent, metrics = {}, {}, {}
for language in ("python", "native"):
    restore(state); provider.calls.clear(); g = Gateway(language, site, ["--workers", "1", "--graceful-timeout", "10", "--log-level", "warning"]); answers[language] = []
    for name, method, path, k, body, headers in REQUESTS:
        if name == "repeated JSON key": metrics[language] = g.call("GET", "/metrics", "synthetic-metrics-token")
        answers[language].append(seen(g.call(method, path, k, body, headers), body))
    sent[language] = [(m, p, json.loads(b)) for m, p, b in provider.calls]; code = g.stop(); check(f"{language} serves the installation and stops", code[0] == 0, code)
    if language == "native": log = g.text()
for (name, *_), a, b in zip(REQUESTS, answers["python"], answers["native"]):
    if a != b and INTENDED.get(name): check(f"differs on purpose: {name}", True, f"({INTENDED[name]}: {a['status']} and {b['status']})")
    else: check(f"same answer: {name}", a == b, a["status"], "" if a == b else f"\n    python {a}\n    native {b}")
extra = len(sent["python"]) - len(sent["native"]); check("the provider got the same requests, but for the ruled one", extra == 1 and all(x in sent["python"] for x in sent["native"]), len(sent["python"]), len(sent["native"]))
print("native log:", *log.splitlines()[:12], sep="\n    ")
if metrics["python"][0] == 200:
    names = {l: re.sub(r" [-+0-9.e]+$", "", metrics[l][2].decode(), flags=re.M) for l in metrics}; lines = {l: sorted(set(x for x in names[l].splitlines() if "_created" not in x)) for l in names}
    check("metrics: names, types, help, labels and buckets are the same", lines["python"] == lines["native"], len(lines["python"]), "lines", [x for x in lines["python"] if x not in lines["native"]][:4], [x for x in lines["native"] if x not in lines["python"]][:4])
    counts = {l: sorted(x for x in metrics[l][2].decode().splitlines() if x.startswith("forgebench_gateway_requests_total")) for l in metrics}; print("    python", counts["python"], "\n    native", counts["native"])
else: check("metrics", False, metrics["python"])

# 2. ------------------------------------------------------------------------------------------------ switch
restore(state); provider.calls.clear(); r = random.Random(1); expected = 0; kept = {}; made = []; at = []; stored = []; jobs = []; ids = {k["key_id"] for k in json.loads(subprocess.run([*NATIVE, "keys", "--db", f"{site.root}/keys.db", "list"], check=True, capture_output=True).stdout)}
for turn in range(rounds):
    language = ("python", "native")[turn % 2]; g = Gateway(language, site); at.append(language); before = spent(g)
    if turn: check(f"turn {turn}: {language} reads the spend that {at[-2]} left", before == last, before if before != last else "")
    # Replays of keys that the other gateway used first: the provider must not see them again.
    calls = len(provider.calls)
    for name, (body, answer) in kept.items(): got = g.call("POST", CHAT, key, body, {"idempotency-key": name}); (got[0], json.loads(got[2])) == answer or check(f"turn {turn}: replay {name}", False, got)
    check(f"turn {turn}: {len(kept)} replays without a provider call", len(provider.calls) == calls)
    for client, value in made: got = g.call("GET", "/v1/models", value); got[0] == 200 or check("a key made earlier works", False, got)
    for i in range(20):
        kind = r.choice(["chat", "stream", "messages", "mstream", "embed"])
        path, body, cost = {"chat": (CHAT, chat(), IN * 2 + OUT * 8), "stream": (CHAT, chat(stream=True), IN * 2 + OUT * 8), "messages": (MSGS, claude(), IN * 3 + OUT * 15), "mstream": (MSGS, claude(stream=True), IN * 3 + OUT * 15), "embed": (EMBED, {"model": "embed", "input": "x"}, IN * 2)}[kind]
        got = g.call("POST", path, key, body); got[0] == 200 or check("call", False, got); expected += cost
    name = f"turn-{turn}"; body = chat(name); got = g.call("POST", CHAT, key, body, {"idempotency-key": name}); kept[name] = (body, (got[0], json.loads(got[2]))); expected += IN * 2 + OUT * 8
    # A key made with the tool of the gateway that runs, and one revoked with it, while it runs.
    made_by = [*PY, "forgebench_gateway.gateway_core.manage_keys"] if language == "python" else [*NATIVE, "keys"]; run = lambda *a: subprocess.run([*made_by, "--db", f"{site.root}/keys.db", *a], check=True, capture_output=True, text=True, env=base_env()).stdout
    out = f"{site.root}/k{turn}"; run("create", "--client-id", "reports", "--model", "chat", "--no-expiry", "--all-operations", "--out", out); info = json.loads(run("list")); value = Path(out).read_text().strip(); got = g.call("GET", "/v1/models", value); check(f"turn {turn}: a key made by {language}'s tool works at once", got[0] == 200, got[0]); made.append((next(k["key_id"] for k in info if k["key_id"] not in ids), value)); ids |= {k["key_id"] for k in info}
    if turn >= 2: name, value = made.pop(0); run("revoke", "--key-id", name); check(f"turn {turn}: a key from turn {turn - 2} is revoked at once", g.call("GET", "/v1/models", value)[0] == 401)
    if not valkey:
        ask = lambda m, p, b=None, h=(): (lambda a: (a[0], json.loads(a[2])))(g.call(m, p, key, b, h))
        for old in stored:
            got = ask("GET", f"{RESP}/{old}"); check(f"turn {turn}: {language} reads the stored response of an earlier turn", got[0] == 200 and got[1]["id"] == old, got[0])
        got = ask("POST", RESP, {"model": "answers", "input": "hi", "max_output_tokens": 64, "store": True}); expected += IN * 2 + OUT * 8; check(f"turn {turn}: {language} stores a response", got[0] == 200, got if got[0] != 200 else ""); stored.append(got[1].get("id"))
        for old in jobs: got = ask("GET", f"/v1/batches/{old}"); check(f"turn {turn}: {language} reads the batch of an earlier turn", got[0] == 200, got if got[0] != 200 else "")
        line = json.dumps({"custom_id": "1", "method": "POST", "url": CHAT, "body": chat()}).encode(); form = b'--B\r\ncontent-disposition: form-data; name="purpose"\r\n\r\nbatch\r\n--B\r\ncontent-disposition: form-data; name="file"; filename="in.jsonl"\r\ncontent-type: application/jsonl\r\n\r\n' + line + b"\r\n--B--\r\n"
        got = ask("POST", "/v1/files", form, {"content-type": "multipart/form-data; boundary=B"}); check(f"turn {turn}: {language} takes a file", got[0] == 200, got if got[0] != 200 else "")
        got = ask("POST", "/v1/batches", {"input_file_id": got[1].get("id"), "endpoint": CHAT, "completion_window": "24h"}); check(f"turn {turn}: {language} starts a batch", got[0] == 200, got if got[0] != 200 else ""); jobs.append(got[1].get("id"))
    last = spent(g); code = g.stop(); check(f"turn {turn}: {language} stops", code[0] == 0, code)
print("usage at the end:", json.dumps(last))
check(f"committed spend is exactly that of the {len(provider.calls)} provider calls", last["budgets"]["daily"]["committed"] == last["budgets"]["monthly"]["committed"] == expected, expected); check("only the open batches hold money", last["budgets"]["daily"]["pending"] == 514 * len(jobs), last["budgets"]["daily"]["pending"], len(jobs))
check("the environment and policy.json never changed", json.dumps(site.env, sort_keys=True) == env_before and site.policy.read_bytes() == policy_before)
p = subprocess.run([*NATIVE, "check", "--against-python", "--python", sys.executable], env={**base_env(), **site.env}, capture_output=True, text=True); check("check --against-python passes at the end", p.returncode == 0, p.stdout.split(chr(10)), p.stderr[-300:])
finish()
