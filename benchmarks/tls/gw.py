"""Gateway host. gw.py ARM TOKEN : serve until SIGTERM, then report the ledger. gw.py stat : CPU and memory."""
import asyncio, json, os, signal, subprocess, sys, tempfile, time
from pathlib import Path
CLAUDE = "claude-sonnet-4-5-20250929"; IN, OUT = 2, 8; COST = 1000 * IN + 50 * OUT
def procs():
    out = {}
    for p in Path("/proc").iterdir():
        if p.name.isdigit():
            try: f = (p / "stat").read_text().rsplit(")", 1)[1].split(); out[int(p.name)] = (int(f[1]), int(f[11]) + int(f[12]), int(f[21]) * os.sysconf("SC_PAGE_SIZE"))
            except OSError: pass
    return out
def tree(root):
    v = procs(); keep = {root}
    for _ in range(4): keep |= {k for k, x in v.items() if x[0] in keep}
    return {k: v[k] for k in keep if k in v}
if sys.argv[1] == "stat":
    pids = json.loads(Path("/tmp/pids").read_text()); r = {}
    for n, p in pids.items(): t = tree(p); r[n] = {"cpu_s": sum(x[1] for x in t.values()) / 100, "rss_mib": sum(x[2] for x in t.values()) >> 20, "each": sorted(x[1] / 100 for x in t.values())}
    print(json.dumps(r)); sys.exit()
arm, token = sys.argv[1:3]; root = Path(tempfile.mkdtemp()); cap = 10**12
if len(sys.argv) > 3: cap = COST * int(sys.argv[3])
mock = os.environ["MOCK_URL"]; gwcpu, vcpu = os.environ.get("GW_CPUS", "0-3"), os.environ.get("VALKEY_CPU", "4"); pids = {}
def spawn(name, cpus, *cmd, **env):
    p = subprocess.Popen(["taskset", "-c", cpus, *cmd], env={**os.environ, **env}); pids[name] = p.pid; return p
if arm == "bifrost":
    usd = cap * 1e-6; price = lambda prov: {"provider": prov, "litellm_provider": prov, "mode": "chat", "input_cost_per_token": IN * 1e-6, "output_cost_per_token": OUT * 1e-6, "max_tokens": 16384, "max_input_tokens": 1000000, "max_output_tokens": 16384}
    (root / "pricing.json").write_text(json.dumps({"gpt-4o-mini": price("openai"), CLAUDE: price("anthropic")})); (root / "mp.json").write_text("{}")
    vk = "ff6fdd81-3314-4db7-aeb8-57b159e55513"; models = {"openai": "gpt-4o-mini", "anthropic": CLAUDE}
    (root / "config.json").write_text(json.dumps({"version": 2, "source_of_truth": "config.json", "logs_store": {"enabled": False},
        "client": {"enable_logging": False, "enforce_auth_on_inference": True, "max_request_body_size_mb": 16, "initial_pool_size": 5000, "extra_fields_placement": "headers"},
        "framework": {"pricing": {"pricing_url": f"file://{root}/pricing.json", "model_parameters_url": f"file://{root}/mp.json", "mcp_library_sync_interval": 0, "live_models_sync_interval": 0}},
        "plugins": [{"name": "telemetry", "enabled": False, "config": {}}],
        "providers": {n: {"keys": [{"name": "fixture-" + n, "value": "synthetic-provider", "models": ["*"], "weight": 1}], "network_config": {"base_url": mock, "allow_private_network": True, "max_retries": 0}, "concurrency_and_buffer_size": {"concurrency": 2000, "buffer_size": 20000}} for n in models},
        "governance": {"virtual_keys": [{"id": vk, "name": "agent", "value": token, "is_active": True, "team_id": "team-1", "provider_configs": [{"provider": n, "weight": 1, "allowed_models": [m], "key_ids": ["*"]} for n, m in models.items()]}], "teams": [{"id": "team-1", "name": "team"}],
            "budgets": [{"id": f"b-{o}-{d}", "max_limit": usd * (1 if d == "1d" else 10), "reset_duration": d, k: v} for o, k, v in (("vk", "virtual_key_id", vk), ("team", "team_id", "team-1")) for d in ("1d", "1M")]}}))
    app = spawn("app", gwcpu, "bifrost", "-host", "0.0.0.0", "-port", "8080", "-app-dir", str(root), GOMAXPROCS="4", BIFROST_DISABLE_TELEMETRY="true")
else:
    import policy
    from forgebench_gateway.gateway_core.client_keys import ClientAccess
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
    spawn("store", vcpu, "valkey-server", "--loglevel", "warning", "--bind", "127.0.0.1", "--dir", "/tmp", "--save", "", "--maxmemory", "2gb", "--maxmemory-policy", "noeviction"); time.sleep(.5)
    policy.LIMITS.update(daily=cap, monthly=cap * 10); policy.configure(root, "gpt-4o-mini", "unused-" + token, True)
    (root / "keys.db").unlink(); SQLiteClientKeys(root / "keys.db").register(token, ClientAccess("demo", frozenset({"gpt-4o-mini", CLAUDE}), frozenset({"/v1/chat/completions", "/v1/messages"})))
    f = root / "policy.json"; p = json.loads(f.read_text()); p["model_prices"]["anthropic"] = {CLAUDE: p["model_prices"]["openai"]["gpt-4o-mini"]}; f.write_text(json.dumps(p))
    app = spawn("app", gwcpu, sys.executable, "balance.py", "deal", "4")
Path("/tmp/pids").write_text(json.dumps(pids)); stop = []
signal.signal(signal.SIGTERM, lambda *_: stop.append(1))
while not stop and app.poll() is None: time.sleep(.1)
if app.poll() is not None: raise SystemExit(f"gateway exited {app.returncode}")
time.sleep(.5); app.terminate(); app.wait(20)
if arm != "bifrost": print("LEDGER", json.dumps(asyncio.run(policy.balances())[1]), COST, flush=True)
