"""Time Python's adapters on the inputs of examples/bench.rs, which this script writes first.

usage: python tests/bench.py write DIR, then python tests/bench.py run DIR
"""

import json
import sys
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

FAMILIES = ("bedrock", "azure", "azureai", "cohere")


def body(family, size, stream=False):
    text = 'Some ordinary text with a "quote", a line end\nand wörld. ' * 30
    messages = [{"role": "system", "content": "Be brief."}]
    while sum(len(m["content"]) for m in messages) < size:
        messages += [{"role": "user", "content": text}, {"role": "assistant", "content": text}]
    value = {"model": "public-alias", "messages": messages + [{"role": "user", "content": "Go on."}], "max_tokens": 500, "temperature": 0.5}
    if family in ("bedrock", "azure"):
        schema = {"type": "object", "properties": {"q": {"type": "string", "pattern": "^[a-z]+$"}}, "required": ["q"]}
        value["tools"] = [{"type": "function", "function": {"name": f"tool_{i}", "description": "Look it up", "parameters": schema}} for i in range(5)]
    if stream:
        value["stream"] = True
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False).encode()


def events(family):
    import oracle

    g = oracle.Gen(1)
    if family == "bedrock":
        kind = [(":content-type", "application/json"), (":message-type", "event")]
        pack = lambda name, data: g.frame([(":event-type", name), *kind], json.dumps(data).encode())  # noqa: E731
        g.p = lambda chance: False
        first = [pack("messageStart", {"role": "assistant"})]
        one = pack("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": " some words"}})
    elif family == "cohere":
        pack = lambda data: f"event: {data['type']}\ndata: {json.dumps(data)}\n\n".encode()  # noqa: E731
        first = [pack({"type": "message-start", "id": "co-1", "delta": {"message": {"role": "assistant"}}})]
        one = pack({"type": "content-delta", "index": 0, "delta": {"message": {"content": {"text": " some words"}}}})
    else:
        first = []
        one = ("data: " + json.dumps({"id": "chatcmpl-up1", "object": "chat.completion.chunk", "created": 1700000000, "model": "gpt-prod",
               "choices": [{"index": 0, "delta": {"content": " some words"}, "finish_reason": None}]}, separators=(",", ":")) + "\n\n").encode()
    return first, one


def write(folder):
    folder.mkdir(parents=True, exist_ok=True)
    for family in FAMILIES:
        for name, size in (("1k", 500), ("66k", 64_000), ("1m", 1_000_000)):
            (folder / f"{family}-{name}.json").write_bytes(body(family, size))
        first, one = events(family)
        (folder / f"{family}-first.bin").write_bytes(b"".join(first))
        (folder / f"{family}-event.bin").write_bytes(one)


def timed(call):
    call()
    best, spent = 1e9, 0
    while spent < .5:
        start = time.perf_counter()
        call()
        took = time.perf_counter() - start
        best, spent = min(best, took), spent + took
    return best * 1e6


def run(folder):
    import oracle
    from forgebench_gateway.providers import azure_chat, bedrock_converse, bedrock_stream, cohere, execution, foundry_chat, native
    from forgebench_gateway.providers.request_json import request_decoder

    decode = request_decoder(require_encodable=True)
    encoders = {
        "bedrock": lambda b, m: bedrock_converse._encode(b), "azure": lambda b, m: azure_chat._encode(b, m, False),
        "azureai": lambda b, m: foundry_chat._encode(b, m, False), "cohere": lambda b, m: cohere._encode(b, m, False),
    }
    for family in FAMILIES:
        model = oracle.FAMILIES[family][0]
        target = native.Target(family, model, "k")
        for size in ("1k", "66k", "1m"):
            raw = (folder / f"{family}-{size}.json").read_bytes()
            parsed = decode(raw)

            def prepare():
                value = native._omit_null_options(target, execution.CHAT, parsed)
                native._validated_handler(target, execution.CHAT, value, None, None)
                value = native._replayable(target, execution.CHAT, value)
                execution.Call.from_request(execution.CHAT, "a", family, False, {**value, "model": model})
                encoders[family](value, model)

            print(f"{family} {size}: parse {timed(lambda: decode(raw)):.1f} us, prepare {timed(prepare):.1f} us")
        alias = {"model": "public-alias"}
        stage = {
            "bedrock": lambda: bedrock_stream.VerifiedBedrockStream(alias, "k"), "cohere": lambda: cohere._Stream("public-alias"),
        }.get(family, lambda: azure_chat._Stream("public-alias", "k"))()
        stage.feed((folder / f"{family}-first.bin").read_bytes())
        one = (folder / f"{family}-event.bin").read_bytes()
        print(f"{family} event: {timed(lambda: [stage.feed(one) for _ in range(1000)]) / 1000:.2f} us")


if __name__ == "__main__":
    {"write": write, "run": run}[sys.argv[1]](Path(sys.argv[2]))
