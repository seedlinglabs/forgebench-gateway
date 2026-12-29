"""Random requests to both gateways.

usage: routes.py twin|shared SEED ROUNDS [STEPS]
twin    Each language has its own installation. Same answers, same calls to the provider, same rows.
shared  One installation. Each step goes to either language, so each reads what the other wrote.
        At the end the spend is recomputed from the provider's own files.
"""
import ast
import json
import random
import re
import sys
from collections import Counter
from tempfile import TemporaryDirectory

from common import ROUTES, Names, Native, Python, Site, multipart
from provider import BASE, CHAT, EMBED, Provider

KEYS = {"ka": "a", "ka2": "a", "kb": "b", "kc": "c"}
MODELS = {r["alias"]: r for r in ROUTES}
TEXTS = ["hello", "caf\u00e9", "\u4f60\u597d " * 20, "\U0001f600", " ", "a\"\\\n\u2028\x7f", "x" * 900, ""]


def good_row(rng, alias, name):
    if MODELS[alias]["kind"] == "chat":
        messages = [dict(role=rng.choice(["user", "system", "assistant", "developer"]), content=rng.choice(TEXTS))
                    for _ in range(rng.randint(1, 3))]
        body = dict(model=alias, messages=messages)
        body[rng.choice(["max_tokens", "max_completion_tokens"])] = rng.choice([1, 7, 300, 4096])
        if rng.random() < 0.2:
            body["stream"] = False
        url = CHAT
    else:
        body = dict(input=rng.choice([t for t in TEXTS if t.strip()]), model=alias)
        if rng.random() < 0.4:
            body["dimensions"] = rng.choice([1, 8, 1536])
        if rng.random() < 0.4:
            body["encoding_format"] = rng.choice(["float", "base64"])
        url = EMBED
    items = list(body.items())
    rng.shuffle(items)
    row = list(dict(custom_id=name, method="POST", url=url, body=dict(items)).items())
    rng.shuffle(row)
    return dict(row)


BAD = [
    lambda r, rng: r.update(method="GET"),
    lambda r, rng: r.update(url=rng.choice(["/v1/responses", CHAT + "?a", EMBED, CHAT, None])),
    lambda r, rng: r.update(extra=1),
    lambda r, rng: r.pop(rng.choice(list(r))),
    lambda r, rng: r.update(custom_id=rng.choice(["", " ", None, 5, "row-0", "x" * 128, "x" * 129, "\u4f60" * 128])),
    lambda r, rng: r["body"].update(model=rng.choice(["vec", "chat2", "other", None, "gpt-4o"])),
    lambda r, rng: r["body"].update({rng.choice([
        "temperature", "top_p", "tools", "metadata", "user", "stream", "n", "stop", "input", "dimensions",
        "stream_options", "api_key", "source", "trace_id", "max_retries", "response_format", "store", "seed",
        "encoding_format", "max_tokens", "reasoning_effort", "verbosity", "tool_choice", "unknown",
    ]): rng.choice([None, True, False, 0, 1, 1.0, -1, 5000, "a", "", [], {}, [1], ["a"], [[1, 2]], {"a": 1}])}),
    lambda r, rng: r["body"].update(messages=rng.choice([
        [], None, [{}], [1], [dict(role="user")], [dict(role="user", content=None)], [dict(role="tool", content="a")],
        [dict(role="user", content=[dict(type="text", text="a")])], [dict(role="user", content="a", name="b")],
        [dict(role="user", content="a", cache_control=dict(type="ephemeral"))], [dict(role=[], content="a")],
        [dict(content="a", role="developer", name="x")], [dict(role="assistant", content="a", tool_calls=[])],
        [dict(role="assistant", content=None)]])),
]


def file_data(rng):
    alias = rng.choice([*MODELS, "chat"])
    rows = [good_row(rng, alias, f"row-{n}") for n in range(rng.choice([1, 2, 3, 5, 6, 7]))]
    if rng.random() < 0.35:
        rng.choice(BAD)(rng.choice(rows), rng)
    separators = rng.choice([(",", ":"), (", ", ": ")])
    ascii_only = rng.random() < 0.5
    lines = [json.dumps(row, separators=separators, ensure_ascii=ascii_only).encode() for row in rows]
    if rng.random() < 0.08:
        at = rng.randrange(len(lines))
        raw = lines[at]
        lines[at] = rng.choice([
            raw[:-1], raw + b"x", b"", b"[]", raw.replace(b'"model"', b'"model":"a","model"', 1), b"\xff" + raw,
            raw.replace(b"row-", b"\\ud800"), b"\xef\xbb\xbf" + raw, raw.replace(b"{", b'{"a":NaN,', 1), b" " + raw + b"\r",
        ])
    return b"\n".join(lines) + rng.choice([b"", b"\n", b"\n", b"\n\n" if rng.random() < 0.1 else b"\n"])


def mangle(rng):
    """A wrong answer of the provider. The same choice on both sides."""
    kind, value = rng.choice([
        ("id", "batch_Other"), ("id", 5), ("status", "in_progress"), ("status", "validating"), ("status", "odd"),
        ("status", "completed"), ("status", "cancelled"), ("metadata", {}), ("input_file_id", "file-Other"), ("created_at", 5),
        ("created_at", None), ("output_file_id", "file-R1"), ("output_file_id", "file-R3"), ("error_file_id", "file-R2"), ("output_file_id", None),
        ("request_counts", None), ("request_counts", dict(total=1, completed=2, failed=0)), ("usage", {"input_tokens": 9**9}),
        ("usage", {"input_tokens": 10**6, "output_tokens": 1}), ("request_counts", dict(total=0, completed=0, failed=0)),
        ("model", "gpt-4o-mini"), ("bytes", 3), ("purpose", "other"), ("endpoint", "/v1/responses"), ("error", None),
        ("completed_at", 1), ("in_progress_at", BASE + 9), ("object", "x"), ("expires_at", 2.5), ("deleted", False), ("extra", 1),
        ("raw", 500), ("raw", 404), ("raw", 302), ("raw", 201), ("json", b"{"), ("json", b"[]"), ("json", b'{"id":1,"id":2}'),
    ])

    def change(status, answer):
        if kind == "raw":
            return value, answer
        if kind == "json":
            return 200, value
        return status, {**answer, kind: value} if isinstance(answer, dict) else answer

    return change


class World:
    """One installation with its provider, and names that are the same in every world."""

    def __init__(self, root, sides, seed):
        self.site = Site(root)
        self.provider = Provider(seed)
        self.ids = {name: self.site.register(name, client) for name, client in KEYS.items()}
        self.sides = [Side(self.site, self.provider) for Side in sides]
        self.files, self.batches = [], []
        self.names = Names()
        self.owner, self.endpoint, self.key = {}, {}, None

    def close(self):
        for side in self.sides:
            side.close()
        self.provider.close()

    def handle(self, pool, index, key=None):
        """Any known handle. With `key`, mostly the one that key may use, for `self.key`."""
        found = pool[index % len(pool)] if pool else "file-fb-" + "0" * 64
        self.key = self.owner.get(found, key) if index % 5 else key
        return found

    def learn(self, reply, key, endpoint):
        """Remember new handles. Both worlds see them in the same order."""
        status, headers, body = reply
        if status == 200 and headers["content-type"] == "application/json":
            text = body.decode()
            for pool, prefix in ((self.files, "file-fb-"), (self.batches, "batch_fb_")):
                for found in re.findall(prefix + "[0-9a-f]{64}", text):
                    if found not in pool:
                        pool.append(found)
                        self.owner[found] = key
                        self.endpoint[found] = endpoint


def one(method, prefix, pool, suffix, key, n, headers):
    def send(w, s):
        path = prefix + w.handle(getattr(w, pool), n, key) + suffix
        return s.http(method, path, w.key, headers=headers)

    return send


def step(rng):
    """One random action as a function of a world and one of its sides."""
    key, n = rng.choice([*KEYS, "ka", "ka"]), rng.randrange(1000)
    roll = rng.random()
    headers = []
    if rng.random() < 0.04:
        headers = [rng.choice([("x-stainless-retry-count", "0"), ("x-stainless-retry-count", "2"), ("x-model", "a"),
                               ("Idempotency-Key", "a"), ("openai-beta", "a"), ("x-forgebench-x", "a,b"), ("x-other", "a")])]
    if roll < 0.2:
        data = file_data(rng)
        body, header = multipart(data)
        if rng.random() < 0.06:
            body, header = rng.choice([
                multipart(data, purpose=b"vision"), multipart(data, name=b"other"), (body[:-9], header), (b"", header),
                (body, ("content-type", "text/plain")), multipart(b"x" * 20_001), multipart(b"x" * 90_000),
            ])
        embed = EMBED.encode() in data

        def send(w, s):
            w.key, w.endpoint[None] = key, EMBED if embed else CHAT
            return s.http("POST", "/v1/files", key, body, headers=[header, *headers])

        return "upload", send
    if roll < 0.36:
        endpoint, metadata = rng.choice([CHAT, CHAT, EMBED, "/v1/responses"]), rng.choice([None, {}, {"a": "\u00e9"}])
        raw = None
        if rng.random() < 0.15:
            raw = rng.choice([b"", b"{", b"[]", b'{"a":1}', b'{"input_file_id":"FILE","input_file_id":"FILE"}',
                              b'{"input_file_id":"FILE","endpoint":"/v1/chat/completions","completion_window":"1h"}',
                              json.dumps(dict(input_file_id="FILE", endpoint=CHAT, completion_window="24h", metadata=rng.choice([
                                  {"forgebench_batch_intent": "a"}, {"a": 1}, {"": "a"}, {"a" * 65: "a"}, {"a": "b" * 513}, [],
                                  {str(i): "a" for i in range(16)}, {str(i): "a" for i in range(15)}]))).encode()])
        kind = rng.choice(["application/json"] * 9 + ["text/plain"])

        def submit(w, s):
            file = w.handle(w.files[::-1] if n % 3 else w.files, n, key)
            path = w.endpoint.get(file) if n % 7 else endpoint
            body = raw.replace(b"FILE", file.encode()) if raw is not None else json.dumps(dict(
                input_file_id=file, endpoint=path or CHAT, completion_window="24h", metadata=metadata)).encode()
            return s.http("POST", "/v1/batches", w.key, body, headers=[("content-type", kind), *headers])

        return "create", submit
    if roll < 0.48:
        return "batch", one("GET", "/v1/batches/", "batches", "", key, n, headers)
    if roll < 0.53:
        return "cancel", one("POST", "/v1/batches/", "batches", "/cancel", key, n, headers)
    if roll < 0.60:
        return "content", one("GET", "/v1/files/", "files", "/content", key, n, headers)
    if roll < 0.64:
        return "file", one("GET", "/v1/files/", "files", "", key, n, headers)
    if roll < 0.67:
        return "delete", one("DELETE", "/v1/files/", "files", "", key, n, headers)
    if roll < 0.75:
        kind = rng.choice(["files", "batches"])
        parts = [p for p in ("limit=2", "order=asc", "purpose=batch", "purpose=batch_output", "after=AFTER", "limit=0", "x=1",
                             "limit=100", "order=desc", "after=") if rng.random() < 0.15]

        def listing(w, s):
            query = "&".join(parts).replace("AFTER", w.handle(w.files if kind == "files" else w.batches, n, key))
            return s.http("GET", "/v1/" + kind, w.key, query=query, headers=headers)

        return "list", listing
    if roll < 0.85:
        seed = rng.random()

        def advance(w, s):
            if w.provider.jobs:
                name = list(w.provider.jobs)[n % len(w.provider.jobs)]
                if w.provider.jobs[name]["input_file_id"] in w.provider.files:
                    w.provider.advance(name, random.Random(seed))

        return "advance", advance
    if roll < 0.93:
        def poll(w, s):
            w.site.make_due()
            answers = []
            for _ in range(3):
                answer = s.poll()
                answers.append(answer.get("ok", "error"))
            return answers

        return "poll", poll
    if roll < 0.96:
        change = mangle(rng)

        def spoil(w, s):
            w.provider.mangle = change

        return "mangle", spoil
    if roll < 0.98:
        command = rng.choice(["inspect", "release", "refresh", "bind"])

        def reconcile(w, s):
            fields = dict(ledger_id=w.site.ledger_id)
            jobs = w.site.sql("SELECT attempt FROM batch_jobs ORDER BY ordinal")
            if command != "inspect":
                fields["attempt"] = jobs[n % len(jobs)][0] if jobs else "0" * 32
            if command == "bind":
                fields["provider_id"] = list(w.provider.jobs)[n % len(w.provider.jobs)] if w.provider.jobs else "batch_A"
            answer = s.reconcile(command, **fields)
            return answer if "ok" in answer else "error"

        return "reconcile", reconcile
    name, action = rng.choice(["ka2", "kb"]), rng.choice(["block", "restore", "restore", "models", "all"])

    def change_key(w, s):
        from forgebench_gateway.gateway_core.client_keys import ClientAccess
        if action in ("block", "restore"):
            w.site.keys.set_blocked(w.ids[name], action == "block")
        else:
            models = frozenset(MODELS if action == "all" else ["chat", "vec"])
            w.site.keys.update(w.ids[name], ClientAccess(KEYS[name], models))

    return "key", change_key


def shown(reply):
    if isinstance(reply, tuple):
        status, headers, body = reply
        if status in (401, 405) or status == 403 and b"permission_denied" not in body:
            return status, None, None  # Answered before this crate.
        kept = {name: headers.get(name) for name in ("content-type", "cache-control", "x-should-retry", "retry-after")}
        return status, kept, body.decode()
    return reply


def recompute(world):
    """What the provider's files say was used, for every job that is done."""
    site, provider = world.site, world.provider
    rows = {}
    for row in site.dump().splitlines():
        if row.startswith("batch_jobs"):
            cells = ast.literal_eval(row[len("batch_jobs "):])
            job = json.loads(cells[9])[2]
            rows[job["attempt"]] = job
    actual = dict(site.sql("SELECT attempt, actual FROM budget_attempts GROUP BY attempt"))
    assert rows.keys() <= actual.keys(), "every job has its hold"
    assert all(actual[a] == "0" for a in actual.keys() - rows.keys()), "a hold without a job was returned"
    for attempt, job in rows.items():
        if job["phase"] != "done":
            assert actual[attempt] is None, job
            continue
        rates, cost = job["quote"]["rates"], 0
        output = job["snapshot"].get("output_file_id")
        if output in provider.files:
            for row in provider.files[output]["data"].splitlines():
                usage = json.loads(row)["response"]["body"]["usage"]
                cost += usage["prompt_tokens"] * rates["input_per_token"]
                cost += usage.get("completion_tokens", 0) * rates["output_per_token"]
            assert int(actual[attempt]) == cost, (job, cost)
        elif output is None:
            assert actual[attempt] == "0"
    for scope, cap, balance in site.sql("SELECT scope, cap, balance FROM budget_scopes"):
        parts = site.sql("SELECT estimate, actual FROM budget_attempts WHERE scope=?", scope)
        assert int(cap) - int(balance) == sum(int(e if a is None else a) for e, a in parts)
    posts = Counter(path for method, path in provider.calls if (method, path) == ("POST", "/v1/batches"))
    submitted = Counter(job["input_file_id"] for job in provider.jobs.values())
    assert all(n == 1 for n in submitted.values()), "a file was submitted twice"
    assert posts["/v1/batches"] == len(provider.jobs)


def main():
    mode, seed, rounds = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    steps = int(sys.argv[4]) if len(sys.argv) > 4 else 150
    seen, codes, total = Counter(), Counter(), 0
    for number in range(seed, seed + rounds):
        rng = random.Random(number)
        with TemporaryDirectory() as one, TemporaryDirectory() as two:
            if mode == "twin":
                worlds = [World(one, [Native], number), World(two, [Python], number)]
                assert worlds[0].site.schema() == worlds[1].site.schema()
            else:
                worlds = [World(one, [Native, Python], number)]
            for at in range(steps):
                name, act = step(rng)
                side = rng.randrange(2)
                replies = []
                for world in worlds:
                    reply = act(world, world.sides[side % len(world.sides)])
                    if isinstance(reply, tuple):
                        world.learn(reply, world.key, world.endpoint.get(None))
                    replies.append(world.names(repr(shown(reply))))
                where = f"seed {number} step {at} {name}"
                assert len(set(replies)) == 1, where + "\n" + "\n".join(replies)
                if mode == "twin":
                    calls = [w.provider.calls for w in worlds]
                    assert calls[0] == calls[1], (where, calls[0][-4:], calls[1][-4:])
                    if at % 5 == 0 or at == steps - 1:
                        dumps = [Names()(w.site.dump()) for w in worlds]
                        if dumps[0] != dumps[1]:
                            for a, b in zip(*(d.splitlines() for d in dumps)):
                                if a != b:
                                    print(a, b, sep="\n")
                                    break
                            raise AssertionError("rows differ after " + where)
                seen[name] += 1
                if isinstance(reply, tuple):
                    codes[name, reply[0]] += 1
                total += 1
            for world in worlds:
                recompute(world)
                seen["done"] += world.site.sql("SELECT count(*) FROM batch_jobs WHERE phase='done'")[0][0]
                world.close()
    print(mode, "seed", seed, "rounds", rounds, "steps", total, dict(seen))
    print(sorted((f"{name} {code}", n) for (name, code), n in codes.items()))


if __name__ == "__main__":
    main()
