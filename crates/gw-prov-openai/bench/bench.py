"""Write the request bodies for `bench` to a directory, and time Python on the same work."""

import json
import sys
import time
from pathlib import Path

from forgebench_gateway.providers import execution, native, openai_chat
from forgebench_gateway.providers.request_json import encode_request, strict_json

LINE = "def handler(request, \"id\"):\n    return {'ok': True}  # line\n\tresult = compute(value)\n"
TOOL = {"type": "function", "function": {"name": "read_file", "description": "Read a file", "parameters": {
    "type": "object", "properties": {"path": {"type": "string"}, "limit": {"type": "integer"}}, "required": ["path"]}}}


def agent(size, **extra):
    messages, total, i = [{"role": "system", "content": "You are a coding agent. " * 20}], 0, 0
    while total < size:
        call = f"call_{i:06}"
        messages.append({"role": "assistant", "content": None, "tool_calls": [
            {"id": call, "type": "function", "function": {"name": "read_file", "arguments": json.dumps({"path": f"src/{i}.py"})}}]})
        messages.append({"role": "tool", "tool_call_id": call, "content": LINE * 40})
        total += len(LINE) * 40 + 200
        i += 1
    return {"model": "alias", "messages": messages, "tools": [TOOL] * 12, "stream": True, **extra}


def best(work, rounds=40):
    times = []
    for _ in range(rounds):
        start = time.perf_counter()
        work()
        times.append(time.perf_counter() - start)
    return min(times) * 1e6


def main():
    out = Path(sys.argv[1])
    out.mkdir(exist_ok=True)
    cached = agent(64_000)
    cached["messages"][0]["cache_control"] = {"type": "ephemeral"}
    pattern = agent(64_000)
    pattern["tools"] = [{**TOOL, "function": {**TOOL["function"], "parameters": {"type": "object", "properties": {"d": {"type": "string", "pattern": r"^\d{4}$"}}}}}]
    bodies = {
        "chat-1k": {"model": "alias", "messages": [{"role": "user", "content": LINE * 11}], "temperature": 0.5, "stream": True},
        "agent-66k": agent(62_000), "agent-1m": agent(1_000_000), "text-1m": {"model": "alias", "messages": [{"role": "user", "content": LINE * 11_500}]},
        "cache-mark-66k": cached, "tool-pattern-66k": pattern,
    }
    target = native.Target("openai", "gpt-4o-mini", "k")
    print(f"{'Python, microseconds':26}{'bytes':>10}{'decode':>12}{'rest':>12}")
    for name, body in bodies.items():
        raw = json.dumps(body, ensure_ascii=False, separators=(",", ":")).encode()
        (out / name).write_bytes(raw)

        def translate(tree=strict_json(raw)):
            tree = native._replayable(target, execution.CHAT, native._omit_null_options(target, execution.CHAT, tree))
            _, family, upstream = native._chat_request(target, tree)
            execution.Call.from_request(execution.CHAT, "alias", family.name, True, upstream)
            encode_request(upstream)

        print(f"{name:26}{len(raw):>10}{best(lambda: json.loads(raw)):>12.1f}{best(translate):>12.1f}")

    event = b'data: {"id":"chatcmpl-9x","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o-mini-2024-07-18","service_tier":"default","system_fingerprint":"fp_1","choices":[{"index":0,"delta":{"content":" token"},"logprobs":null,"finish_reason":null}]'
    print(f"\n{'Python, nanoseconds':26}{'bytes':>10}{'relay':>12}")
    for name, tail in {"compact": b"}\n\n", "usage null inside": b',"usage":null,"obfuscation":"x"}\n\n'}.items():
        relay = openai_chat._Relay("alias", secrets=())
        observer = execution._ObservedStream(None, execution.Call.from_request(
            execution.CHAT, "alias", "openai", True, {"model": "m", "messages": []}), None)
        relay.feed(event + tail)

        def one():
            for _ in range(1000):
                out = relay.feed(event + tail)
                if not observer._plain(out):
                    for frame in observer.events.feed(out):
                        observer._observe(frame)

        print(f"{name:26}{len(event + tail):>10}{best(one):>12.0f}")


main()
