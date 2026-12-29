"""Generate setups and requests, and record what the Python gateway answers.

    python3 oracle_discovery.py COUNT SEED DIR   writes DIR/policy-N.json and prints one JSON line per setup

Requests go through the whole ASGI application. Only four things are replaced: the key registry, the balance of a
client, the tokenizer (every count is 7), and the cooldown state of pools.
"""

import asyncio
import json
import os
import random
import sys
from decimal import Decimal
from hashlib import sha256
from math import inf
from pathlib import Path
from urllib.parse import quote

from forgebench_gateway import standalone
from forgebench_gateway.gateway_core import budget_policy
from forgebench_gateway.gateway_core.budget import BudgetSnapshot
from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.providers import token_counter

MODELS = {
    "openai": [
        "gpt-4o-mini", "gpt-4o", "gpt-4.1", "o3", "o1", "gpt-5", "gpt-5.1", "gpt-4", "gpt-5-search-api", "gpt-5-pro", "gpt-5.3-codex",
        "text-embedding-3-small", "tts-1", "tts-1-hd", "whisper-1", "gpt-image-1", "omni-moderation-latest", "zq-custom",
    ],
    "anthropic": ["claude-sonnet-5", "claude-opus-4-6", "claude-zq"],
    "gemini": [
        "gemini-2.5-flash", "gemini-2.5-pro-preview-06-05", "gemini-3.1-pro-preview", "gemini-flash-latest", "gemini-gemma-2-9b-it",
        "gemini-embedding-001", "gemini-robotics-er-2-preview",
    ],
    "vertex": ["gemini-2.5-flash", "claude-opus-5-5", "claude-haiku-4-5", "zai-org/glm-5-maas", "text-embedding-005"],
    "vertex_express": ["gemini-2.5-flash", "gemini-3.5-flash"], "azure": ["zq-dep", "gpt-4o"], "azureai": ["zq-foundry"],
    "bedrock": ["zq.claude-v1:0"], "bedrock_mantle": ["openai.gpt-5.4"],
    "groq": ["llama-3.1-8b-instant", "openai/gpt-oss-120b", "whisper-large-v3"],
    "mistral": ["mistral-large-2512", "mistral-small-2603", "mistral-embed", "mistral-ocr-latest", "mistral-moderation-latest"],
    "together_ai": ["zq/any", "meta-llama/Llama-3.3-70B-Instruct-Turbo", "BAAI/bge-m3"], "xai": ["grok-4.6"],
    "deepseek": ["deepseek-v4-pro"], "cohere": ["embed-v4.0", "command-zq", "rerank-v3.5"], "voyage": ["voyage-3", "rerank-2"],
    "deepgram": ["zq-nova"], "elevenlabs": ["zq-voice"], "openrouter": ["zq/x"], "nvidia": ["z-ai/glm-5.3-flash"],
    "openai_compatible": ["zq-own"], "openai_compatible_embeddings": ["zq-emb"], "openai_compatible_responses": ["zq-resp"],
    "anthropic_compatible": ["zq-msg"], "fireworks_ai": ["accounts/fireworks/models/qwen3-reranker-8b", "zq"],
    "jina_ai": ["jina-embeddings-v3", "zq"], "deepinfra": ["zq-di"], "zai": ["glm-5"], "moonshot": ["kimi-k3"], "minimax": ["MiniMax-M3"],
}
CUSTOMER = {
    "openai_compatible": "OPENAI_COMPATIBLE", "openai_compatible_embeddings": "OPENAI_COMPATIBLE",
    "openai_compatible_responses": "OPENAI_COMPATIBLE", "anthropic_compatible": "ANTHROPIC_COMPATIBLE",
}
PLACES = {
    "azure": {"resource": "zq-res"}, "azureai": {"resource": "zq-ai"}, "bedrock": {"region": "us-east-1"},
    "bedrock_mantle": {"region": "us-east-1"}, "vertex": {"project": "zq-project", "location": "us-central1"},
}
PLACE_NAMES = {
    ("azure", "resource"): "AZURE_OPENAI_RESOURCE", ("azureai", "resource"): "AZURE_AI_RESOURCE", ("bedrock", "region"): "BEDROCK_REGION",
    ("bedrock_mantle", "region"): "BEDROCK_MANTLE_REGION", ("vertex", "project"): "VERTEX_PROJECT", ("vertex", "location"): "VERTEX_LOCATION",
}
ALIASES = ["chat", "embed", "fast one", "Team/é", "zq-😀", "b", "a", "gpt-4o", "x+y", "100%", 'q"\\']
PATHS = [
    "/v1/models", "/v1/chat/completions", "/v1/messages", "/v1/embeddings", "/v1/responses", "/v1/responses/compact", "/v1beta/models",
]
OPTIONAL = ["/v1/usage/self", "/v1/key/info"]
CHAT = "/v1/chat/completions"
CLIENTS = ["c0", "c1", "c2", "c3"]


class Setup:
    def __init__(self, rng, folder, number):
        self.rng, self.folder, self.number = rng, folder, number
        self.env, self.models, self.policy, self.keys = {}, {}, None, 0

    def chance(self, p):
        return self.rng.random() < p

    def some(self, items, low=0):
        items = list(items)
        return self.rng.sample(items, self.rng.randint(min(low, len(items)), len(items)))

    def key(self):
        self.keys += 1
        return f"secret-{self.keys}"

    def direct(self):
        family = "openai" if self.chance(.35) else self.rng.choice(list(MODELS))
        customer = CUSTOMER.get(family)
        name = f"{customer}_API_KEY" if customer else "VERTEX_ACCESS_TOKEN" if family == "vertex" else f"{family.upper()}_API_KEY"
        self.env.setdefault(name, self.key())
        if customer:
            self.env.setdefault(f"{customer}_HOST", "zq.example.com")
        for field, value in PLACES.get(family, {}).items():
            self.env[PLACE_NAMES[family, field]] = value
        return f"{family}/{self.rng.choice(MODELS[family])}"

    def replicas(self):
        resources = self.rng.sample(["one-1", "two-2", "three-3"], self.rng.choice([2, 3]))
        for resource in resources:
            self.env.setdefault("AZURE_API_KEY_" + resource.upper().replace("-", "_"), self.key())
        self.env["FORGEBENCH_GATEWAY_MAX_ATTEMPTS"] = "3"
        return [f"azure/{resource}/{self.rng.choice(['zq-dep'])}" for resource in resources]

    def pool(self, tagged):
        family = self.rng.choice(["openai", "openai", "anthropic", "azure", "vertex", "gemini", "groq"])
        entries = []
        for index in range(self.rng.choice([2, 2, 3, 4])):
            name = f"FORGEBENCH_DEPLOYMENT_KEY_{self.keys}"
            self.env[name] = self.key()
            entry = {"key_env": name, **PLACES.get(family, {})}
            if tagged:
                entry["routing_tag"] = ["red", "blue"][index % 2]
            entries.append(entry)
        route = {
            "model": f"{family}/{self.rng.choice(MODELS[family])}", "strategy": self.rng.choice(["round_robin", "least_busy"]),
            "deployments": entries,
        }
        if self.chance(.7):
            route["cooldown_seconds"] = self.rng.choice([0, 30])
        return route

    def build(self):
        self.managed = self.chance(.85)
        for alias in self.rng.sample(ALIASES, self.rng.randint(1, 7)):
            kind = self.rng.random()
            tagged = self.managed and self.chance(.5)
            self.models[alias] = self.replicas() if kind < .08 else self.pool(tagged) if kind < .35 else self.direct()
        if self.chance(.6):
            self.env["FORGEBENCH_GATEWAY_TOKENIZER_DIR"] = "/zq/words"
        if self.managed:
            self.teams_and_limits()
            path = self.folder / f"policy-{self.number}.json"
            path.write_text(json.dumps(self.policy))
            self.env["FORGEBENCH_GATEWAY_POLICY"] = str(path)
        else:
            self.env["FORGEBENCH_GATEWAY_TOKEN"] = "shared"
            if self.chance(.3):
                self.env["FORGEBENCH_GATEWAY_RPM"] = "1000"
        self.env["FORGEBENCH_GATEWAY_MODELS"] = json.dumps(self.models, ensure_ascii=self.chance(.5))

    def teams_and_limits(self):
        rng, aliases = self.rng, list(self.models)
        policy = self.policy = {"version": 1, "key_source": "external"}
        members = {client: rng.choice(["t0", "t1", "t2"]) for client in self.some(CLIENTS, 1)}
        teams = sorted(set(members.values()))
        tagged = [a for a, r in self.models.items() if isinstance(r, dict) and "routing_tag" in r["deployments"][0]]
        grants = False
        if tagged:
            policy["team_deployment_tags"] = {team: {a: rng.choice(["red", "blue"]) for a in self.some(tagged)} for team in teams}
            grants = True
        if self.chance(.45):
            policy["team_models"] = {team: self.some(aliases) for team in teams}
            grants = True
        if self.chance(.35):
            policy["team_operations"] = {
                team: [p for p in PATHS if self.chance(.85)] if self.chance(.7) else self.some(PATHS) for team in teams
            }
            grants = True
        if self.chance(.2):
            policy["team_limits"] = {team: {"rpm": 10**6} for team in teams}
            grants = True
        if self.chance(.2):
            policy["client_limits"] = {client: {"tpm": 10**9} for client in self.some(CLIENTS)}
        if self.chance(.55):
            self.budgets(teams, members, grants)
        if grants or "team_budgets" in policy:
            policy["client_teams"] = members
        if self.chance(.5):
            policy["self_key_info"] = self.chance(.9)
        family = lambda alias: json.dumps(self.models[alias]).split("/")[0].split('"')[-1]
        capable = [a for a in aliases if family(a) in ("openai", "anthropic", "gemini", "azure", "openai_compatible")]
        if capable and self.chance(.5):
            chosen = self.some(capable, 1)
            policy["tool_allowlists"] = {a: self.some(["find", "send"]) for a in chosen}
            plain = lambda a: family(a) == "openai" and any(m in json.dumps(self.models[a]) for m in ("gpt-4o", "gpt-4.1", "gpt-5.1"))
            streams = [a for a in chosen if family(a) == "azure" or a in chosen and family(a) == "openai_compatible" or plain(a) and self.chance(.5)]
            if streams:
                policy["checked_chat_streams"] = streams

    def budgets(self, teams, members, grants):
        rng, policy = self.rng, self.policy
        if self.chance(.5):
            policy["team_budgets"] = {team: {"daily": 10**12} for team in teams}
        if "team_budgets" not in policy or self.chance(.5):
            pool = members if grants or "team_budgets" in policy else CLIENTS
            clients = self.some(pool, 1)
            policy["client_budgets"] = {client: {"daily": 10**12, "monthly": 10**15} for client in clients}
            if self.chance(.6):
                policy["self_usage_clients"] = self.some(clients)
        prices = policy["model_prices"] = {}
        for route in self.models.values():
            text = route["model"] if isinstance(route, dict) else "azure/zq-dep" if isinstance(route, list) else route
            provider, _, model = text.partition("/")
            if self.chance(.75):
                rate = lambda: rng.choice([0, 1, 15, 60, 333333, 10**17 + 1, rng.randrange(10**12)])
                prices.setdefault(provider, {})[model] = {"text": {"input_per_token": rate(), "output_per_token": rate()}}
        prices.setdefault("openai", {}).setdefault("gpt-4o-mini", {"text": {"input_per_token": 15, "output_per_token": 60}})
        policy["budget_db"] = str(self.folder / "budget.db")
        if self.chance(.75):
            policy["cost_estimate_units_per_usd"] = 10 ** rng.randint(0, 18)

    def requests(self, app):
        rng, known = self.rng, [*self.models, "unknown"]
        for _ in range(8):
            policy = self.policy or {}
            members = policy.get("client_teams") or policy.get("client_budgets")
            client = rng.choice(list(members) if members and self.chance(.8) else CLIENTS) if self.managed else None
            operations = rng.choice([
                None, None, None, None, [p for p in PATHS + OPTIONAL if self.chance(.8)], self.some(PATHS + OPTIONAL),
            ])
            choices = ["list", "list", "list", "retrieve", "params", "info", "info", "group", "group"]
            # Routes that the setup turns off are asked for now and then.
            for op, on in [
                ("key", policy.get("self_key_info")), ("usage", policy.get("self_usage_clients")),
                ("count", "FORGEBENCH_GATEWAY_TOKENIZER_DIR" in self.env), ("quote", "cost_estimate_units_per_usd" in policy),
            ]:
                if on or self.chance(.1):
                    choices += [op] * (3 if op == "quote" else 2)
            request = {
                "op": rng.choice(choices), "client": client,
                "models": list(self.models) if self.chance(.5) else self.some([*self.models, "stale"]),
                "operations": operations if self.managed else None, "anthropic": self.chance(.35), "query": "", "body": "", "alias": "",
            }
            getattr(self, request["op"] + "_request")(request, rng.choice(known))
            if self.chance(.04):
                request["query"] = rng.choice(["x=1", "&", "=", "x", "model=a&model=b", "%zz=%4", request["query"] + "&y=2"])
            if self.chance(.04) and request["op"] not in ("count", "quote"):
                request["body"] = "x"
            yield request

    def list_request(self, request, alias):
        encode, rng = lambda text: quote(text, safe=""), self.rng
        parts = []
        if self.chance(.4):
            values = ["true", "1", "TRUE", "yes", "On", "false", "0", "f", "", "2", "zq", "%74rue", " true"]
            parts += [f"healthy_only={rng.choice(values[:3] if self.chance(.7) else values)}" for _ in range(rng.choice([1, 1, 1, 2]))]
        if self.chance(.5):
            for name in self.some(["after_id", "before_id"]) if self.chance(.2) else [rng.choice(["after_id", "before_id"])]:
                parts += [f"{name}={encode(alias)}"] * rng.choice([1, 1, 1, 1, 1, 2])
        if self.chance(.4):
            parts.append("limit=" + rng.choice(["1", "2", "3", "5", "1000", "1001", "0", "01", "x", "", "-1", "+1", "999", "%31", "\u0661"]))
        if self.chance(.2):
            for _ in range(rng.choice([1, 1, 2, 4])):
                parts.append(rng.choice(["lifecycle", "lifecycle[]", "lifecycle%5B%5D"]) + "=" + rng.choice(["active", "active", "retired", "deprecated", "zq"]))
        rng.shuffle(parts)
        request["query"] = "&".join(encode(p) if not p.isascii() else p for p in parts)

    def retrieve_request(self, request, alias):
        request["alias"] = alias

    def params_request(self, request, alias):
        if self.chance(.95):
            request["query"] = "model=" + quote(alias, safe="")
        if self.chance(.05):
            request["query"] = self.rng.choice(["model=", "model=%20", "Model=a", "model=%1c"])

    def info_request(self, request, alias):
        if self.chance(.5):
            request["query"] = "litellm_model_id=" + quote(alias, safe=self.rng.choice(["", "/"])).replace("%20", self.rng.choice(["+", "%20"]))

    def group_request(self, request, alias):
        if self.chance(.5):
            request["query"] = self.rng.choice(["model_group="] * 9 + ["model_group=%09", "group="]) + quote(alias)

    def key_request(self, request, alias):
        pass

    usage_request = key_request

    def count_request(self, request, alias):
        body = {"model": alias, "messages": [{"role": "user", "content": "hé"}]}
        if self.chance(.1):
            body["call_endpoint"] = self.rng.choice([True, False, None])
        if self.chance(.1):
            body["model"] = self.rng.choice(["", " ", "x" * 513, "a\nb", 5, None])
        request["body"] = self.damage(json.dumps(body, ensure_ascii=self.chance(.5)))

    def quote_request(self, request, alias):
        rng = self.rng
        tokens = lambda: rng.choice([0, 1, 1000, rng.randrange(10**7), 2**53 - 1])
        body = {"model": alias, "input_tokens": tokens(), "output_tokens": tokens()}
        for name in ("cache_read_input_tokens", "cache_creation_input_tokens"):
            if self.chance(.3):
                body[name] = rng.randint(0, body["input_tokens"] // rng.choice([1, 2, 3]))
        if self.chance(.12):
            body[rng.choice(list(body) + ["zq"])] = rng.choice([-1, 1.0, "1", None, True, 2**53, 10**30, "", "x" * 513])
        if self.chance(.05):
            del body[rng.choice(list(body))]
        request["body"] = self.damage(json.dumps(body))
        if self.chance(.02):
            request["body"] += " " * rng.choice([16384 - len(request["body"]), 16384])

    def damage(self, text):
        if self.chance(.92):
            return text
        return self.rng.choice([text[:-1], "[]", "", "null", text.replace("{", '{"model":"a",', 1), text + "x", '{"model":1e999}', "[" * 2000, '{"model":"\\ud800"}'])


OPERATIONS = {
    "list": ("GET", "/v1/models"), "retrieve": ("GET", "/v1/models/"), "params": ("GET", "/v1/utils/supported_openai_params"),
    "info": ("GET", "/v1/model/info"), "group": ("GET", "/v1/model_group/info"), "key": ("GET", "/v1/key/info"),
    "usage": ("GET", "/v1/usage/self"), "count": ("POST", "/v1/utils/token_counter"), "quote": ("POST", "/v1/cost/estimate"),
}


async def call(app, request, token):
    method, path = OPERATIONS[request["op"]]
    path += request["alias"]
    headers = [(b"host", b"x"), (b"authorization", b"Bearer " + token)]
    if request["anthropic"]:
        headers.append((b"anthropic-version", b"2023-06-01"))
    scope = {
        "type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1", "method": method, "scheme": "http", "path": path, "root_path": "",
        "raw_path": quote(path).encode(), "query_string": request["query"].encode(), "headers": headers, "server": ("x", 80), "client": ("y", 1),
        "state": {},
    }
    sent, body = [], request["body"].encode()

    async def receive():
        return {"type": "http.request", "body": body, "more_body": False}

    async def send(message):
        sent.append(message)

    await app(scope, receive, send)
    names = (b"cache-control", b"retry-after", b"content-type", b"www-authenticate")
    return {
        "status": sent[0]["status"], "body": b"".join(m.get("body", b"") for m in sent[1:]).decode(),
        "headers": sorted([k.decode(), v.decode()] for k, v in sent[0]["headers"] if k in names),
    }


def main():
    count, seed, folder = int(sys.argv[1]), sys.argv[2], Path(sys.argv[3])
    budget_policy.provision_budget_db(folder / "budget.db")
    access = {}
    groups = []
    snapshots = {}

    class Registry:
        def lookup(self, digest):
            return access["now"] if digest == sha256(b"key").digest() else None

    class Groups(standalone.DeploymentGroups):
        def __init__(self, *args):
            super().__init__(*args)
            groups[:] = [self]

    def reader(path, limits, *, ledger_id):
        async def read(client):
            return snapshots["now"] if client in limits else None
        return read

    standalone.DeploymentGroups = Groups
    budget_policy.self_usage_reader = reader
    token_counter.offline_tokenizer.load_tokenizers = lambda directory: None
    token_counter.TokenCounter._count = lambda self, body, model: 7
    loop = asyncio.new_event_loop()
    for number in range(count):
        rng = random.Random(f"{seed}:{number}")
        setup = Setup(rng, folder, number)
        setup.build()
        keys = Registry() if setup.managed else None
        line = {"env": setup.env, "external": setup.managed, "error": None, "cooling": [], "requests": []}
        try:
            app = standalone.from_environment(environ=setup.env, client_keys=keys)
        except Exception as error:
            line["error"] = f"{type(error).__name__}: {error}"
            print(json.dumps(line))
            continue
        for alias, tags in groups[0]._pools.items():
            for tag, group in tags.items():
                if rng.random() < .5:
                    group.selector._until = [inf] * len(group.targets)
                if group.selector.all_cooling():
                    line["cooling"].append([alias, tag])
        for request in setup.requests(app):
            if setup.managed:
                operations = request["operations"]
                access["now"] = ClientAccess(
                    request["client"], frozenset(request["models"]), None if operations is None else frozenset(operations),
                )
            big = lambda: rng.choice([0, 5, rng.randrange(10**12), 2**64, 10**30])
            balance = {period: (big(), big(), big()) for period in rng.choice([["daily"], ["monthly"], ["daily", "monthly"]])}
            snapshots["now"] = {p: BudgetSnapshot(c, s, h, c - s - h) for p, (c, s, h) in balance.items()}
            request["balance"] = [[p, str(c), str(s), str(h)] for p, (c, s, h) in balance.items()]
            request["answer"] = loop.run_until_complete(call(app, request, b"key" if setup.managed else b"shared"))
            line["requests"].append(request)
        print(json.dumps(line))


if __name__ == "__main__":
    main()
