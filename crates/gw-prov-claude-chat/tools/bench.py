"""Python's side of examples/bench.rs: sizing, translation and encoding, without a socket."""
import json, time
from forgebench_gateway.providers import anthropic_chat, anthropic_messages, azure_chat, execution, foundry_chat, vertex_chat

serial = 0
def body(size):
    """Every message is new, because Python remembers the size of repeated texts."""
    global serial
    text = 'The quick brown fox — "jumps" over the lazy dog.\n' * 40
    out, n = [], 0
    while n < size: serial += 1; out += [{"role": r, "content": f"{serial} {r} {text}"} for r in ("user", "assistant")]; n += 2 * (len(text.encode()) + 160)
    return {"model": "m", "stream": True, "messages": out + [{"role": "user", "content": "Go on"}]}
def best(run, make=lambda: None, seconds=2):
    low, end = 1e9, time.perf_counter() + seconds
    while time.perf_counter() < end:
        x = make(); t = time.perf_counter(); run(x); low = min(low, time.perf_counter() - t)
    return low * 1e6
OPEN = "meta/llama-3.3-70b-instruct-maas"
build = {
    "claude-sonnet-4-5": lambda b, m: anthropic_messages._encode(anthropic_chat.direct_request(b, m)),
    "claude-sonnet-4-6": vertex_chat._claude_content,
    OPEN: lambda b, m: foundry_chat._encode(b, m, True),
}
START = b'data: {"type":"message_start","message":{"id":"m","usage":{"input_tokens":1}}}\n\ndata: {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}\n\n'
CLAUDE = b'event: content_block_delta\ndata: {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":" word"}}\n\n'
CHAT = b'data: {"id":"x","model":"up","choices":[{"index":0,"delta":{"content":" word"},"finish_reason":null}]}\n\n'
for model, encode in build.items():
    family = "anthropic" if model == "claude-sonnet-4-5" else "vertex"
    limit = (anthropic_chat if family == "anthropic" else vertex_chat).with_limit
    for size in (66_000, 1_000_000):
        def run(b):
            x = limit(b, model)
            execution.Call.from_request(execution.CHAT, "m", family, True, {**x, "model": model})
            encode(x, model)
        print(f"{model} request {size}: {best(run, lambda: body(size)):.1f} us")
    def events(_):
        s = azure_chat._Stream("m", "key", require_usage=True) if model == OPEN else anthropic_chat._VerifiedClaudeStream("m", "key", True)
        if model != OPEN: s.feed(START)
        for _ in range(2000): s.feed(CHAT if model == OPEN else CLAUDE)
    print(f"{model} event: {best(events) / 2000:.3f} us")
