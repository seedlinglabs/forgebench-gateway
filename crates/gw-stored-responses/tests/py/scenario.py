"""Random clients, requests, provider replies and accidents. The seed decides everything."""

import copy as copier
import json
import random
from hashlib import sha256

from common import KEYS, LEDGER_KEY, PROVIDER_KEY

TOOL = {"type": "function", "name": "lookup", "description": "Find a city", "strict": True, "parameters": {
    "type": "object", "properties": {"city": {"type": "string", "description": "Name"}, "days": {"type": "integer"}},
    "required": ["city", "days"], "additionalProperties": False}}
LOOSE = {"type": "function", "name": "count", "strict": False, "parameters": {
    "type": "object", "properties": {"n": {"type": "number"}, "ok": {"type": "boolean"}}}}
MODELS = {"mini": "gpt-4.1-mini", "five": "gpt-5-mini", "plain": "gpt-4.1", "tooled": "gpt-4.1"}
WORDS = ["Hello", "How are you?", "Größe 12 — ok", "日本語のテキスト", "a\nb\tc", "\U0001f600 emoji", "x" * 300,
         "quote \" and \\ slash", "resp1 msg2", "the end."]
SECRETS = ["sk-abcdefgh1234", "Bearer abcdefgh1234", PROVIDER_KEY, "resp_abc123", "hours_left", "call_me", "msg_x",
           LEDGER_KEY, "client-key-one", "AIza" + "b" * 24]
BAD = [None, True, False, 0, -1, 1.5, "", "x", [], {}, [None], {"type": "text"}, 10**30, "auto", "disabled", "default"]


def text(r, secret=0.06):
    words = " ".join(r.choice(WORDS) for _ in range(r.randint(1, 3)))
    return f"{words} {r.choice(SECRETS)} tail" if r.random() < secret else words


def tweak(r, value, depth=0):
    """Change one thing somewhere in a JSON value."""
    value = copier.deepcopy(value)
    spots = []

    def walk(node):
        if isinstance(node, dict):
            spots.extend((node, k) for k in node)
            spots.append((node, None))
            for child in node.values():
                walk(child)
        elif isinstance(node, list):
            spots.extend((node, i) for i in range(len(node)))
            for child in node:
                walk(child)
    walk(value)
    node, at = r.choice(spots)
    kind = r.random()
    if at is None:
        node[r.choice(["extra", "type", "status", "reasoning", "conversation", "pattern", "phase", "id"])] = r.choice(BAD)
    elif kind < 0.35:
        del node[at]
    elif kind < 0.85:
        node[at] = copier.deepcopy(r.choice(BAD))
    elif isinstance(node, list):
        node.append(copier.deepcopy(node[at]))
    else:
        node[at] = [node[at]]
    return value


def request(r):
    if r.random() < 0.4:            # A turn that can be continued.
        return {"model": "mini", "input": text(r, 0.02), "store": True, "max_output_tokens": 100,
                **({"instructions": text(r, 0.02)} if r.random() < 0.3 else {})}
    alias = r.choice(["mini"] * 5 + ["five"] * 3 + ["plain"] * 2 + ["tooled", "ghost"])
    body = {"model": alias, "input": text(r), "store": True, "max_output_tokens": r.choice([16, 40, 100, 2000])}
    if r.random() < 0.3:
        body["instructions"] = text(r)
    if r.random() < 0.35:
        parts = [{"type": "input_text", "text": text(r)} for _ in range(r.choice([1, 1, 2]))]
        body["input"] = [{"role": "user", "content": parts}]
        if r.random() < 0.3:
            body["input"][0]["type"] = "message"
        if r.random() < 0.4:
            body["input"] += [{"role": "assistant", "content": [{"type": "output_text", "text": text(r)}]},
                              {"role": "developer", "content": text(r)}]
    if r.random() < 0.3:
        body["tools"] = r.choice([[TOOL], [LOOSE], [TOOL, LOOSE], []])
        if r.random() < 0.5:
            body["tool_choice"] = r.choice(["auto", "none", "required", {"type": "function", "name": "lookup"}])
        if r.random() < 0.3:
            body["parallel_tool_calls"] = r.choice([True, False])
    for name, choices in (("temperature", [0, 1, 0.5, 2.0, 3]), ("top_p", [0.5, 1, 2]), ("background", [False]),
                          ("text", [{"format": {"type": "text"}}, {"verbosity": "low"}]), ("include", [[]]),
                          ("truncation", ["disabled", "auto"]), ("stream", [False, True]), ("service_tier", ["default", "flex"])):
        if r.random() < 0.05:
            body[name] = r.choice(choices)
    return body


def output(r, body):
    tools = body.get("tools") or []
    items = []
    if r.random() < 0.2:
        items.append({"type": "reasoning", "id": f"rs_{r.randrange(10**9)}", "summary": []})
    calls = [t for t in tools if body.get("tool_choice", "auto") != "none"]
    if calls and (r.random() < 0.6 or body.get("tool_choice") not in (None, "auto")):
        for _ in range(r.choice([1, 1, 2])):
            tool = r.choice(calls)
            args = {"city": text(r, 0.03), "days": r.randint(0, 9)} if tool["name"] == "lookup" else r.choice(
                [{}, {"n": 1.5}, {"n": 2, "ok": True}, {"ok": 1}])
            items.append({"type": "function_call", "id": f"fc_{r.randrange(10**9)}", "status": "completed",
                          "name": tool["name"], "call_id": f"call_{r.randrange(10**9)}", "arguments": json.dumps(args)})
    if not items or r.random() < 0.6 or items[-1]["type"] == "reasoning":
        for _ in range(r.choice([1, 1, 1, 1, 2])):
            parts = [{"type": "output_text", "text": text(r), "annotations": []} for _ in range(r.choice([1, 1, 1, 2]))]
            items.append({"type": "message", "id": f"msg_{r.randrange(10**9)}", "status": "completed",
                          "role": "assistant", "content": parts})
    return items


def created(r, body, upstream):
    """What OpenAI would answer, mostly."""
    model = MODELS.get(body.get("model"), "gpt-4.1") if isinstance(body.get("model"), str) else "gpt-4.1"
    snapshots = {"mini": "gpt-4.1-mini-2025-04-14", "five": "gpt-5-mini-2025-08-07"}
    if r.random() < 0.15:
        model = snapshots.get(body["model"], model) if isinstance(body.get("model"), str) else model
    limit = body.get("max_output_tokens")
    limit = limit if type(limit) is int and 0 < limit < 10**6 else 16
    prompt, done = r.randint(1, 400), r.randint(1, limit)
    cached = r.choice([0, 0, r.randint(0, prompt)])
    data = {
        "id": upstream, "object": "response", "created_at": 1_790_000_000 + r.randrange(1000), "status": "completed",
        "background": False, "error": None, "incomplete_details": None, "instructions": body.get("instructions"),
        "max_output_tokens": body.get("max_output_tokens"), "model": model, "output": output(r, body),
        "parallel_tool_calls": body.get("parallel_tool_calls", True), "previous_response_id": None,
        "reasoning": r.choice([None, None, None, {"effort": None}]), "service_tier": "default", "store": True,
        "temperature": 1.0, "text": {"format": {"type": "text"}}, "tool_choice": body.get("tool_choice", "auto"),
        "tools": body.get("tools", []), "top_p": 1.0, "truncation": "disabled",
        "usage": {"input_tokens": prompt, "input_tokens_details": {"cached_tokens": cached}, "output_tokens": done,
                  "output_tokens_details": {"reasoning_tokens": r.choice([0, 0, 0, r.randint(0, done)])},
                  "total_tokens": prompt + done}, "metadata": {}, "user": None,
    }
    if r.random() < 0.5:
        data["completed_at"] = data["created_at"] + 2
    if r.random() < 0.2:
        data["usage"]["input_tokens_details"]["cache_write_tokens"] = r.choice([0, 0, 5])
    if "tools" not in body and r.random() < 0.75:       # One plain text, so that its turn is kept.
        data.update(model=MODELS.get(body["model"], model), reasoning=None, output=[{
            "type": "message", "id": f"msg_{upstream}", "status": "completed", "role": "assistant",
            "content": [{"type": "output_text", "text": text(r, 0.02), "annotations": []}]}])
        data["usage"]["output_tokens_details"]["reasoning_tokens"] = 0
    if r.random() < 0.07:
        data["status"], data["incomplete_details"] = "incomplete", {"reason": "max_output_tokens"}
        data["output"][-1]["status"] = "incomplete"
    return data


def reply_of(r, data):
    raw = json.dumps(data, ensure_ascii=r.random() < 0.5)
    reply = {"status": 200, "headers": [["content-type", "application/json"]], "body": raw}
    if r.random() < 0.7:
        reply["headers"].append(["x-request-id", r.choice(["req_" + f"{r.getrandbits(128):032x}", "req_1"])])
    if r.random() < 0.5:
        reply["headers"].append(["content-length", str(len(raw.encode()))])
    chance = r.random()
    if chance < 0.03:
        reply["status"] = r.choice([201, 400, 401, 404, 429, 500, 503])
    elif chance < 0.045:
        reply["fail"] = r.choice(["read", "cut"])
    elif chance < 0.055:
        reply["headers"].append(["content-encoding", "gzip"])
    elif chance < 0.065:
        reply["body"] = r.choice([raw[:-3], "[]", "", raw[:-1] + ',"id":"resp_x"}', raw + " x"])
        reply["headers"] = reply["headers"][:1]
    return reply


HEADERS = [["x-stainless-retry-count", "0"], ["x-stainless-retry-count", "1"], ["x_stainless_retry_count", "2"],
           ["idempotency-key", "k"], ["openai-beta", "x"], ["x-api-key", "k"], ["x-litellm-tag", "y"],
           ["openai-thing", "a"], ["openai-thing", "a,b"], ["x-forgebench-model", "m"], ["user-agent", "sdk"],
           ["authorization", "Bearer other"], ["x-forgebench-unknown", "1"]]


class Scenario:
    def __init__(self, seed, ids):
        self.r = random.Random(seed)
        self.ids = ids
        self.live = dict(KEYS)      # bearer now in use -> grants
        self.names = {bearer: bearer for bearer in KEYS}  # original -> now
        self.objects = []           # upstream data of each published handle, by number
        self.owners = []
        self.roots = []             # Those that can perhaps be continued.
        self.upstream = 0
        r = self.r
        self.changes = {}
        if r.random() < 0.25:
            self.changes = {"membership": {"a": "red", "b": "blue", "c": "red", "poor": "blue"},
                            "teams": {"red": {"monthly": 300_000}, "blue": {"daily": 60_000}}}
            if r.random() < 0.6:
                self.changes["team_models"] = {"red": ["mini", "plain"], "blue": ["mini", "five"]}
            if r.random() < 0.3:
                self.changes["team_operations"] = {"red": ["/v1/responses", "/v1/responses/{response_id}"],
                                                   "blue": ["/v1/responses"]}
        if r.random() < 0.12:
            self.changes["limits"] = {"a": {"rpm": 4}, "b": {"tpm": 900}, "poor": {"rpm": 3, "tpm": 5000}}

    def key_sql(self, original):
        """One change of one key, as its administrator could make it at any time."""
        r, key_id = self.r, self.ids[original]
        kind = r.choice(["rotate", "rotate", "block", "unblock", "models", "operations", "expire", "delete", "client"])
        where = f"WHERE key_id='{key_id}'"
        if kind == "rotate":
            new = f"{original}-{r.randrange(10**9)}"
            self.names[original] = new
            return f"UPDATE client_keys SET digest=x'{sha256(new.encode()).hexdigest()}' {where}"
        if kind == "delete" and r.random() < 0.7:
            kind = "block"
        return {
            "block": f"UPDATE client_keys SET blocked=1 {where}", "unblock": f"UPDATE client_keys SET blocked=0 {where}",
            "models": f"UPDATE client_keys SET models='[\"mini\", \"plain\"]' {where}",
            "operations": f"UPDATE client_keys SET operations='[\"/v1/responses\"]' {where}",
            "expire": f"UPDATE client_keys SET expires={r.choice([1, 4_000_000_000])} {where}",
            "delete": f"DELETE FROM client_keys {where}", "client": f"UPDATE client_keys SET client='b' {where}",
        }[kind]

    def ledger_sql(self):
        n = self.r.randrange(3)
        row = f"(SELECT rowid FROM response_objects WHERE state='active' ORDER BY rowid LIMIT 1 OFFSET {n})"
        return self.r.choice([
            f"UPDATE response_objects SET expires=1 WHERE rowid={row}",
            f"DELETE FROM response_objects WHERE rowid={row}",
            f"UPDATE response_objects SET expires=expires+1 WHERE rowid={row}",
            f"UPDATE response_objects SET binding='{'0' * 64}' WHERE rowid={row}",
            f"UPDATE response_objects SET envelope=x'6741414141' WHERE rowid={row}",
            f"UPDATE response_objects SET envelope=(SELECT envelope FROM response_objects WHERE state='active' "
            f"ORDER BY rowid DESC LIMIT 1) WHERE rowid={row}",
        ])

    def handle(self):
        r = self.r
        if not self.objects or r.random() < 0.06:
            return r.choice(["resp_fb_" + "0" * 64, "resp_1", "", "resp_fb_" + "A" * 64, "resp_up_1", "input_tokens"]), None
        n = r.randrange(len(self.objects))
        if r.random() < 0.04:
            return f"@H{n}@".replace("@H", "@h"), None   # One digit is wrong.
        return f"@H{n}@", n

    def bearer(self, n=None):
        r = self.r
        original = self.owners[n] if n is not None and r.random() < 0.85 else r.choice(list(KEYS))
        if original in KEYS and r.random() < 0.97:
            return original, self.names[original]
        return original, original       # The key before its rotation.

    def step(self):
        r = self.r
        kind = r.random()
        if kind < 0.06:
            return {"keys": [self.key_sql(r.choice(list(KEYS)))]}
        if kind < 0.1:
            return {"ledger": [self.ledger_sql()]}
        headers = [r.choice(HEADERS)] if r.random() < 0.06 else []
        query = r.choice(["", "a=1"]) if r.random() < 0.02 else None
        call = {"headers": headers, "query": query}
        if kind < 0.6:
            body, n = request(r), None
            if self.objects and r.random() < 0.45:
                handle, n = self.handle()
                if self.roots and r.random() < 0.8:
                    n = r.choice(self.roots)
                    handle = f"@H{n}@"
                keep = {"max_output_tokens": r.choice([16, 100, 100, 4096, 5000]), "input": text(r, 0.02), "store": True,
                        "model": r.choice(["mini"] * 20 + ["plain", "five"])}
                body = {**({"instructions": text(r)} if r.random() < 0.3 else {}), **keep, "previous_response_id": handle}
            self.last, bearer = self.bearer(n)
            self.root = body["model"] == "mini" and "tools" not in body and "previous_response_id" not in body
            wire = body
            if r.random() < 0.12:
                body = tweak(r, body)
                if not isinstance(body.get("model"), str):
                    body["model"] = "mini"
            self.upstream += 1
            name = f"resp_up_{self.upstream}" if r.random() < 0.97 else r.choice(["resp_fb_1", "resp_up_1", "x", "resp_" + PROVIDER_KEY])
            data = created(r, wire, name)
            self.data = tweak(r, data) if r.random() < 0.12 else data
            raw = json.dumps(body, ensure_ascii=r.random() < 0.5)
            if r.random() < 0.01:
                raw = raw[:-1] + ', "model": "mini"}'
            call.update(method="POST", body=raw, bearer=bearer, reply=reply_of(r, self.data))
        else:
            handle, n = self.handle()
            _, bearer = self.bearer(n)
            data = self.objects[n] if n is not None else created(r, {"model": "mini"}, "resp_up_1")
            method = "DELETE" if r.random() < 0.3 else "GET"
            if method == "DELETE":
                data = {"id": data.get("id") if isinstance(data, dict) else 1, "object": "response.deleted", "deleted": True}
            data = tweak(r, data) if r.random() < 0.12 else data
            call.update(method=method, body="x" if r.random() < 0.01 else "", bearer=bearer, handle=handle,
                        reply=reply_of(r, data))
        if r.random() < 0.05:
            call["reply"]["during"] = {"keys": [self.key_sql(r.choice(list(KEYS)))]} if r.random() < 0.5 else {
                "ledger": [self.ledger_sql()]}
        return {"call": call}

    def published(self):
        if self.root:
            self.roots.append(len(self.objects))
        self.objects.append(self.data)
        self.owners.append(self.last)
