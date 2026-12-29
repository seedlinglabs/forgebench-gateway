"""One configuration for both gateways, and the Python one with its provider addresses moved to the test's provider."""
import json, os
from pathlib import Path
from uuid import uuid4


def configure(c, root):
    """Write the client keys and the policy of a config (tests/conform/README.md) into `root`. Returns the environment for either gateway."""
    from forgebench_gateway.gateway_core.client_keys import ClientAccess
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys, _grants

    keys = SQLiteClientKeys(root / "keys.db")
    for k in c["keys"]:
        a = ClientAccess(k["client"], frozenset(k["models"]), frozenset(k["operations"]), k["expires_at"])
        with keys._write() as db:
            db.execute("INSERT INTO client_keys VALUES (?, ?, ?, ?, ?, ?, 0)", (uuid4().hex, bytes.fromhex(k["sha256"]), a.client_id, *_grants(a)))
    prices = {}
    for m in c["models"].values():
        prices.setdefault(m["family"], {})[m["model"]] = {"text": {"reserve_max_output": True, **c["price"]}}
    limits = lambda kind: {k[len(kind) + 1:]: v for k, v in c["limits"].items() if k.startswith(kind + ":")}
    policy = root / "policy.json"
    policy.write_text(json.dumps({
        "version": 1, "key_db": str(root / "keys.db"), "valkey_budget_namespace": c["namespace"], "client_budgets": limits("client"),
        "client_teams": c["team"], "team_budgets": limits("team"), "model_prices": prices, **c.get("policy", {}),
    }))
    policy.chmod(0o600)
    return {
        "FORGEBENCH_GATEWAY_POLICY": str(policy), "FORGEBENCH_GATEWAY_BUDGET_URL": f"redis://{c['valkey']}/0", "TEST_UPSTREAM": c["upstream"],
        "FORGEBENCH_GATEWAY_MODELS": json.dumps({a: f"{m['family']}/{m['model']}" for a, m in c["models"].items()}),
        "OPENAI_API_KEY": c["provider_key"], "ANTHROPIC_API_KEY": c["provider_key"], "FORGEBENCH_GATEWAY_HTTP_TRANSPORT": "aiohttp",
        "FORGEBENCH_GATEWAY_JSON_DECODER": "stdlib", "FORGEBENCH_GATEWAY_MAX_ATTEMPTS": "1", **c.get("env", {}),
    }


def native(c, env, file):
    """Write the native gateway's own config file."""
    own = {k: v for k, v in env.items() if k.startswith("FORGEBENCH_GATEWAY_") or k.endswith("_API_KEY")}
    file.write_text(json.dumps({**{k: v for k, v in c.items() if k not in ("policy", "env")}, "env": own}))
    return file


def gateway():
    """The Python application, for its own workers."""
    from dataclasses import replace

    from forgebench_gateway import standalone
    from forgebench_gateway.providers import anthropic_messages, openai_chat, responses

    base = os.environ["TEST_UPSTREAM"]
    openai_chat.FAMILIES["openai"] = replace(openai_chat.FAMILIES["openai"], api_base=base + "/v1")
    anthropic_messages.API_BASE = anthropic_messages.MESSAGES.base_url = base
    responses._URL = base + "/v1/responses"
    return standalone.from_environment()
