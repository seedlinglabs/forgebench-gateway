"""Write the inputs for bench.rs to a folder and time Python on them."""

import json
import sys
import time
from pathlib import Path

from forgebench_gateway.providers import execution, native
from forgebench_gateway.providers.gemini.chat import _decode, _encode
from forgebench_gateway.providers.gemini.stream import GeminiStream
from forgebench_gateway.providers.request_json import strict_json

folder = Path(sys.argv[1])
folder.mkdir(parents=True, exist_ok=True)
TARGET = native.Target("gemini", "gemini-2.5-flash", "test-key")
PROSE = "The quick brown fox jumps over the lazy dog, says “Zoë”.\n\"Fine\" — 日本. "


def timed(name, work, per=1):
    best, start = 1e9, time.perf_counter()
    while time.perf_counter() - start < 2:
        once = time.perf_counter()
        work()
        best = min(best, time.perf_counter() - once)
    print(f"{name:28} {best * 1e6 / per:10.2f} us", flush=True)


def chat(size):
    turns, i = [], 0
    while len(json.dumps(turns, ensure_ascii=False).encode()) < size:
        turns.append({"role": "assistant" if i % 2 else "user", "content": PROSE * (size // 1600 + 1)})
        i += 1
    return {"model": "public-alias", "messages": turns[: len(turns) // 2 * 2 + 1], "temperature": 0.5}


def tools(size):
    fields = {f"field_{i}": {"type": ["string", "null"], "description": PROSE, "enum": ["a", "b", ""]} for i in range(20)}
    schema = {"type": "object", "properties": {**fields, "at": {"$ref": "#/$defs/Place"}}, "required": ["at"], "additionalProperties": False,
              "$defs": {"Place": {"type": "object", "properties": {"city": {"anyOf": [{"type": "string"}, {"type": "null"}]}}}}}
    one = {"type": "function", "function": {"name": "f", "description": PROSE, "parameters": schema, "strict": True}}
    count = size // len(json.dumps(one, ensure_ascii=False).encode()) + 1
    return {"model": "public-alias", "messages": [{"role": "user", "content": "Hi"}],
            "tools": [{**one, "function": {**one["function"], "name": f"f{i}"}} for i in range(count)]}


def prepare(body):
    body = native._omit_null_options(TARGET, execution.CHAT, body)
    body = native._replayable(TARGET, execution.CHAT, body)
    execution.Call.from_request(execution.CHAT, body["model"], "gemini", False, {**body, "model": TARGET.model})
    return _encode(body, TARGET.model, False, direct=True)


for name, body in (("chat-66k", chat(66_000)), ("chat-1m", chat(1_000_000)), ("tools-66k", tools(66_000)), ("tools-1m", tools(1_000_000))):
    raw = json.dumps(body, ensure_ascii=False).encode()
    (folder / name).write_bytes(raw)
    print(f"{name}: {len(raw)} bytes")
    timed(f"{name} prepare", lambda: prepare(body))
    timed(f"{name} with parsing", lambda: prepare(strict_json(raw)))

events = [
    b"data: " + json.dumps({"candidates": [{"content": {"role": "model", "parts": [{"text": "word %d — ok" % i}]}, "index": 0, **({"finishReason": "STOP"} if i == 199 else {})}],
                            "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": i + 1, "totalTokenCount": i + 10},
                            "modelVersion": "gemini-2.5-flash", "responseId": "resp-1"}, ensure_ascii=False).encode() + b"\n\n"
    for i in range(200)
]
(folder / "stream").write_bytes(b"".join(events))


def stream():
    translator = GeminiStream("gemini-2.5-flash", alias="public-alias", secrets=("k",))
    for event in events:
        translator.feed(event)
    translator.finish()


timed("stream event", stream, len(events))
for name, size in (("reply-2k", 2_000), ("reply-66k", 66_000)):
    raw = json.dumps({"candidates": [{"content": {"role": "model", "parts": [{"text": PROSE * (size // len(PROSE.encode()))}]}, "finishReason": "STOP", "index": 0}],
                      "usageMetadata": {"promptTokenCount": 9, "candidatesTokenCount": 5, "totalTokenCount": 14}}, ensure_ascii=False).encode()
    (folder / name).write_bytes(raw)
    timed(name, lambda: json.dumps(_decode(raw, "public-alias", "k"), ensure_ascii=False, separators=(",", ":")).encode())
