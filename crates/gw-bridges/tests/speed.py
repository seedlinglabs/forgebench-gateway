"""The bodies of examples/speed.rs in Python. Parsing is timed apart, because the server does it."""
import asyncio, json, time
from types import SimpleNamespace

from starlette.datastructures import QueryParams
from forgebench_gateway.providers import messages_bridge, messages_reply
from forgebench_gateway.providers.gemini import routes


def best(run):
    start, low = time.perf_counter(), 1e9
    while time.perf_counter() - start < 1.5:
        one = time.perf_counter()
        run()
        low = min(low, time.perf_counter() - one)
    return low * 1e6


LINE = 'The quick brown fox said "hello" and left. Zażółć gęślą jaźń.\n'
for size in (66_000, 1_000_000):
    text = LINE * (size // 20 // (len(LINE.encode()) + 3) + 1)
    messages = {"model": "a", "max_tokens": 9, "messages": [
        {"role": ("user", "assistant")[i % 2], "content": [{"type": "text", "text": text}]} for i in range(19)]}
    google = {"contents": [{"role": ("user", "model")[i % 2], "parts": [{"text": text}]} for i in range(19)]}
    raw = json.dumps(messages, ensure_ascii=False)
    chat = messages_bridge.messages_to_chat(messages)
    other = json.loads(json.dumps(chat))
    request = SimpleNamespace(path_params={"model": "a"}, query_params=QueryParams(""))
    print(len(raw.encode()), "bytes")
    print(f"  json.loads        {best(lambda: json.loads(raw)):9.1f} us")
    print(f"  messages_to_chat  {best(lambda: messages_bridge.messages_to_chat(messages)):9.1f} us")
    print(f"  require_preserved {best(lambda: messages_bridge.require_preserved(chat, other)):9.1f} us")
    print(f"  google translate  {best(lambda: routes.translate(request, google, routes.GENERATE)):9.1f} us")

EVENT = (b'data: {"id":"chatcmpl-1","object":"chat.completion.chunk","created":1,"model":"a",'
         b'"choices":[{"index":0,"delta":{"content":" token"},"finish_reason":null}]}\n\n')


async def source():
    for _ in range(1000):
        yield EVENT


async def drain(make):
    async for _ in make(source()):
        pass


loop = asyncio.new_event_loop()
for name, make in (("messages", lambda c: messages_reply.relay(c, "a")), ("google", lambda c: routes._relay(c, "a"))):
    print(f"{name} stream event {best(lambda: loop.run_until_complete(drain(make))) / 1000:.3f} us")
