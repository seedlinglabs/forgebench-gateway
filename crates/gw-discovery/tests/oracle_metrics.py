"""Record metrics of random request histories and answers of the scrape endpoint. Needs prometheus_client.

    python3 oracle_metrics.py COUNT SEED
"""

import asyncio
import json
import random
import sys
import time

import prometheus_client
from starlette.requests import ClientDisconnect

from forgebench_gateway import standalone, standalone_metrics

PATHS = [*standalone_metrics._OPERATIONS, "/v1/models", "/chat/completions", "/v1/chat/completions/", "/metrics"] + [
    "/v1beta/models/" + rest for rest in (
        "gemini-x:generateContent", "a:b:streamGenerateContent", "a/b:countTokens", ":countTokens", "x:zq", "x", "generateContent", "é:generateContent",
    )
]
TICK = 1953125  # Nanoseconds. Two to the power of -9 seconds is exact in both number formats.


class Request:
    def __init__(self, metrics, method, path, loop):
        self.events = asyncio.Queue()
        self.task = loop.create_task(standalone_metrics._InferenceMetrics(self.app, metrics)(
            {"type": "http", "method": method, "path": path, "root_path": ""}, None, self.send,
        ))

    async def send(self, message):
        pass

    async def app(self, scope, receive, send):
        while True:
            event = await self.events.get()
            if event is None:
                return
            if isinstance(event, Exception):
                raise event
            await send(event)


def history(rng, loop):
    clock = [rng.randrange(10**6)]
    standalone_metrics.monotonic = lambda: clock[0] * TICK / 10**9
    time.time = lambda: 1_700_000_000 + clock[0] * TICK / 10**9
    metrics, events, live = standalone_metrics.GatewayMetrics(), [["at", clock[0] * TICK]], {}
    settle = lambda: [loop.run_until_complete(asyncio.sleep(0)) for _ in range(3)]
    paths = rng.sample(PATHS, rng.randint(1, 6))
    for number in range(rng.randint(0, 40)):
        clock[0] += rng.choice([0, 1, 2, 3, 5, 20, 60, 500, rng.randrange(200_000)])
        events.append(["at", clock[0] * TICK])
        if not live or rng.random() < .3:
            method = rng.choice(["POST", "POST", "POST", "POST", "GET"])
            path = rng.choice(paths)
            live[number] = Request(metrics, method, path, loop)
            events.append(["start", number, method, path])
        else:
            key = rng.choice(list(live))
            request, action = live[key], rng.random()
            if action < .3:
                status = rng.choice([200, 200, 201, 299, 302, 400, 429, 499, 500, 503, 101])
                request.events.put_nowait({"type": "http.response.start", "status": status})
                events.append(["status", key, status])
            elif action < .65:
                size, last = rng.choice([0, 0, 1, 999]), rng.random() < .5
                message = {"type": "http.response.body", "body": b"x" * size}
                if not last or rng.random() < .5:
                    message["more_body"] = not last
                request.events.put_nowait(message)
                events.append(["body", key, size, last])
            else:
                end = rng.choice(["return", "return", "return", "failed", "gone", "cancel"])
                if end == "cancel":
                    settle()
                    request.task.cancel()
                else:
                    request.events.put_nowait({"return": None, "failed": RuntimeError(), "gone": ClientDisconnect()}[end])
                events.append(["end", key, end])
                settle()
                request.task.cancelled() or request.task.exception()
                del live[key]
        settle()
    body, content_type = metrics.render()
    for request in live.values():
        request.task.cancel()
    settle()
    return {"events": events, "output": body.decode(), "type": content_type}


def scrapes(rng, loop):
    app = standalone.from_environment(environ={
        "FORGEBENCH_GATEWAY_MODELS": '{"a": "openai/gpt-4o"}', "FORGEBENCH_GATEWAY_TOKEN": "shared", "OPENAI_API_KEY": "provider",
        "FORGEBENCH_GATEWAY_METRICS_TOKEN": "operator-1",
    })
    for _ in range(200):
        values = ["Bearer operator-1"] * 6 + ["bearer operator-1", "BEARER operator-1", "Bearer shared", "Bearer provider", "Bearer ", "Bearer",
                  "Bearer  operator-1", "Bearer operator-1 ", "operator-1", "Basic operator-1", "", "Bearer op\xe9", "Bearer operator-12"]
        headers = [["authorization", rng.choice(values)] for _ in range(rng.choice([0, 1, 1, 1, 1, 1, 1, 2]))]
        if rng.random() < .1:
            headers.append(["x-api-key", "operator-1"])
        query, body, sent = rng.choice(["", "", "", "", "a=1", "&"]), rng.choice(["", "", "", "", "x"]), []

        async def receive():
            return {"type": "http.request", "body": body.encode(), "more_body": False}

        async def send(message):
            sent.append(message)

        loop.run_until_complete(app({
            "type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1", "method": "GET", "scheme": "http", "path": "/metrics", "root_path": "",
            "raw_path": b"/metrics", "query_string": query.encode(), "headers": [(k.encode(), v.encode("latin-1")) for k, v in headers],
            "server": ("x", 80), "client": ("y", 1), "state": {},
        }, receive, send))
        yield {"scrape": headers, "query": query, "body": body, "status": sent[0]["status"], "answer": sent[1]["body"].decode(), "headers": sorted(
            [k.decode(), v.decode()] for k, v in sent[0]["headers"] if k in (b"cache-control", b"www-authenticate", b"content-type")
        )}


def main():
    count, seed = int(sys.argv[1]), sys.argv[2]
    loop = asyncio.new_event_loop()
    version = prometheus_client.__spec__.origin
    print(json.dumps({"library": version}))
    for row in scrapes(random.Random(seed), loop):
        print(json.dumps(row))
    for number in range(count):
        print(json.dumps(history(random.Random(f"{seed}:{number}"), loop)))


main()
