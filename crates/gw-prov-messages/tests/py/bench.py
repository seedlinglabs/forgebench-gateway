"""Write the inputs of examples/bench.rs and time the Python gateway's functions on them.

    PYTHONPATH=/p/src python3 tests/py/bench.py FOLDER
"""

import asyncio
import json
import os
import sys
import time

from forgebench_gateway.gateway_core.results import OwnedStream
from forgebench_gateway.providers import anthropic_messages, checked_messages, customer_messages, execution, native
from forgebench_gateway.providers.request_json import _client_json

folder = sys.argv[1]
os.makedirs(folder, exist_ok=True)
WORDS = "The build failed in src/server/handler.ts at line 214 because `config` can be undefined here.\n\tif (!config) return;\n"


def write(name, value):
    raw = value if isinstance(value, bytes) else json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()
    with open(f"{folder}/{name}", "wb") as file:
        file.write(raw)
    return raw


def agent(size):
    """A coding agent's history: tools, calls and results."""
    tools = [{"name": "lookup", "description": WORDS * 3, "input_schema": {"type": "object", "properties": {"path": {"type": "string"}}}}]
    messages = [{"role": "user", "content": [{"type": "text", "text": WORDS, "cache_control": {"type": "ephemeral"}}]}]
    total, n = 0, 0
    while total < size:
        n += 1
        messages.append({"role": "assistant", "content": [{"type": "text", "text": WORDS}, {"type": "tool_use", "id": f"t{n}", "name": "lookup", "input": {"path": WORDS}}]})
        messages.append({"role": "user", "content": [{"type": "tool_result", "tool_use_id": f"t{n}", "content": WORDS * 20}]})
        total += len(WORDS) * 23
    return {"model": "public", "max_tokens": 8192, "stream": True, "system": WORDS, "tools": tools, "messages": messages}


def text(size):
    count = size // (len(WORDS) * 20)
    return {"model": "public", "max_tokens": 8192, "stream": True, "messages": [{"role": "user", "content": WORDS * 20} for _ in range(count)]}


def best(run):
    out, start = 1e9, time.perf_counter()
    while time.perf_counter() - start < 1.5:
        one = time.perf_counter()
        run()
        out = min(out, time.perf_counter() - one)
    return out * 1e6


image = text(66_000)
image["messages"].append({"role": "user", "content": [{"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgoA" * 80_000}}]})
bodies = {"agent-66k": agent(66_000), "agent-1m": agent(1_000_000), "agent-1m-image": image, "text-66k": text(66_000), "text-1m": text(1_000_000)}
target = native.Target("anthropic_compatible", "claude-sonnet-4-5", "sk-customer-key", (("host", "claude.example.test"),))
for name, body in bodies.items():
    raw = write(f"{name}.json", body)

    def prepare():
        upstream = {**body, "model": "claude-sonnet-4-5"}
        execution.Call.from_request("/v1/messages", "public", "anthropic", True, upstream)
        anthropic_messages.MESSAGES.compose("/v1/messages", upstream, client_headers={})

    def customer():
        customer_messages._request(body, target)
        execution.Call.from_request("/v1/messages", "public", "anthropic_compatible", True, {**body, "model": "claude-sonnet-4-5"})

    print(f"python {name} ({len(raw)} bytes): prepare {best(customer if name.startswith('text') else prepare):.0f} us, and {best(lambda: _client_json(raw)):.0f} us to parse")
    if name.startswith("agent"):
        try:
            print(f"python {name}: tool check {best(lambda: checked_messages.request_tools(body, frozenset(['lookup']))):.0f} us")
        except ValueError:
            pass

start = {"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "model": "claude-sonnet-4-5", "content": [], "stop_reason": None, "stop_sequence": None, "usage": {"input_tokens": 9, "output_tokens": 1}}}
events = [start, {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}]
events += [{"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": " some words of a reply"}}] * 2000
chunks = [b"event: %s\ndata: %s\n\n" % (e["type"].encode(), json.dumps(e, separators=(",", ":")).encode()) for e in events]
write("events.sse", b"".join(chunks))


async def stream(kind):
    async def source():
        translate = anthropic_messages._MessageAlias("public") if kind != "customer" else customer_messages._TextStream("public", 8192, "sk-customer-key")
        for chunk in chunks:
            if out := translate.feed(chunk):
                yield out

    async def finish(_):
        pass

    class Closed:
        async def aclose(self):
            pass

    call = execution.Call.from_request("/v1/messages", "public", "anthropic", True, {"model": "m", "messages": [], "max_tokens": 5})
    observed = execution._ObservedStream(OwnedStream(source(), Closed()), call, finish)
    if kind == "checked":
        observed = checked_messages.check_stream(observed, frozenset(["lookup"]))
    began = time.perf_counter()
    async for _ in observed:
        pass
    return time.perf_counter() - began


for kind in ("plain", "checked", "customer"):
    print(f"python event, {kind}: {min(asyncio.run(stream(kind)) for _ in range(12)) / len(chunks) * 1e9:.0f} ns")
