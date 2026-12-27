"""The Python side of examples/speed.rs."""
import json, statistics, time

from forgebench_gateway.providers import execution, native, responses
from forgebench_gateway.providers.request_json import request_decoder

WORDS = "The quick brown fox jumps over the lazy dog. " * 44
decode = request_decoder(require_encodable=True)
target = native.Target("openai", "gpt-5.4", "placeholder")


def body(size, sdk):
    items, total = [], 0
    while total < size:
        turn = len(items)
        if turn % 2 == 0:
            item = {"role": "user", "content": WORDS}
        elif sdk:
            item = {"type": "message", "id": f"msg_{turn}", "status": "completed", "role": "assistant", "content": [{"type": "output_text", "text": WORDS, "annotations": []}]}
        else:
            item = {"role": "assistant", "content": WORDS}
        items.append(item)
        total += len(json.dumps(item))
    return json.dumps({"model": "public-alias", "input": items, "stream": True}, separators=(",", ":")).encode()


def median(run):
    times, start = [], time.perf_counter()
    while time.perf_counter() - start < 1 or len(times) < 9:
        at = time.perf_counter()
        run()
        times.append(time.perf_counter() - at)
    return statistics.median(times) * 1e6


def prepare(value):
    value = native._replayable(target, "/v1/responses", value)
    _, upstream, _ = native._prepare_responses(target, "/v1/responses", value, {}, allow_reasoning=True)
    call = execution.Call.from_request("/v1/responses", "public-alias", "openai", True, upstream, encrypted=responses.reasoning_text(upstream["input"]))
    execution.full_input_tokens(call, upstream)


for name, size in (("1 kB", 1_000), ("66 kB", 66_000), ("1 MB", 1_000_000)):
    for sdk in (False, True):
        raw = body(size, sdk)
        value = decode(raw)
        kind = "SDK history" if sdk else "plain"
        print(f"{name} {kind}: parse {median(lambda: decode(raw)):.1f} us, prepare {median(lambda: prepare(value)):.1f} us")

DELTA = 'event: response.output_text.delta\ndata: {"type":"response.output_text.delta","sequence_number":5,"item_id":"msg_68a1f0c2e4b08191","output_index":0,"content_index":0,"delta":" wörld","logprobs":[],"obfuscation":"k3Jd92"}\n\n'.encode()
stage = responses._ResponsesStream("public-alias", ("placeholder",))
call = execution.Call.from_request("/v1/responses", "public-alias", "openai", True, {"model": "m", "input": "x"})
watch = execution._ObservedStream(None, call, None)


def events():
    for _ in range(1000):
        out = stage.feed(DELTA)
        for frame in watch.events.feed(out):
            watch._observe(frame)


print(f"one text delta: {median(events) / 1000 * 1000:.0f} ns")
