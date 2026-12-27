"""Record what the Python caches do.

    python3 oracle_cache.py rules COUNT SEED       damaged requests and replies: which are read, which are stored
    python3 oracle_cache.py schedules COUNT SEED   random schedules in virtual time
"""

import asyncio
import json
import random
import sys
from functools import partial
from types import SimpleNamespace

from starlette.datastructures import MutableHeaders

from forgebench_gateway import standalone_dispatch
from forgebench_gateway.gateway_core import chat_cache, embedding_cache
from forgebench_gateway.gateway_core.results import GatewayCompletion
from forgebench_gateway.providers.request_json import strict_json

SCOPE = b"s" * 32
dumps = partial(json.dumps, ensure_ascii=False, separators=(",", ":"))


def chat_request(text, model="alias"):
    return {"model": model, "messages": [{"role": "user", "content": text}], "temperature": 0}


def chat_reply(text, model="alias"):
    return {
        "id": "chatcmpl-1", "object": "chat.completion", "created": 1700000000, "model": model, "choices": [{
            "index": 0, "message": {"role": "assistant", "content": text, "refusal": None, "annotations": []}, "logprobs": None,
            "finish_reason": "stop",
        }],
        "usage": {
            "prompt_tokens": 9, "completion_tokens": 3, "total_tokens": 12, "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
            "completion_tokens_details": {"reasoning_tokens": 0, "audio_tokens": 0},
        },
        "service_tier": "default", "system_fingerprint": "fp",
    }


def embedding_reply(rows, model="alias", tokens=5):
    return {
        "object": "list", "data": [{"object": "embedding", "index": i, "embedding": row} for i, row in enumerate(rows)], "model": model,
        "usage": {"prompt_tokens": tokens, "total_tokens": tokens},
    }


# Damaged requests and replies

# Numbers that json.dumps would not write this way.
RAW = {"@1": "-0", "@2": "0e5", "@3": "1e-400", "@4": "-0.0", "@5": "1E2", "@6": "3.4028236e38", "@7": "1e400", "@8": "9" * 40, "@9": "3.0"}
WEIRD = [
    None, True, False, 0, 1, 2, 3, 12, -1, 0.0, 0.5, 1.0, 2**53 - 1, 2**53, 2**64, "", " ", "\x1c", "x", "é", "alias", "stop", "user", "auto", "priority",
    [], {}, [1], ["x"], [[1]], [None], {"x": 1}, *RAW,
]


def places(value, found):
    items = value.items() if isinstance(value, dict) else enumerate(value) if isinstance(value, list) else ()
    for key, item in items:
        found.append((value, key))
        places(item, found)
    return found


def damage(rng, value):
    for _ in range(rng.choice([0, 1, 1, 1, 2])):
        found = places(value, [])
        if not found:
            break
        container, key = rng.choice(found)
        action = rng.random()
        if action < .6:
            container[key] = json.loads(json.dumps(rng.choice(WEIRD)))
        elif action < .8:
            del container[key]
        elif isinstance(container, dict):
            container[rng.choice(["x", "tool_calls", "logprobs", "stream", "max_tokens", "user", "service_tier", "dimensions"])] = rng.choice(WEIRD)
        else:
            container.append(container[key])
    return value


def text_of(rng, value):
    text = dumps(value) if rng.random() < .8 else json.dumps(value)
    for name, number in RAW.items():
        text = text.replace(f'"{name}"', number)
    if rng.random() < .04:
        text = rng.choice([text.replace("{", '{"model":"alias",', 1), text[:-1], text.replace('"x"', '"\\ud800"'), "[" + text + "]", " " + text + "\n"])
    return text


CLIENT_HEADERS = [
    ("cache-control", "no-cache"), ("Cache-Control", "max-age=0"), ("cache-control", "no-store"), ("cache-control", " NO-CACHE , max-age=0"),
    ("cache-control", ""), ("cache-control", "no-cache\xa0"), ("cache-control", "no-cache,"), ("pragma", "no-cache"), ("idempotency-key", "k"),
    ("x-stainless-lang", "python"), ("x-stainless-raw-response", "true"), ("x-stainless-raw-response", "stream"), ("Accept", "*/*"),
    ("x-custom", "1"), ("cookie", "a=b"), ("user-agent", "zq"), ("openai-organization", "o"),
]
REPLY_HEADERS = [
    ("content-type", "application/json"), ("cache-control", "no-store"), ("vary", "origin"), ("set-cookie", "a"), ("expires", "0"), ("pragma", "x"),
    ("cdn-cache-control", "x"), ("trailer", "x"), ("x-request-id", "r"), ("set-cookie2", "a"), ("openai-processing-ms", "5"), ("clear-site-data", "x"),
]


def rule_case(rng, loop):
    kind, coalesce = rng.choice(["chat", "embedding"]), rng.random() < .5
    base64 = kind == "embedding" and rng.random() < .4
    if kind == "chat":
        body = chat_request("hé")
        if rng.random() < .3:
            body[rng.choice(["max_tokens", "max_completion_tokens"])] = rng.choice([1, 100])
        if rng.random() < .3:
            body["stream"] = False
        answer = chat_reply("hello")
    else:
        inputs = rng.choice(["one", ["one"], ["one", "two"], [1, 2, 3], [[1], [2, 3]], ["x"] * 5])
        rows = len(inputs) if isinstance(inputs, list) and type(inputs[0]) is not int else 1
        vector = "AACAPwAAAEA=" if base64 else [0.25, -1e-7, 3]
        if base64 and rng.random() < .3:
            vector = rng.choice(["AACAfw==", "AACA/w==", "AACAPw==", "AACAPw", "AACAPx==", "AAAA", "=", "AACAPw= =", "AAC\nAPw==", "AACAPw==AACAPw==", "A-CAPw==", "AAAAAA==", ""])
        body = {"model": "alias", "input": inputs}
        if base64:
            body["encoding_format"] = "base64"
        if rng.random() < .3:
            body["dimensions"] = rng.choice([1, 2, 3, "@9"])
        answer = embedding_reply([vector] * rows, tokens=rng.choice([0, 5, 2**40]))
    if rng.random() < .35:
        damage(rng, body)
    elif rng.random() < .7:
        damage(rng, answer)
    raw, reply = text_of(rng, body), text_of(rng, answer)
    some = lambda rows: [rng.choice(rows) for _ in range(rng.choice([0, 0, 0, 0, 1, 1, 2, 3]))]
    headers, reply_headers, query = some(CLIENT_HEADERS), some(REPLY_HEADERS), rng.choice(["", "", "", "", "", "", "", "a=1"])
    verified = rng.random() < .8
    try:
        decoded = strict_json(raw.encode())
        if kind == "embedding":  # The adapter has checked these before a cache is asked.
            assert type(decoded["model"]) is str and "input" in decoded and type(decoded.get("dimensions")) in (int, float, type(None))
        if type(decoded) is not dict:
            return None
        parsed = json.loads(reply)
        shown = dumps(parsed)
        shown.encode()
    except (ValueError, KeyError, TypeError, AssertionError):
        return None
    try:
        strict_json(reply.encode())
        strict = True
    except ValueError:
        strict = False

    async def content():
        return raw.encode()

    request = SimpleNamespace(scope={"query_string": query.encode()}, body=content)
    sent = MutableHeaders(raw=[(k.lower().encode(), v.encode("latin-1")) for k, v in headers])
    options = dict(ttl_seconds=60, coalesce=coalesce)
    if kind == "chat":
        mode = loop.run_until_complete(standalone_dispatch._chat_mode(request, sent, decoded))
        cache = chat_cache.ChatCache(**options)
        stored = strict and type(parsed) is dict and chat_cache.reusable(decoded, parsed, dict(reply_headers))
        if stored:
            cache.put(b"k", decoded, parsed, dict(reply_headers))
    else:
        mode = loop.run_until_complete(standalone_dispatch._embedding_mode(request, sent, coalesce=coalesce))
        cache = embedding_cache.EmbeddingCache(**options)
        stored = False
        if mode != "bypass" and type(parsed) is dict and (verified or not coalesce):
            cache.put(b"k", shown.encode(), decoded, parsed, dict(reply_headers))
            stored = cache._get_entry(b"k") is not None
    entry = cache._get_entry(b"k") if stored else None
    return {
        "kind": kind, "coalesce": coalesce, "headers": headers, "query": query, "raw": raw, "reply_headers": reply_headers, "reply": reply,
        "shown": shown, "verified": verified, "mode": mode, "stored": entry and entry.payload.decode(),
        "tokens": entry and (parsed["usage"]["total_tokens"] if kind == "chat" else entry.tokens),
    }


# Schedules


class VirtualLoop(asyncio.SelectorEventLoop):
    """Time passes only when nothing else can run."""

    def __init__(self):
        super().__init__()
        self.now = 0.0
        real = self._selector.select

        def select(timeout=None):
            if timeout is None:
                raise RuntimeError("deadlock")
            self.now += timeout
            return real(0)

        self._selector.select = select

    def time(self):
        return self.now


class Request:
    def __init__(self, world, number, who, mode, timeout):
        self.world, self.number, self.mode = world, number, mode
        body, client, credential = who
        self.key = world.cache.key(SCOPE, bytes([credential]) * 32, f"client-{client}", f"body-{body}".encode())
        self.state, self.end = "waiting", world.loop.create_future()
        self.task = world.loop.create_task(self.run(timeout))

    def ended(self, *result):
        self.world.log.append([self.number, round(self.world.loop.time() * 1000), *result])

    async def run(self, timeout):
        cache = self.world.cache
        try:
            if self.world.kind == "chat":
                await self.chat(cache, timeout)
            else:
                await self.embedding(cache, timeout)
        finally:
            self.state = "over"

    async def chat(self, cache, timeout):
        # execution.chat_with_reuse without admission
        hit, owner, remaining = await cache.acquire(self.key, self.mode, timeout)
        if hit is not None:
            self.ended("hit", hit["choices"][0]["message"]["content"], hit["usage"]["total_tokens"])
            return
        self.ended("late" if cache.coalesce and remaining <= 0 else "miss")
        self.state, result = "sending", None
        try:
            text = await self.end
            if text is not None:
                # An empty text makes the reply unusable.
                result = GatewayCompletion(chat_reply(text), "alias", 0, 0, headers={}, wire_json_verified=True)
        finally:
            if owner is not None:
                cache.finish(self.key, owner, chat_request("x"), result)
        if not cache.coalesce and result is not None:
            cache.put(self.key, chat_request("x"), result.body, result.headers)

    async def embedding(self, cache, timeout):
        # standalone_dispatch without admission
        reuse = hit = None
        if cache.coalesce:
            reuse = embedding_cache.EmbeddingReuse(cache, self.key, self.mode)
            hit, remaining = await reuse.acquire(timeout)
        elif self.mode == "use":
            hit = cache._get_entry(self.key)
        if hit is not None:
            row = json.loads(hit.payload)["data"][0]["embedding"]
            self.ended("hit", f"{row[0]}/{len(row)}", hit.tokens if cache.coalesce else 0)
            return
        self.ended("miss")
        self.state = "sending"
        try:
            text = await self.end
            if text is not None:
                value, _, length = text.partition("/")
                answer = embedding_reply([[int(value)] * int(length)] if text else [[]])
                store = partial(cache.put, self.key, dumps(answer).encode(), {"model": "alias", "input": "x"}, answer, {})
                if reuse is None:
                    store()
                else:
                    reuse.finish(store)
        finally:
            if reuse is not None:
                reuse.finish()


async def schedule(rng, loop, kind):
    storm = rng.random() < .04
    bounds = {
        "ttl_seconds": rng.choice([1, 2, 5, 30]), "max_entries": rng.choice([1, 2, 3, 5, 1000]), "max_bytes": rng.choice([300, 900, 2000, 10**6]),
        "coalesce": rng.random() < .8,
    }
    if storm:
        bounds.update(max_entries=1000, coalesce=True)
    cache = (chat_cache.ChatCache if kind == "chat" else embedding_cache.EmbeddingCache)(clock=loop.time, **bounds)
    world = SimpleNamespace(loop=loop, cache=cache, kind=kind, log=[])
    embedding_cache.monotonic = loop.time
    events, requests, at, serial = [], [], 0, 0
    bodies = rng.choice([1, 1, 2, 3, 6])
    many = storm and rng.random() < .5
    for step in range(rng.choice([420, 900]) if storm else rng.randint(5, 60)):
        at += 10 * (rng.choice([0, 0, 1]) if storm else rng.choice([1, 1, 2, 5, 30, 100, 300, 505]))
        waiting = [r for r in requests if r.state == "waiting"]
        sending = [r for r in requests if r.state == "sending"]
        action = rng.random()
        if storm and step < 320:
            action = 0
        if action < .5 or not (waiting or sending):
            who = [step if many else 0 if storm else rng.randrange(bodies), rng.choice([0, 0, 0, 0, 1]), rng.choice([0, 0, 0, 0, 1])]
            if storm:
                who[1:] = [0, 0]
            mode = "refresh" if rng.random() < (0 if storm and step < 300 else .12) else "use"
            timeout = 20 * rng.choice([5, 20, 100, 249, 251, 400, 3000]) + 10
            event = ["start", at, len(requests), *who, mode, timeout]
        elif waiting and (action < .62 or not sending):
            event = ["cancel", at + 3, rng.choice(waiting).number]
        else:
            chosen = rng.choice(sending)
            serial += 1
            size = rng.choice([1, 5, 40, 200])
            text = f"{serial}" + "x" * size if kind == "chat" else f"{serial}/{size}"
            result = rng.choice(["store"] * 6 + ["unusable", "failed", "cancel"])
            event = ["cancel", at + 3, chosen.number] if result == "cancel" else [
                "end", at + 3, chosen.number, {"store": text, "unusable": "", "failed": None}[result],
            ]
        await asyncio.sleep(max(0, event[1] / 1000 - loop.time()))
        # A wait may have ended in the meantime.
        if event[0] != "start" and requests[event[2]].state == "over":
            continue
        events.append(event)
        if event[0] == "start":
            requests.append(Request(world, event[2], event[3:6], event[6], event[7] / 1000))
        elif event[0] == "cancel":
            requests[event[2]].task.cancel()
        elif not requests[event[2]].end.done():
            requests[event[2]].end.set_result(event[3])
        for _ in range(8):
            await asyncio.sleep(0)
    end = at + 20_000
    await asyncio.sleep(end / 1000 - loop.time())
    for request in requests:
        request.task.cancel()
    await asyncio.gather(*(r.task for r in requests), return_exceptions=True)
    assert not cache._flights
    return {"kind": kind, "bounds": bounds, "events": events, "end": end, "log": world.log}


def main():
    what, count, seed = sys.argv[1], int(sys.argv[2]), sys.argv[3]
    for number in range(count):
        rng = random.Random(f"{what}:{seed}:{number}")
        if what == "rules":
            loop = loop if number else asyncio.new_event_loop()
            row = rule_case(rng, loop)
        else:
            loop = VirtualLoop()
            row = loop.run_until_complete(schedule(rng, loop, rng.choice(["chat", "embedding"])))
            loop.close()
        if row is not None:
            print(json.dumps(row))


main()
