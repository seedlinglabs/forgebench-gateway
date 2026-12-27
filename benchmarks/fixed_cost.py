"""Measure gateway CPU time for one buffered request, without a load generator.

Each arm runs its ASGI app directly in a fresh process against a loopback provider in
another process. Only the arm's own CPU time counts, including its socket calls.
Uvicorn is excluded, so results do not predict latency under load.

    python benchmarks/fixed_cost.py floor ../src .

End an arm with +native to use the optional one-pass request engine. Larger bodies are
agent conversations with tool results. The hook policy sizes and admits each request, but
stores no balance.

    python benchmarks/fixed_cost.py . .+native --policy hook --api messages --size 66000
"""

import argparse
import asyncio
import json
import os
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
MODEL = "gpt-4o-mini"
CLAUDE = "claude-sonnet-4-5-20250929"
PATHS = {"chat": "/v1/chat/completions", "messages": "/v1/messages"}
TOKEN = "b" * 64
REPLY = json.dumps({
    "id": "chatcmpl-synthetic", "object": "chat.completion", "created": 1735689600, "model": MODEL,
    "choices": [{
        "index": 0, "finish_reason": "stop",
        "message": {"role": "assistant", "content": "This is a mocked response from the OpenAI mocker server."},
    }],
    "usage": {"prompt_tokens": 72, "completion_tokens": 16, "total_tokens": 88},
}).encode()
CLAUDE_REPLY = json.dumps({
    "id": "msg_synthetic", "type": "message", "role": "assistant", "model": CLAUDE, "stop_reason": "end_turn",
    "content": [{"type": "text", "text": "This is a mocked response from the provider."}],
    "usage": {"input_tokens": 72, "output_tokens": 16},
}).encode()


def request_body(api, size):
    claude = api == "messages"
    body = {"model": CLAUDE if claude else MODEL, "max_tokens": 256}
    if not size:
        return json.dumps({**body, "messages": [{"role": "user", "content": "Explain why the sky is blue. " * 10}]}).encode()
    schema = {
        "type": "object", "required": ["path"], "additionalProperties": False,
        "properties": {"path": {"type": "string", "description": "File path"}, "limit": {"type": "integer"}},
    }
    text = "Reads or edits a file in the workspace. " * 6
    body["tools"] = [
        {"name": f"tool_{i}", "description": text, "input_schema": schema} if claude else
        {"type": "function", "function": {"name": f"tool_{i}", "description": text, "parameters": schema}}
        for i in range(18)
    ]
    messages = body["messages"] = [{"role": "user", "content": "Fix the failing test."}]
    turns = 20 + size // 20_000
    code = "def handler(request, \"id\"):\n    return {'ok': True}  # step\n\tresult = compute(value)\n"
    result = code * max(1, (size - len(json.dumps(body))) // turns // (len(json.dumps(code)) - 2))
    for i in range(turns):
        call, arguments = f"call_{i}", {"path": "a.py"}
        if claude:
            messages += [
                {"role": "assistant", "content": [{"type": "tool_use", "id": call, "name": "tool_1", "input": arguments}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": call, "content": result}]},
            ]
        else:
            messages += [
                {"role": "assistant", "content": None, "tool_calls": [
                    {"id": call, "type": "function", "function": {"name": "tool_1", "arguments": json.dumps(arguments)}},
                ]},
                {"role": "tool", "tool_call_id": call, "content": result},
            ]
    return json.dumps(body, separators=(",", ":")).encode()


class Provider(asyncio.Protocol):
    def connection_made(self, transport):
        self.transport, self.data = transport, bytearray()

    def data_received(self, data):
        self.data += data
        while (end := self.data.find(b"\r\n\r\n")) >= 0:
            head = self.data[:end].lower()
            size = int(head.split(b"content-length:")[1].split(b"\r\n")[0])
            if len(self.data) < end + 4 + size:
                return
            reply = CLAUDE_REPLY if head.startswith(b"post /v1/messages") else REPLY
            del self.data[:end + 4 + size]
            self.transport.write(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n"
                b"Date: Thu, 01 Jan 2026 00:00:00 GMT\r\nContent-Length: %d\r\n\r\n%b" % (len(reply), reply)
            )


async def provide():
    server = await asyncio.get_running_loop().create_server(Provider, "127.0.0.1", 0)
    print(server.sockets[0].getsockname()[1], flush=True)
    await server.serve_forever()


def load(arm, port, root, policy):
    base = f"http://127.0.0.1:{port}/v1"
    if arm == "floor":
        os.environ["BENCH_TOKEN"] = TOKEN
        source = (HERE / "floor.py").read_text().replace("http://127.0.0.1:8000/v1", base)
        scope = {}
        exec(compile(source, "floor.py", "exec"), scope)
        return scope["app"]
    arm, _, engine = arm.partition("+")
    if engine:
        os.environ["FORGEBENCH_GATEWAY_REQUEST_ENGINE"] = engine
    sys.path.insert(0, str(Path(arm).resolve()))
    from dataclasses import replace

    from forgebench_gateway.embedding import from_environment
    from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
    from forgebench_gateway.providers.anthropic_messages import MESSAGES
    from forgebench_gateway.providers.openai_chat import FAMILIES

    assert Path(sys.modules["forgebench_gateway"].__file__).is_relative_to(Path(arm).resolve())
    os.environ.update(
        FORGEBENCH_GATEWAY_MODELS=json.dumps({MODEL: f"openai/{MODEL}", CLAUDE: f"anthropic/{CLAUDE}"}),
        OPENAI_API_KEY="synthetic-provider", ANTHROPIC_API_KEY="synthetic-provider",
    )
    FAMILIES["openai"] = replace(FAMILIES["openai"], api_base=base)
    MESSAGES.base_url = base.removesuffix("/v1")
    access = ClientAccess("demo", frozenset({MODEL, CLAUDE}), frozenset(PATHS.values()))
    if policy == "hook":
        from forgebench_gateway.standalone import create_app

        async def admit(client, call):
            return finish

        async def finish(outcome):
            pass

        keys = MemoryClientKeys()
        keys.register(TOKEN, access)
        return create_app(client_keys=keys, client_admit=admit)
    if policy == "key":
        registry = Path(root) / "keys.db"
        SQLiteClientKeys(registry).register(TOKEN, access)
        policy = Path(root) / "policy.json"
        policy.write_text(json.dumps({"version": 1, "key_db": str(registry)}))
        policy.chmod(0o600)
        os.environ["FORGEBENCH_GATEWAY_POLICY"] = str(policy)
    else:
        os.environ["FORGEBENCH_GATEWAY_TOKEN"] = TOKEN
    return from_environment()


async def serve(app, requests, concurrency, api, size):
    """Return CPU microseconds per request after checking every status."""
    body, path = request_body(api, size), PATHS[api]
    headers = [
        (b"host", b"127.0.0.1:8080"), (b"user-agent", b"Go-http-client/1.1"),
        (b"content-length", str(len(body)).encode()), (b"authorization", b"Bearer " + TOKEN.encode()),
        (b"content-type", b"application/json"), (b"accept-encoding", b"gzip"),
    ]
    inbox, ready, stopped = asyncio.Queue(), asyncio.Event(), asyncio.Event()

    async def lifespan_send(message):
        assert not message["type"].endswith("failed"), message
        (ready if "startup" in message["type"] else stopped).set()

    lifespan = asyncio.create_task(app({"type": "lifespan", "asgi": {"version": "3.0"}, "state": {}}, inbox.get, lifespan_send))
    inbox.put_nowait({"type": "lifespan.startup"})
    await ready.wait()

    async def one():
        sent = False

        async def receive():
            nonlocal sent
            assert not sent
            sent = True
            return {"type": "http.request", "body": body, "more_body": False}

        async def send(message):
            if message["type"] == "http.response.start":
                assert message["status"] == 200, message

        await app({
            "type": "http", "asgi": {"version": "3.0", "spec_version": "2.3"}, "http_version": "1.1",
            "server": ("127.0.0.1", 8080), "client": ("127.0.0.1", 50000), "scheme": "http", "method": "POST",
            "root_path": "", "path": path, "raw_path": path.encode(),
            "query_string": b"", "headers": headers, "state": {},
        }, receive, send)

    async def run(count):
        async def client():
            for _ in range(count // concurrency):
                # Uvicorn starts each request in its own task and context.
                await asyncio.create_task(one())

        await asyncio.gather(*(client() for _ in range(concurrency)))

    await run(min(2000, requests // 2))
    start = time.process_time()
    await run(requests)
    spent = (time.process_time() - start) / requests * 1e6
    inbox.put_nowait({"type": "lifespan.shutdown"})
    await stopped.wait()
    await lifespan
    return spent


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("arms", nargs="*", help='"floor" or the root of a gateway checkout')
    parser.add_argument("--rounds", type=int, default=7)
    parser.add_argument("--requests", type=int, default=6000)
    parser.add_argument("--concurrency", type=int, default=4)
    parser.add_argument("--policy", choices=["key", "token", "hook"], default="key")
    parser.add_argument("--api", choices=[*PATHS], default="chat")
    parser.add_argument("--size", type=int, default=0, help="Approximate body bytes. The default is one short prompt.")
    parser.add_argument("--profile", help="Write cProfile data for a single arm here.")
    parser.add_argument("--port", type=int, help=argparse.SUPPRESS)
    parser.add_argument("--provider", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    import uvloop

    if args.provider:
        return uvloop.run(provide())
    if args.port:
        with tempfile.TemporaryDirectory() as root:
            app = load(args.arms[0], args.port, root, args.policy)
            import gc
            gc.collect(); gc.freeze(); gc.set_threshold(50_000, 20, 100)  # noqa: E702
            if args.profile:
                import cProfile
                profile = cProfile.Profile()
                profile.runcall(uvloop.run, serve(app, args.requests, args.concurrency, args.api, args.size))
                profile.dump_stats(args.profile)
            else:
                print(uvloop.run(serve(app, args.requests, args.concurrency, args.api, args.size)))
        return
    env = {k: v for k, v in os.environ.items() if not k.startswith("FORGEBENCH_GATEWAY_") and k != "PYTHONPATH"}
    env.update(
        FORGEBENCH_GATEWAY_HTTP_TRANSPORT="aiohttp", NO_PROXY="*",
        FORGEBENCH_GATEWAY_JSON_DECODER=os.environ.get("BENCH_DECODER", "msgspec"),
    )
    if accelerator := os.environ.get("BENCH_ACCEL"):
        env["PYTHONPATH"] = accelerator  # A directory that holds the optional extension.
    script = [sys.executable, "-P", str(Path(__file__).resolve())]
    provider = subprocess.Popen([*script, "--provider"], stdout=subprocess.PIPE, text=True)
    results = {arm: [] for arm in args.arms}
    try:
        port = provider.stdout.readline().strip()
        for n in range(args.rounds):
            for arm in args.arms if n % 2 else reversed(args.arms):  # Alternate so drift affects both ways.
                out = subprocess.run([
                    *script, arm, "--port", port, "--policy", args.policy, "--requests", str(args.requests),
                    "--concurrency", str(args.concurrency), "--api", args.api, "--size", str(args.size), *(["--profile", args.profile] if args.profile else []),
                ], env=env, check=True, stdout=subprocess.PIPE, text=True).stdout
                if out:
                    results[arm].append(float(out))
    finally:
        provider.terminate()
    for arm, values in results.items():
        if values:
            print(f"{arm:20} median {statistics.median(values):6.1f} us  min {min(values):6.1f}  max {max(values):6.1f}")


if __name__ == "__main__":
    main()
