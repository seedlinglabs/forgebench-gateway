"""Generate configurations and record what the Python gateway makes of them.

    python3 oracle.py gen COUNT SEED DIR   writes DIR/cases.jsonl and the files the cases name
    python3 oracle.py run DIR              writes DIR/expected.jsonl

Rust reads the cases between the two steps, so it sees the files before Python opens them.
Every name, key and path that a case configures contains MARK. No message may contain it.
"""

import json
import os
import random
import shutil
import stat
import sys
import types
from contextlib import suppress
from hashlib import sha256
from pathlib import Path

MARK = "zq"
FERNET = ["A" * 40 + MARK + "A=", "B" * 40 + MARK + "A="]
OPENAI = ["gpt-4o-mini", "gpt-4o", "gpt-4.1", "gpt-4.1-mini", "o3", "o1", "gpt-5", "gpt-4", "gpt-5.4-mini",
          "text-embedding-3-small", "text-embedding-3-large", "tts-1", "gpt-4o-search-preview", "zq-custom"]
MODELS = {
    "openai": OPENAI,
    "anthropic": ["claude-sonnet-5", "claude-opus-5-5", "zq-claude"],
    "gemini": ["gemini-2.5-flash", "gemini-2.5-pro", "zq-gem"],
    "vertex": ["gemini-2.5-flash", "claude-opus-5-5", "zai-org/glm-5-maas", "zq-v"],
    "vertex_express": ["gemini-2.5-flash", "zq-nope"],
    "azure": ["zq-dep", "zq.dep_1", "-zq"],
    "azureai": ["zq-foundry"],
    "bedrock": ["zq.claude-v1:0"],
    "bedrock_mantle": ["openai.gpt-5.4", "zq-nope"],
    "groq": ["llama-3.1-8b-instant", "whisper-large-v3", "zq-nope"],
    "mistral": ["mistral-large-2512", "zq-ocr"],
    "together_ai": ["zq/any", "meta-llama/Llama-3.3-70B-Instruct-Turbo"],
    "xai": ["grok-4.6", "zq-nope"],
    "deepseek": ["deepseek-v4-pro"], "cohere": ["zq-embed"], "voyage": ["zq-voyage"], "deepgram": ["zq-nova"],
    "elevenlabs": ["zq-voice"], "openrouter": ["zq/x"], "vultr": ["zq-vultr"], "nvidia": ["z-ai/glm-5.3-flash"],
    "openai_compatible": ["zq-own", "zq own"], "openai_compatible_embeddings": ["zq-emb"],
    "openai_compatible_responses": ["zq-resp", "zq\u200b"], "anthropic_compatible": ["zq-msg"],
    "fireworks_ai": ["zq-fw"], "jina_ai": ["zq-jina"], "deepinfra": ["zq-di"], "zai": ["glm-5"],
    "minimax": ["MiniMax-M3"], "moonshot": ["kimi-k3"], "sarvam": ["sarvam-105b"], "zqfamily": ["zq"],
}
PATHS = [
    "/v1/models", "/v1/chat/completions", "/v1/messages", "/v1/messages/count_tokens", "/v1/responses",
    "/v1/responses/compact", "/v1/responses/input_tokens", "/v1/embeddings", "/v1/audio/speech", "/v1beta/models",
    "/v1beta/models/{model:path}:generateContent",
]
OPTIONAL_PATHS = ["/v1/usage/self", "/v1/key/info", "/v1/files", "/v1/batches", "/v1/responses/{response_id}"]
WEIRD = [
    None, True, False, 0, 1, -1, 1.0, 1.5, 10**15, 2**53, 2**32, 2**64, 2**127, 10**400, -(10**40), "", " ", "zq", "zq\0", "\x1c",
    "*", "zq*", "/zq", [], {}, ["zq"], ["zq", "zq"], [None], {"": 1}, {" ": 1}, {"zq": 1}, {"zq": {}}, {"zq": []},
    {"zq": None}, "external", "0" * 32, float("inf"), float("nan"), "\ud800", "é", "1", 86400, 86401, 3600, 3601, 1e400,
]
STRANGE_TEXT = [
    "", " ", "0", "1", "2", "3", "4", "00", "007", "+5", "-1", "1.5", "1e3", ".5", "5.", "1_0", "1__0", "_1", " 7 ", "٣", "١٢.٥",
    "nan", "inf", "-inf", "1e999", "1e-999", "0x10", "9" * 30, "9" * 5000, "zq", "zq key", "zqé", "zq\t", "\x1c7", "10", "59", "3600",
    "3601", "9999", "10000", "global", "preview", "true", "\u3000", "/zq/dir", "zq/dir",
]
URLS = [
    "redis://zq", "redis://zq:6380/3", "rediss://zquser:zqp%40ss@zq.example:1/0", "unix:///run/zq.sock", "unix:/zq", "redis://zq/",
    "redis://", "redis://:0", "redis://zq:0", "redis://zq:65535", "redis://zq:65536", "redis://zq:x", "redis://zq?db=1",
    "redis://zq/0?", "redis://zq/0#", "redis://zq/0#a", "redis://zq/a", "redis://zq//1", "redis://[::1]:6379/1", "redis://[zq]:1",
    "redis://[::1", "redis://::1]", "redis://[::1]zq", "redis://zq[::1]", "redis://[127.0.0.1]:1", "redis://[v1.zq]", "redis://[vz.q]",
    "redis://[fe80::1%25zq]/", "redis://[::1%]", "redis://[zq]@h", "redis://[::1]@zq", "http://zq", "REDIS://ZQ", "Unix:///zq%20x",
    "unix://zq/sock", "unix://", "redis:zq", "redis:/zq", "//zq", "zq", "redis://zq ", " redis://zq", "redis://zq\n", "redis://\u2100zq",
    "redis://zqé:1", "redis://zq\uff1a1", "redis://a@b@zq", "redis://:zqpw@zq", "redis://zqu@zq", "redis://zq/99999999999999999999999",
    "redis://z%zzq%c3%28", "redis://zq:06379", "redis://zq:٣", "1redis://zq", "re+dis://zq", "redis://zq%2Fx", "rediss://ZQ%Zone",
    "redis://zq/" + "9" * 4400,
]


class Case:
    def __init__(self, rng, folder):
        self.rng = rng
        self.folder = folder
        self.env = {}
        self.models = {}
        self.policy = None
        self.external = False
        self.keys = 0

    def chance(self, p):
        return self.rng.random() < p

    def pick(self, items):
        return self.rng.choice(items)

    def some(self, items, low=0):
        items = list(items)
        return self.rng.sample(items, self.rng.randint(min(low, len(items)), len(items)))

    def key(self):
        self.keys += 1
        return f"{MARK}-secret-{self.keys}-{self.rng.randrange(10**6)}"

    def supply(self, family):
        """Set what one provider needs."""
        customer = {
            "openai_compatible": "OPENAI_COMPATIBLE", "openai_compatible_embeddings": "OPENAI_COMPATIBLE",
            "openai_compatible_responses": "OPENAI_COMPATIBLE", "anthropic_compatible": "ANTHROPIC_COMPATIBLE",
        }.get(family)
        name = f"{customer}_API_KEY" if customer else "VERTEX_ACCESS_TOKEN" if family == "vertex" else f"{family.upper()}_API_KEY"
        self.env.setdefault(name, self.key())
        if customer:
            self.env.setdefault(f"{customer}_HOST", self.pick(["zq.example.com", "ZQ.Example.COM"]))
        for variable, value in self.places(family).values():
            self.env.setdefault(variable, value)

    def places(self, family):
        return {
            "azure": {"resource": ("AZURE_OPENAI_RESOURCE", self.pick(["zq-res", "Zq1"]))},
            "azureai": {"resource": ("AZURE_AI_RESOURCE", "zq-ai")},
            "bedrock": {"region": ("BEDROCK_REGION", self.pick(["us-east-1", "us-gov-west-1", "eu-zq-9"]))},
            "bedrock_mantle": {"region": ("BEDROCK_MANTLE_REGION", self.pick(["us-east-1", "us-gov-zq-west-12"]))},
            "vertex": {
                "project": ("VERTEX_PROJECT", self.pick(["zq-project", "123456"])),
                "location": ("VERTEX_LOCATION", self.pick(["us-central1", "zq-east12", "global"])),
            },
        }.get(family, {})

    def pool(self):
        family = self.pick(["openai", "openai", "anthropic", "azure", "vertex", "bedrock", "gemini", "groq"])
        model = self.pick(MODELS[family][:2])
        strategy = self.pick(["round_robin", "least_busy", "latency_based", "usage_based", "simple_shuffle"])
        route = {"model": f"{family}/{model}", "strategy": strategy, "deployments": []}
        if self.chance(.5):
            route["cooldown_seconds"] = self.pick([0, 1, 30, 3600])
            if route["cooldown_seconds"] and self.chance(.5):
                route["allowed_fails"] = self.pick([0, 3, 100])
        if self.chance(.3):
            route["retry_on_429"] = family in ("openai", "anthropic") and self.chance(.7)
        tagged = self.chance(.3 if self.policy_wanted else .02)
        fields = self.some(["weight", "max_parallel_requests", "rpm", "tpm", "max_input_tokens", "order", "timeout"])
        for _ in range(self.pick([2, 2, 3, 4, 7])):
            name = f"FORGEBENCH_DEPLOYMENT_KEY_{self.keys}"
            self.env[name] = self.key()
            entry = {"key_env": name}
            for field, (_, value) in self.places(family).items():
                entry[field] = value
            for field in fields:
                if self.chance(.7):
                    entry[field] = {
                        "weight": 1 if strategy == "usage_based" else self.rng.randint(1, 1000),
                        "order": self.rng.randint(-3, 5), "timeout": self.pick([1, 0.25, 30, 1e6, 299.5]),
                    }.get(field, self.rng.randint(1, 10**6))
            if strategy == "usage_based":
                entry["rpm"] = self.rng.randint(1, 1000)
            if tagged:
                entry["routing_tag"] = self.pick(["zq-red", "zq-blue"])
            route["deployments"].append(entry)
        return route

    def replicas(self):
        resources = self.rng.sample(["zq-one", "zq-two", "zq3", "zq-four"], self.pick([2, 2, 3]))
        for resource in resources:
            self.env.setdefault("AZURE_API_KEY_" + resource.upper().replace("-", "_"), self.key())
        self.env["FORGEBENCH_GATEWAY_MAX_ATTEMPTS"] = "3"
        return [f"azure/{resource}/zq-dep" for resource in resources]

    def route(self, alias):
        kind = self.rng.random()
        if kind < .1:
            self.models[alias] = self.replicas()
        elif kind < .3:
            self.models[alias] = self.pool()
        else:
            family = "openai" if self.chance(.4) else self.pick(list(MODELS)[:-1] if self.chance(.98) else ["zqfamily"])
            valid = [m for m in MODELS[family] if m not in ("zq-nope", "-zq", "zq own", "zq\u200b")] or MODELS[family]
            model = self.pick(valid if self.chance(.97) else MODELS[family])
            self.supply(family)
            self.models[alias] = f"{family}/{model}"

    def environment(self):
        aliases = ["zq-chat", "zq-embed", "zq fast", "ZQ/é", "zq-😀", "zq-b", "zq-a"]
        for alias in self.rng.sample(aliases, self.rng.randint(1, 5)):
            self.route(alias)
        optional = {
            "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S": ["30", "0.5", "1e3", "1_000", " 60 ", "1e300"],
            "FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S": ["5", "2.5", "1e-9"],
            "FORGEBENCH_GATEWAY_RPM": ["5", "0010"], "FORGEBENCH_GATEWAY_TPM": ["1000"],
            "FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES": ["0", "1"], "FORGEBENCH_GATEWAY_LITELLM_CORRELATION": ["0", "1"],
            "FORGEBENCH_GATEWAY_METRICS_TOKEN": [self.key()], "FORGEBENCH_GATEWAY_HTTP_TRANSPORT": ["httpx", "aiohttp"],
            "FORGEBENCH_GATEWAY_JSON_DECODER": ["stdlib", "msgspec", "native"],
            "FORGEBENCH_GATEWAY_REQUEST_ENGINE": ["python", "native"], "FORGEBENCH_GATEWAY_TOKENIZER_DIR": ["/zq/words"],
            "FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION": ["v1", "preview", "latest"],
            "FORGEBENCH_GATEWAY_MAX_ATTEMPTS": ["1", "2", "3"],
            "VOICE_MAX_UPLOAD_BYTES": ["1000", "zq"], "GATEWAY_RESPONSE_CONTRACT": ["enforce", "off", "observe", "zq"],
        }
        for name, values in optional.items():
            if self.chance(.12) and not (self.policy_wanted and name.endswith(("_RPM", "_TPM")) and self.chance(.8)):
                self.env.setdefault(name, self.pick(values))
        if not self.policy_wanted and self.chance(.15):
            self.env["FORGEBENCH_BATCH_API_KEY"] = self.key()
            if self.chance(.3):
                self.env["BATCH_FILE_MAX_BYTES"] = self.pick(["1000", " 1_000 ", "0", "zq"])
                self.env["BATCH_MAX_LINES"] = self.pick(["5", "+5", "-5"])

    def managed(self):
        """A policy that Python accepts, before any mutation."""
        rng, folder = self.rng, self.folder
        clients = [f"zq-client-{i}" for i in range(rng.randint(1, 4))]
        teams = [f"zq-team-{i}" for i in range(rng.randint(1, 3))]
        aliases = list(self.models)
        limit = lambda: {k: rng.randint(1, 10**6) for k in self.some(["rpm", "tpm"], 1)}
        policy = self.policy = {"version": 1}
        if self.chance(.1):
            policy["key_source"], self.external = "external", True
        else:
            policy["key_db"] = f"{folder}/state/keys.db"
        shared = self.chance(.3)
        use_teams = self.chance(.6)
        budgets = self.chance(.5)
        members = {c: self.pick(teams) for c in clients}
        in_use = sorted(set(members.values()))
        tagged = [a for a, r in self.models.items() if isinstance(r, dict) and "routing_tag" in r["deployments"][0]]
        need_team = bool(tagged)
        if tagged:
            use_teams = True
        if use_teams:
            settings = self.some(["models", "operations", "limits", "concurrency"], 0 if (need_team or budgets) else 1)
            if tagged:
                policy["team_deployment_tags"] = {
                    team: {a: self.pick(self.models[a]["deployments"])["routing_tag"] for a in self.some(tagged)} for team in in_use
                }
            if "models" in settings:
                policy["team_models"] = {t: self.some(aliases) for t in teams}
            if "operations" in settings:
                policy["team_operations"] = {t: self.some(PATHS) for t in teams}
            if "limits" in settings:
                policy["team_limits"] = {t: limit() for t in teams}
                if self.chance(.5):
                    policy["team_model_limits"] = {self.pick(teams): {self.pick(aliases): limit()}}
            if "concurrency" in settings:
                policy["team_concurrency"] = {t: rng.randint(1, 50) for t in teams}
            if settings or tagged:
                policy["client_teams"] = members
        if self.chance(.4):
            policy["client_limits"] = {c: limit() for c in clients}
            if self.chance(.5):
                policy["client_model_limits"] = {self.pick(clients): {self.pick(aliases): limit()}}
        if self.chance(.3):
            policy["client_concurrency"] = {c: rng.randint(1, 50) for c in clients}
        if self.chance(.2):
            policy["self_key_info"] = self.chance(.8)
        for cache in ("chat_cache", "embedding_cache"):
            if self.chance(.2):
                policy[cache] = {"ttl_seconds": self.pick([1, 60, 86400])}
                for field, value in (("max_entries", 5), ("max_bytes", 1000), ("coalesce", True)):
                    if self.chance(.3):
                        policy[cache][field] = value
        minutes = "client_limits" in policy or "team_limits" in policy
        slots = "client_concurrency" in policy or "team_concurrency" in policy
        valkey = False
        if minutes and self.chance(.5):
            if shared:
                policy["valkey_limits_namespace"], valkey = "zq:minutes", True
            else:
                policy["client_limits_db"] = f"{folder}/state/minutes.db"
        if slots and self.chance(.5):
            if shared:
                policy["valkey_concurrency_namespace"], valkey = "zq.slots", True
            else:
                policy["client_concurrency_dir"] = f"{folder}/slots"
        if self.chance(.3):
            if shared:
                policy["valkey_idempotency_namespace"], valkey = "zq-replay", True
                if self.chance(.5):
                    policy["valkey_idempotency_max_entries"] = self.pick([1, 5000, 2**32 - 1])
                if self.chance(.5):
                    policy["valkey_idempotency_max_replay_bytes"] = self.pick([1, 2**53 - 1])
            else:
                policy["idempotency_db"] = f"{folder}/state/replay.db"
        if budgets:
            self.budgets(policy, clients, teams, members, use_teams, shared)
            valkey |= shared
        if valkey:
            name = "FORGEBENCH_GATEWAY_VALKEY_URL"
            if self.chance(.1):
                name = "FORGEBENCH_GATEWAY_BUDGET_URL"
            self.env[name] = self.pick(URLS[:5] if self.chance(.7) else URLS)
            if self.chance(.4):
                policy["valkey_pipeline"] = self.chance(.7)
        self.tools(policy, aliases)

    def budgets(self, policy, clients, teams, members, use_teams, shared):
        rng = self.rng
        caps = lambda: {k: rng.randint(0, 10**12) for k in self.some(["daily", "monthly"], 1)}
        if use_teams and self.chance(.6):
            policy["team_budgets"] = {t: caps() for t in teams}
            policy["client_teams"] = members
        if "team_budgets" not in policy or self.chance(.6):
            policy["client_budgets"] = {c: caps() for c in self.some(clients, 1)}
            if self.chance(.3):
                policy["self_usage_clients"] = self.some(policy["client_budgets"])
        prices = policy["model_prices"] = {}
        for route in self.models.values():
            text = route["model"] if isinstance(route, dict) else route[0] if isinstance(route, list) else route
            family, _, model = text.partition("/")
            for name in [model, model + "-2025-01-02"] if self.chance(.3) else [model]:
                entry = prices.setdefault(family, {}).setdefault(name, {})
                entry["text"] = {"input_per_token": 15, "output_per_token": 60}
                if self.chance(.2):
                    entry["text"]["reserve_max_output"] = self.chance(.5)
                if self.chance(.2):
                    entry["text"]["max_output_tokens"] = rng.choice((1, 128000, 2**53 - 1, 2**53, 0, -1, None, True, 1.0, "9"))
                if self.chance(.1):
                    entry["text"]["web_search_per_call"] = rng.choice((0, 5, 10**12, -1, None, True, 1.5))
                if self.chance(.1):
                    entry["text"]["max_web_searches"] = rng.choice((1, 1000, 1001, 0, True, None, 3.0))
                if self.chance(.1):
                    entry["reserve_max_output"] = rng.choice((True, False, False, None, 1))
                if self.chance(.3):
                    entry["embeddings_input_per_token"] = rng.randint(0, 9)
                if family == "openai" and self.chance(.2):
                    entry["speech_per_character"] = rng.randint(0, 9)
                if self.chance(.1) and len(entry) > 1:
                    del entry["text"]
        if self.chance(.4):
            policy["cost_estimate_units_per_usd"] = 10 ** rng.randint(0, 18)
            if self.chance(.6):
                policy["response_cost_header"] = self.chance(.8)
        if shared:
            policy["valkey_budget_namespace"] = "zq_budget"
            for flag in ("valkey_stream_request_ids", "valkey_budget_allowances"):
                if self.chance(.2):
                    policy[flag] = self.chance(.7)
            return
        policy["budget_db"] = f"{self.folder}/state/budget.db"
        self.ledger = self.chance(.5)
        if not self.ledger:
            return
        policy["budget_ledger_id"] = "LEDGER"
        direct = {a: r.partition("/")[2] for a, r in self.models.items() if isinstance(r, str) and r.startswith("openai/")}
        if "key_db" not in policy:
            return
        text = [a for a, m in direct.items() if m in ("gpt-4o-mini", "gpt-4.1", "gpt-4.1-mini", "gpt-5", "gpt-5.4-mini")]
        if text and self.chance(.6):
            policy["stored_responses"] = {}
            for alias in self.some(text, 1):
                item = policy["stored_responses"][alias] = {"cached_input_per_token": rng.randint(0, 9)}
                snapshot = direct[alias] + "-2025-01-02"
                if snapshot in prices["openai"] and self.chance(.8):
                    item["snapshots"] = [snapshot]
                if self.chance(.3):
                    item["retain_encrypted_text"] = self.chance(.7)
            self.env["FORGEBENCH_STORED_RESPONSES_KEY"] = FERNET[0]
        kinds = {a: "embeddings" if "embedding" in m else "chat" for a, m in direct.items()
                 if m in ("gpt-4.1", "gpt-4.1-mini", "gpt-4o", "gpt-4o-mini", "text-embedding-3-small")}
        if kinds and self.chance(.6):
            policy["managed_batches"] = {a: kinds[a] for a in self.some(kinds, 1)}
            self.env["FORGEBENCH_BATCH_STORAGE_KEY"] = FERNET[1]
            if self.chance(.3):
                self.env["FORGEBENCH_BATCH_POLL_SECONDS"] = self.pick(["0", "10", "9", "3600", "3601", "060"])
            if self.chance(.3):
                self.env["BATCH_MAX_LINES"] = self.pick(["10", "5000"])

    def tools(self, policy, aliases):
        def families(alias):
            route = self.models[alias]
            text = route["model"] if isinstance(route, dict) else route[0] if isinstance(route, list) else route
            return text.partition("/")[0]

        capable = [a for a in aliases if families(a) in ("openai", "anthropic", "gemini", "azure", "openai_compatible")]
        if capable and self.chance(.35):
            chosen = self.some(capable, 1)
            policy["tool_allowlists"] = {a: self.some(["zq_find", "zq-send", "ZQ"]) for a in chosen}
            streams = [a for a in chosen if families(a) in ("azure", "openai_compatible") or self.chance(.4)]
            streams = [a for a in streams if families(a) != "anthropic"]
            if streams:
                policy["checked_chat_streams"] = streams
            native = [a for a in chosen if families(a) == "anthropic"]
            if native and self.chance(.6):
                policy["checked_messages"] = native
        chat = [a for a in aliases if families(a) == "openai"]
        if chat and self.chance(.2):
            policy["messages_via_chat"] = self.some(chat, 1)

    # Mutations

    def places_in(self, value, found):
        """Every (container, key) below value."""
        items = value.items() if isinstance(value, dict) else enumerate(value) if isinstance(value, list) else ()
        for key, item in items:
            found.append((value, key))
            self.places_in(item, found)
        return found

    def mutate(self, document):
        found = self.places_in(document, [])
        if not found:
            return
        container, key = self.pick(found)
        action = self.rng.random()
        if action < .45:
            container[key] = self.pick(WEIRD)
        elif action < .6:
            del container[key]
        elif action < .7 and isinstance(container, list):
            container.append(container[key])
        elif action < .8 and isinstance(container, dict):
            container[self.pick(["zq", "", " ", "zq\0", "extra", "\ud800", "zq*"])] = container.pop(key)
        elif action < .9 and isinstance(container, dict):
            other, name = self.pick(found)
            container[key] = json.loads(json.dumps(other[name]))
        elif isinstance(container[key], str):
            text = container[key]
            at = self.rng.randrange(len(text) + 1)
            container[key] = text[:at] + self.pick(["", " ", "é", "/", "-", ".", "\n", "x" * 60]) + text[at + self.pick([0, 1]):]
        else:
            container[key] = [container[key]]

    def add_field(self):
        """A policy setting whose requirements are probably not met."""
        folder = self.folder
        name, value = self.pick([
            ("client_limits_db", f"{folder}/state/minutes.db"), ("client_concurrency_dir", f"{folder}/slots"),
            ("idempotency_db", f"{folder}/state/replay.db"), ("budget_db", f"{folder}/state/budget.db"),
            ("budget_ledger_id", "0" * 32), ("valkey_limits_namespace", "zq"), ("valkey_budget_namespace", "zq"),
            ("valkey_concurrency_namespace", "zq"), ("valkey_idempotency_namespace", "zq"), ("valkey_idempotency_max_entries", 5),
            ("valkey_stream_request_ids", True), ("valkey_pipeline", self.pick([True, False, 1, None])), ("client_teams", {"zq-client-0": "zq-team-0"}), ("team_models", {"zq-team-0": []}),
            ("team_operations", {"zq-team-0": [self.pick(PATHS + OPTIONAL_PATHS + ["/zq"])]}), ("team_limits", {}),
            ("client_limits", {}), ("client_concurrency", {}), ("team_deployment_tags", {}), ("self_usage_clients", []),
            ("response_cost_header", True), ("cost_estimate_units_per_usd", 100), ("stored_responses", {"zq-chat": {"cached_input_per_token": 1}}),
            ("managed_batches", {"zq-chat": "chat"}), ("model_prices", {"openai": {"zq": {"speech_per_character": 1}}}),
            ("key_source", "external"), ("tool_allowlists", {}), ("client_budgets", {"zq-client-0": {"daily": 2**60}}),
        ])
        self.policy[name] = value

    def near_miss(self):
        """Mistakes that a random change rarely makes."""
        policy = self.policy if self.policy is not None else {}
        aliases = list(self.models) or ["zq-chat"]
        pools = [r for r in self.models.values() if isinstance(r, dict) and r.get("deployments")]
        stored = [i for i in (policy.get("stored_responses") or {}).values() if isinstance(i, dict)]
        options = [
            lambda: policy.update(checked_messages=[self.pick(aliases)]), lambda: policy.pop("tool_allowlists", None),
            lambda: self.env.update(OPENAI_API_KEY=self.pick(FERNET)),
            lambda: self.env.update(FORGEBENCH_GATEWAY_METRICS_TOKEN=self.pick(FERNET)),
            lambda: self.env.update(FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION=self.pick(["2025-01-01", "", "V1"])),
        ]
        if pools:
            pool = self.pick(pools)
            options += 2 * [
                lambda: pool.update(retry_on_429=True), lambda: pool["deployments"][-1].update(weight=self.pick([1, 2])),
                lambda: pool.update(strategy="usage_based"), lambda: pool["deployments"][0].update(order=self.pick([10**40, "zq"])),
                lambda: pool["deployments"][0].update(routing_tag="zq-red"),
            ]
        if stored:
            item = self.pick(stored)
            options += 4 * [
                lambda: item.update(retain_encrypted_text=self.pick([True, 1, None])),
                lambda: item.update(snapshots=self.pick([["zq"], ["zq", "zq"], "zq", [1], ["gpt-4.1-2025-01-02"], []])),
                lambda: self.env.update(FORGEBENCH_BATCH_STORAGE_KEY=FERNET[0]),
            ]
        self.pick(options)()

    def paths(self):
        """Damage to the files a policy names."""
        state = self.folder / "state"
        found = [f for f in ("key_db", "client_limits_db", "idempotency_db", "budget_db") if isinstance(self.policy.get(f), str)]
        if not found:
            return
        field, other = self.pick(found), self.pick(found)
        action = self.rng.randrange(13)
        path = Path(self.policy[field])
        if action == 0:
            self.policy[field] = self.policy[other]
        elif action == 1:
            (self.folder / "link").symlink_to(state)
            self.policy[field] = f"{self.folder}/link/{path.name}"
        elif action == 2:
            os.chmod(state, 0o755)
        elif action == 3 and path.exists():
            os.chmod(path, 0o644)
        elif action == 4:
            path.unlink(missing_ok=True)
            path.mkdir()
        elif action == 5 and Path(self.policy[other]).exists() and not path.exists():
            os.link(self.policy[other], path)
        elif action == 6:
            path.unlink(missing_ok=True)
            path.symlink_to(self.pick([state / "keys.db", state / "nowhere", path]))
        elif action == 7:
            self.policy[field] = self.pick([f"{state}/../state/./{path.name}", f"{state}//{path.name}/", "zq/relative.db", f"{state}/none/x.db"])
        elif action == 8:
            base = self.policy.get("budget_db") or self.policy[other]
            self.policy[field] = base + self.pick(["-wal", "-shm", "-journal", ".ledger-id", ".ledger-id-wal"])
        elif action == 9:
            self.policy[field] = str(self.folder / "policy.json")
        elif action == 10:
            path.unlink(missing_ok=True)
        elif action == 11:
            path.unlink(missing_ok=True)
            path.write_bytes(b"")
            os.chmod(path, 0o640)
        else:
            shutil.rmtree(self.folder / "slots")
            if self.chance(.5):
                (self.folder / "slots").mkdir(mode=0o750)

    def damage(self, text):
        at = self.rng.randrange(len(text) + 1)
        return self.pick([
            lambda: text[:at] + text[at + 1:], lambda: text[:at],
            lambda: text[:at] + self.pick(list('{}[],:"\\\n 0-1.eNI') + ["\\u12", "\\ud83d\\u00zz", "\ufeff", "\\x", "\t", "//"]) + text[at:],
            lambda: text + " x", lambda: "\ufeff" + text, lambda: text.replace(",", ",,", 1), lambda: text.replace("}", ",}", 1),
            lambda: text.replace("{", '{"zq": 1, "zq": 2, ', 1), lambda: "[" * 300 + text, lambda: text.replace(": ", ": -", 1),
            lambda: "\n\n  " + text[:at] + "\n" + text[at:], lambda: self.pick(["", "null", "[]", "{}", "1", '"zq"', "NaN", "tru"]),
        ])()


def generate(count, seed, root):
    from forgebench_gateway.gateway_core.budget_policy import provision_budget_db
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys

    template = root / "template"
    template.mkdir(mode=0o700)
    SQLiteClientKeys(template / "keys.db")
    ledger_id = provision_budget_db(template / "budget.db")
    with (root / "cases.jsonl").open("w") as out:
        for number in range(count):
            rng = random.Random(f"{seed}:{number}")
            folder = root / f"zq{number}"
            (folder / "state").mkdir(parents=True, mode=0o700)
            os.chmod(folder, 0o700)
            (folder / "slots").mkdir(mode=0o700)
            case = Case(rng, folder)
            case.policy_wanted = rng.random() < .75
            case.ledger = False
            case.environment()
            if case.policy_wanted:
                case.managed()
                shutil.copy(template / "keys.db", folder / "state/keys.db")
                os.chmod(folder / "state/keys.db", 0o600)
                if case.ledger:
                    for name in ("budget.db", "budget.db.ledger-id"):
                        shutil.copy(template / name, folder / "state" / name)
                        os.chmod(folder / "state" / name, 0o600)
                    case.policy["budget_ledger_id"] = ledger_id
            else:
                case.env["FORGEBENCH_GATEWAY_TOKEN"] = case.key()
            aliases = list(case.models)
            clients = [f"zq-client-{i}" for i in range(4)]
            if rng.random() < .1:
                case.near_miss()
            # About half of the cases stay as they are.
            for _ in range(rng.choice([0, 0, 0, 0, 1, 1, 1, 2])):
                what = rng.random()
                if case.policy is not None and what < .4:
                    case.mutate(case.policy)
                elif case.policy is not None and what < .5:
                    case.add_field()
                elif case.policy is not None and what < .6:
                    with suppress(OSError):  # An earlier mutation can leave a path that no file can have.
                        case.paths()
                elif what < .8:
                    case.mutate(case.models)
                else:
                    name = rng.choice(list(case.env) + [
                        "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S", "FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S", "FORGEBENCH_GATEWAY_RPM",
                        "FORGEBENCH_GATEWAY_TPM", "FORGEBENCH_GATEWAY_MAX_ATTEMPTS", "FORGEBENCH_GATEWAY_TOKEN",
                        "FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES", "FORGEBENCH_GATEWAY_REQUEST_ENGINE", "FORGEBENCH_GATEWAY_JSON_DECODER",
                        "FORGEBENCH_BATCH_API_KEY", "FORGEBENCH_GATEWAY_METRICS_TOKEN",
                    ])
                    action = rng.random()
                    if action < .3:
                        case.env.pop(name, None)
                    elif action < .6 and case.env:
                        case.env[name] = rng.choice(list(case.env.values()))
                    else:
                        case.env[name] = rng.choice(URLS if name.endswith("_URL") else STRANGE_TEXT)
            text = json.dumps(case.models, ensure_ascii=rng.random() < .5)
            if rng.random() < .06:
                text = case.damage(text)
            if rng.random() < .99:
                case.env["FORGEBENCH_GATEWAY_MODELS"] = text
            if case.policy is not None:
                text = json.dumps(case.policy, ensure_ascii=rng.random() < .5, indent=rng.choice([None, 2]))
                if rng.random() < .06:
                    text = case.damage(text)
                path = folder / "policy.json"
                path.write_bytes(text.encode("utf-8", "surrogatepass"))
                case.env.setdefault("FORGEBENCH_GATEWAY_POLICY", str(path))
                if rng.random() < .02:
                    case.env["FORGEBENCH_GATEWAY_POLICY"] = rng.choice([
                        "", "zq.json", str(folder), str(folder / "none"), "/dev/null", str(path) + "/", f"{folder}/../{folder.name}/policy.json",
                    ])
            if case.env.get("FORGEBENCH_GATEWAY_HTTP_TRANSPORT") != "aiohttp" and rng.random() < .1:
                case.env[rng.choice(["HTTP_PROXY", "https_proxy", "ALL_PROXY", "no_proxy"])] = rng.choice(["http://zq:1", ""])
            # Rust can't hold these, and no environment can either.
            env = {k: v.replace("\0", "").encode("utf-8", "replace").decode() for k, v in case.env.items()}
            if rng.random() < .01:
                case.external = not case.external
            checks = [
                {
                    "client": rng.choice([None, *clients]), "models": case.some(aliases),
                    "operations": rng.choice([None, case.some(PATHS + OPTIONAL_PATHS)]),
                    "path": rng.choice(PATHS + OPTIONAL_PATHS), "alias": rng.choice([*aliases, "zq-unknown"]),
                }
                for _ in range(20)
            ]
            print(json.dumps({"env": env, "external": case.external, "checks": checks}), file=out)


# Python's side


def stub_optional_packages():
    """The test image lacks these packages. None decides what a configuration means."""
    fernet = types.ModuleType("cryptography.fernet")

    class Fernet:
        def __init__(self, key):
            from base64 import urlsafe_b64decode

            if len(urlsafe_b64decode(key)) != 32:
                raise ValueError("Fernet key must be 32 url-safe base64-encoded bytes.")

        encrypt = decrypt = staticmethod(lambda data: data)

    fernet.Fernet, fernet.InvalidToken = Fernet, type("InvalidToken", (Exception,), {})
    package = types.ModuleType("cryptography")
    package.fernet = fernet
    accel = types.ModuleType("forgebench_gateway_accel")
    accel.prepare_v1 = accel.decode_v1 = accel.encode_v1 = accel.count_v1 = lambda *args: NotImplemented
    sys.modules.update({"cryptography": package, "cryptography.fernet": fernet, "forgebench_gateway_accel": accel})


class Recorder:
    def __init__(self):
        from forgebench_gateway import standalone, standalone_metrics
        from forgebench_gateway.gateway_core import budget_policy, policy, valkey_policy
        from forgebench_gateway.providers import batch_routes, token_counter
        from unittest.mock import MagicMock

        self.standalone, self.seen = standalone, {}
        standalone_metrics.GatewayMetrics = MagicMock
        token_counter.offline_tokenizer = MagicMock()
        for module, name in [
            (standalone, "load_routes"), (standalone, "AccessPolicy"), (standalone, "AttemptPolicy"), (standalone, "ClientKeyAuth"),
            (standalone, "StandaloneApp"), (standalone, "ConcurrencyLimits"), (standalone, "positive_integer"),
            (policy, "load_policy"), (policy, "_describe_holds"), (budget_policy, "budget_hooks"), (budget_policy, "self_usage_reader"), (valkey_policy, "configure"),
            (valkey_policy, "primary"), (valkey_policy, "ValkeyMinutes"), (valkey_policy, "ValkeySlots"), (valkey_policy, "ValkeyIdempotencyStore"),
            (batch_routes, "install"), (standalone.discovery, "install_key_info"), (standalone.ChatPolicy, "configure"),
            (standalone.LocalEstimates, "configure"),
        ]:
            self.wrap(module, name)

    def wrap(self, owner, name):
        original = getattr(owner, name)
        label = f"{getattr(owner, '__name__', '').rpartition('.')[2]}.{name}"

        class Wrapped:
            def __call__(_, *args, **kwargs):
                result = original(*args, **kwargs)
                self.seen.setdefault(label, []).append((args, kwargs, result))
                return result

            def __getattr__(_, attribute):
                return getattr(original, attribute)

        setattr(owner, name, Wrapped())

    def last(self, label):
        return self.seen.get(label, [(None, None, None)])[-1]

    def run(self, case):
        os.environ.clear()
        os.environ.update(case["env"])
        self.seen.clear()
        keys = types.SimpleNamespace(lookup=lambda digest: None) if case["external"] else None
        try:
            app = self.standalone.from_environment(client_keys=keys)
        except Exception as error:
            return {"error": str(error), "type": type(error).__name__}
        return {"config": self.dump(case["env"], app), "checks": [self.check(c) for c in case["checks"]]}

    def check(self, query):
        from forgebench_gateway.gateway_core.client_keys import ClientAccess

        access = query["client"] and ClientAccess(
            query["client"], frozenset(query["models"]), None if query["operations"] is None else frozenset(query["operations"]),
        )
        policy = self.last("standalone.AccessPolicy")[2]
        return [
            policy.lacks_team(access), policy.operation_refusal(access, query["path"]),
            policy.member_refusal(access, query["path"]), policy.model_allowed(access, query["alias"]),
        ]

    def dump(self, env, app):
        kwargs = self.last("policy.load_policy")[2] or {}
        token, routes = self.last("standalone.load_routes")[2]
        policy = self.last("standalone.AccessPolicy")[2]
        attempts, idle = self.last("standalone.AttemptPolicy")[0][:2]
        tools = self.last("ChatPolicy.configure")[2]
        auth = self.last("standalone.ClientKeyAuth")[1]
        integers = {args[1]: result for args, _, result in self.seen["standalone.positive_integer"]}
        sets = lambda grants: None if grants is None else {k: sorted(v) for k, v in grants.items()}
        bounds = lambda limits: None if limits is None else [[k if isinstance(k, str) else list(k), list(v.bounds)] for k, v in sorted(limits.items())]
        cache = lambda c: None if c is None else [c._ttl, c._capacity, c._max_bytes, c.coalesce]
        app_kwargs = self.last("standalone.StandaloneApp")[1]
        minutes = self.last("valkey_policy.ValkeyMinutes")[0]
        replay = kwargs.get("idempotency_store")
        replay_args = self.last("valkey_policy.ValkeyIdempotencyStore")
        if replay_args[0]:
            replay = ["valkey", replay_args[0][1], replay_args[1].get("max_entries", 10_000), replay_args[1].get("max_replay_bytes", 0)]
        elif replay is not None:
            replay = ["sqlite", str(replay.path)]
        slots = self.last("standalone.ConcurrencyLimits")[1]
        slot_store = self.last("valkey_policy.ValkeySlots")[0]
        key_info = self.last("standalone_discovery.install_key_info")[0]
        return {
            "routes": [[alias, self.route(route)] for alias, route in routes.items()],
            "token": token.decode(),
            "key_db": str(kwargs["client_keys"]._path) if hasattr(kwargs.get("client_keys"), "_path") else None,
            "membership": policy.membership, "models": sets(policy.models), "operations": sets(policy.operations),
            "tagged": {alias: {team: group.tag for team, group in teams.items()} for alias, teams in policy.tagged.items()},
            "reserved": sorted(d.hex() for d in auth["reserved"]) if auth else None,
            "digest_paths": sorted(auth["digest_paths"]) if auth else [],
            "gateway": [integers.get("FORGEBENCH_GATEWAY_RPM"), integers.get("FORGEBENCH_GATEWAY_TPM")],
            "minutes": [
                bounds(kwargs.get(k)) for k in ("client_limits", "client_model_limits", "team_limits", "team_model_limits")
            ] + [str(kwargs["client_limits_db"]) if "client_limits_db" in kwargs else minutes and minutes[1]],
            "slots": [
                slots["clients"], slots["teams"], slots["directory"] and str(slots["directory"]), slot_store and slot_store[1],
            ],
            "replay": replay,
            "valkey": self.valkey(),
            "budget": self.budget(kwargs, env),
            "tools": [sets(tools.tool_rules), sorted(tools.messages_via_chat), sorted(tools.checked_streams), sorted(tools.checked_messages)],
            "caches": [cache(kwargs.get("chat_cache")), cache(kwargs.get("embedding_cache"))],
            "stored": self.stored(kwargs.get("stored_responses")),
            "batches": self.batches(kwargs.get("managed_batches")),
            "shared_batches": self.shared_batches(env),
            "key_info": [key_info is not None, None if not key_info or key_info[5] is None else sorted(key_info[5])],
            "process": [
                attempts, idle and self.seconds(idle), any(m.cls is self.standalone._UnversionedRoutes for m in app.user_middleware),
                app_kwargs["litellm_correlation"], env.get("FORGEBENCH_GATEWAY_METRICS_TOKEN"), env.get("FORGEBENCH_GATEWAY_TOKENIZER_DIR"),
            ],
        }

    def target(self, target):
        return [target.family, target.model, target.key, dict(target.destination), self.seconds(target.timeout)]

    def seconds(self, value):
        """The native range, from one nanosecond to ten years."""
        return min(max(value, 1e-9), 315360000.0)

    def route(self, route):
        if not hasattr(route, "strategy"):
            return {"targets": [self.target(t) for t in (route, *route.replicas)]}
        size = len(route.targets)
        lists = [
            route.weights, route.max_parallel_requests, route.rpm, route.tpm, route.max_input_tokens, route.order, route.routing_tags,
        ]
        return {
            "targets": [self.target(t) for t in route.targets], "strategy": route.strategy, "cooldown": route.cooldown_seconds,
            "allowed_fails": route.allowed_fails, "retry_on_429": route.retry_on_429,
            "lists": [[None] * size if values is None else list(values) for values in lists],
        }

    def valkey(self):
        client = self.last("valkey_policy.primary")[2]
        if client is None:
            return None
        pool = client.connection_pool
        options = pool.connection_kwargs
        return [
            pool.connection_class.__name__, options.get("host"), options.get("port", 6379) if "path" not in options else None,
            options.get("path"), min(options.get("db", 0), 2**64 - 1), options.get("username"), options.get("password"),
        ]

    def window(self, family, model):
        """As strict_holds.possible reads it."""
        from forgebench_gateway.gateway_core import strict_holds

        window = strict_holds._known(family, model)[1] or strict_holds._LARGEST_WINDOW
        return max(window, 1_000_000) if family == "anthropic" else window

    def budget(self, kwargs, env):
        local, shared = self.last("budget_policy.budget_hooks"), self.last("valkey_policy.configure")
        if local[0]:
            (path, clients, teams, members, text, embeddings), options, _ = local
            reader = self.last("budget_policy.self_usage_reader")[0]
            store, visible = [str(path)], sorted(reader[1]) if reader else []
        elif shared[0]:
            (_, namespace, clients, teams, members, text, embeddings, visible), options, _ = shared
            store, visible = [namespace, options["stream_request_ids"], options["allowances"]], sorted(visible)
        else:
            return None
        caps = lambda limits: {name: [c.get("daily"), c.get("monthly")] for name, c in limits.items()}
        quotes = self.last("LocalEstimates.configure")[1]
        return {
            "store": store, "clients": caps(clients), "teams": caps(teams), "members": members, "self_usage": visible,
            "text": [[*k, p.input_per_token, p.output_per_token, p.reserve_max_output, p.max_output_tokens, p.web_search_per_call, p.max_web_searches,
                      self.window(*k)] for k, p in sorted(text.items())],
            "strict_embeddings": sorted(map(list, options["strict_embeddings"])), "holds": sorted(self.last("policy._describe_holds")[2].removeprefix("Budget holds: ").split("; ")),
            "embeddings": [[*k, p] for k, p in sorted(embeddings.items())],
            "speech": [[*k, p] for k, p in sorted(options["speech_prices"].items())],
            "header": kwargs.get("_response_cost_units_per_usd"),
            "quotes": None if quotes["rates"] is None else [
                sorted({10 ** -r.input.as_tuple().exponent for r in quotes["rates"].values()}), sorted(quotes["price_clients"]),
            ],
        }

    def stored(self, managed):
        if managed is None:
            return None
        return {
            alias: [managed._prices["openai", model].input_per_token, cached, managed._prices["openai", model].output_per_token, list(names), retain]
            for alias, (cached, names, retain) in managed._entries.items()
            for model in [dict(self.last("standalone.load_routes")[2][1])[alias].model]
        }

    def batches(self, managed):
        if managed is None:
            return None
        return [managed.poll_seconds, managed.limits.file_max_bytes, managed.limits.max_lines, managed._entries]

    def shared_batches(self, env):
        from forgebench_gateway.providers.batch_limits import BatchLimits

        args = self.last("batch_routes.install")[0]
        if not args:
            return None
        limits = BatchLimits.from_env(env)
        return [args[2], args[3], limits.file_max_bytes, limits.max_lines]


def main():
    stub_optional_packages()
    if sys.argv[1] == "gen":
        generate(int(sys.argv[2]), int(sys.argv[3]), Path(sys.argv[4]))
        return
    root = Path(sys.argv[2])
    recorder = Recorder()
    with (root / "cases.jsonl").open() as cases, (root / "expected.jsonl").open("w") as out:
        for line in cases:
            text = json.dumps(recorder.run(json.loads(line)), ensure_ascii=False)
            # Python accepts a few names with unpaired surrogates. Rust's reader does not.
            print(text.encode("utf-8", "replace").decode(), file=out)


if __name__ == "__main__":
    main()
