"""Compare the crate with the Python gateway on generated calls.

    tools/differential.py DRIVER COUNT [SEED]

Every call goes through native.invoke, as in the gateway. Only the socket is replaced. The
result holds the provider request, the admission call, the client's reply and the settlement.
"""
import asyncio, base64, collections, json, random, subprocess, sys

import httpx
from forgebench_gateway import standalone_response
from forgebench_gateway.gateway_core.errors import GatewayError, UnusableReply
from forgebench_gateway.gateway_core.results import GatewayCompletion
from forgebench_gateway.providers import anthropic_chat, chat_parameters, native, openai_chat, transport, vertex_chat
from forgebench_gateway.sse_frame import split_events

NOW = 1_700_000_000
class Clock:
    time = staticmethod(lambda: NOW + .5)
anthropic_chat.time = Clock

R = random.Random(int(sys.argv[3]) if len(sys.argv) > 3 else 1)
P = lambda p: R.random() < p
ANTHROPIC = sorted(anthropic_chat._OUTPUT_LIMITS) * 3 + ["claude-new-9", "claude-3.5_x", "claude-", "claude-é", "gpt-5"]
CLAUDE = sorted(vertex_chat._CLAUDE_LIMITS)
OPEN, MISTRAL = sorted(vertex_chat._OPENAPI), sorted(vertex_chat._MISTRAL)
TOOLS = sorted(vertex_chat._OPENAPI_TOOLS)

WORDS = ["Hello", "wörld", "日本語", "🌍", "a\"q\"", "back\\slash", "line\nbreak", "\u2028", "x" * 40, "0", " ", "</s>",
         "x-anthropic-billing-header: 1", "\x7f", "\x01", "سلام", "tab\t", "data: x\n\n", "'", "\u200b"]
JUNK = [None, True, False, 0, 1, -1, 2, 1.0, 0.5, 1.5, 1e300, 10**25, "", " ", "x", "auto", "text", [], {}, [[]], [None], {"a": 1},
        {"type": "text"}, "\u00a0", "\x1c", "tool", [{}], ["x"], {"type": "text", "text": "x"}]
NAMES = ["get_weather", "search-web", "f", "n" * 64, "n" * 65, "bad name", "", "é"]
IDS = ["call_1", "a-b_1", "toolu_01", "x" * 80, "bad.id", "a__thought__b", ""]
PDF = "data:application/pdf;base64," + base64.b64encode(b"%PDF-1.7\n1 0 obj<</Type/Page>>endobj\n%%EOF").decode()
PNG = "data:image/png;base64," + base64.b64encode(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x04\0\0\0\x02\0\x08\2\0\0\0" + b"x" * 40).decode()
URLS = [PNG, PNG.replace("png", "webp"), PNG.replace("png", "bmp"), "data:image/png;base64,", "data:image/png,AA==", PNG[:-1], PNG + "=",
        "data:image/gif;base64,AA==", "data:image/gif;base64,AA=", "data:image/gif;base64,A A=", "https://a.example/x.png",
        "HTTPS://A.example:443/x?y#z", "http://a/", "https://u@a/", "https://a:0/", "https://a:/", "https://a:99999/", "https://[::1]/",
        "https://[::1]:80/", "https://[1.2.3.4]/", "https://[v1.a]/", "https://[fe80::1%25]/x", "https://é/", "https://a\u2100b/", "https://a/ b",
        "https://a/\u200b", "https:/a", "https://a\\b", "https://[::1", "https://a:١/", "https://a:080/", "//a", "https://a]b/", "https://x[::1]/"]
FILES = [PDF, PDF[:-4], PDF.replace("application/pdf", "text/plain"), "data:application/pdf;base64,AAAA", PDF + "\n", PDF.replace(",", ";x,")]
PATTERNS = ["^a+$", "[", "(?P<n>a)(?P=n)", "\\p{L}", "a{2,1}", "a{4294967296}", "(?<=a+)b", "[\\w-z]", "\\d{3}", "(?i)x", "x(?i)", "*", "é"]

def text():
    out = "".join(R.choice(WORDS) for _ in range(R.randint(1, 4)))
    return out if out.strip() or P(.03) else "Hello"
def pick(good, junk=JUNK, p=.008): return R.choice(junk) if P(p) else good() if callable(good) else R.choice(good)
def tidy(names, p=.01): return R.choice(names) if P(p) else R.choice(names[:3])

def schema(depth=0):
    out = {"type": "object", "properties": {}}
    for name in R.sample(["city", "n", "cache_control", "pattern", "é", "items"], R.randint(0, 3)):
        kind = R.choice(["string", "integer", "array", "object", "any"])
        spec = {"type": kind}
        if kind == "string" and P(.5): spec["pattern"] = R.choice(PATTERNS)
        if kind == "array": spec["items"] = schema(depth + 1) if depth < 3 and P(.5) else {"type": "string", "pattern": R.choice(PATTERNS)}
        if kind == "object" and depth < 3: spec = schema(depth + 1)
        if kind == "any": spec = {R.choice(["anyOf", "oneOf", "allOf"]): [{"type": "null"}, {"pattern": R.choice(PATTERNS), "default": {"pattern": "["}}]}
        if P(.1): spec["cache_control"] = {"type": "ephemeral"}
        if P(.1): spec["default"] = R.choice([1.0, 1e22, -0.0, 5e-324, 10**20, None, {"b": [1]}])
        out["properties"][name] = spec
    if P(.1): out["patternProperties"] = {R.choice(PATTERNS): {"pattern": R.choice(PATTERNS)}, "x": {"type": "string"}}
    if P(.1): out[R.choice(["not", "if", "additionalProperties", "$defs", "prefixItems", "enum", "const"])] = R.choice([schema(4), {"a": schema(4)}, [schema(4)], True])
    if P(.5): out["required"] = list(out["properties"])
    if P(.5): out["additionalProperties"] = P(.1)
    return out

def tool(direct):
    fn = {"name": tidy(NAMES)}
    if P(.7): fn["description"] = pick(text)
    if P(.85): fn["parameters"] = pick(schema)
    if P(.05 if direct else .003): fn["strict"] = pick([True, False, None])
    out = {"type": "function", "function": fn}
    if P(.005): out["cache_control"] = {"type": "ephemeral"}
    return out

def arguments():
    if P(.02): return R.choice(["", "[]", "null", "{", '{"a":NaN}', '{"a":1e999}', '{"a":"\\ud800"}', '{"a":1,"a":2}', '\ufeff{}', '{"a":-0}', '{"a":[1.50, 1E5]}', '{} x'])
    value = {k: R.choice([1, 1.25, "é", text(), None, [1, {"b": True}], 1e-7, 10**19]) for k in R.sample("abcdef", R.randint(0, 3))}
    return json.dumps(value, ensure_ascii=P(.5), indent=R.choice([None, None, 1]))

def part(media):
    if media and P(.4):
        if P(.5):
            image = {"url": R.choice(URLS[:2] if P(.7) else URLS)}
            if P(.3): image["detail"] = R.choice(["auto"] * 9 + ["low", None])
            return {"type": "image_url", "image_url": image}
        file = {"file_data": R.choice(FILES[:1] * 30 + FILES)}
        if P(.5): file["filename"] = pick(["a.pdf", "é.pdf", " "])
        return {"type": "file", "file": file}
    out = {"type": "text", "text": text()}
    if P(.5): out = dict(reversed(out.items()))
    if P(.005): out["cache_control"] = {"type": "ephemeral"}
    return out

def content(media=False): return text() if P(.65) else [part(media) for _ in range(R.randint(1, 3))]

def messages(media, plain, calling=True):
    say = text if plain else content
    out = [{"role": "developer" if P(.02 if plain else .3) else "system", "content": say()} for _ in range(R.choice([0, 0, 1, 2]))]
    for _ in range(R.randint(1, 4)):
        out.append({"role": "user", "content": say() if plain else content(media)})
        if P(.15): continue
        reply = {"role": "assistant", "content": say()}
        if P(.15): reply.update({"refusal": None, "annotations": R.choice([[], None]), "audio": None, "function_call": None, "tool_calls": None})
        if P(.05): reply["parsed"] = {"x": 1}
        if P(.01): reply["reasoning_content"] = R.choice([None, "x"])
        if P(.4) and calling:
            calls = [{"id": R.choice([f"call_{i}"] * 80 + IDS), "type": "function", "function": {"name": tidy(NAMES), "arguments": arguments()}} for i in range(R.randint(1, 3))]
            for i, call in enumerate(calls):
                if P(.1): call["index"] = i if P(.95) else R.choice([i + 1, True, float(i)])
                if P(.1): call["function"]["parsed_arguments"] = R.choice([None, {"a": 1}])
            reply["tool_calls"] = calls
            if P(.6): reply["content"] = R.choice([None] * 9 + [""] * 5 + [[]])
            out.append(reply)
            results = [c["id"] for c in calls]
            if P(.2): R.shuffle(results)
            if P(.01): results.pop()
            for i in results:
                result = {"role": "tool", "tool_call_id": i, "content": text() if P(.75) or plain else content(P(.3))}
                if P(.1): result["name"] = R.choice(NAMES[:3])
                out.append(result)
            continue
        out.append(reply)
    if P(.7) and out[-1]["role"] == "assistant": out.append({"role": "user", "content": say()})
    return out

def request(kind, stream):
    plain = kind in ("open", "mistral")
    tools = P(.35 if kind != "mistral" else .03)
    body = {"model": "my \"alias\" é", "messages": messages(kind == "anthropic", plain and P(.98), tools or not plain or P(.02))}
    if stream or P(.1): body["stream"] = stream
    if stream and P(.5) or P(.02): body["stream_options"] = pick([{"include_usage": True}, {"include_usage": False}, {}, {"include_obfuscation": True}])
    if P(.4): body[R.choice(["max_tokens", "max_tokens", "max_completion_tokens"])] = pick([1, 16, 1000, 10**6])
    if P(.005): body["max_completion_tokens"] = 5
    if P(.2): body["temperature"] = pick([0, 1, 0.5, 1.0, -0.0, 0.7] * 3 + [1.5, 2])
    if P(.1): body["top_p"] = pick([0.1, 1, 0.9])
    if P(.1): body["stop"] = pick(["END", ["a"], ["a", "b", "c", "d"], ["é"], "x", ["1"] * 5, [" "]])
    if P(.03): body["n"] = pick([1, 1, 2, 1.0])
    if tools:
        body["tools"] = [{**(t := tool(kind == "anthropic")), "function": {**t["function"], "name": t["function"]["name"] if P(.02) else NAMES[i]}} for i in range(R.randint(1, 3))]
        named = lambda: {"type": "function", "function": {"name": tidy(NAMES, .2)}}
        if P(.5): body["tool_choice"] = pick(lambda: R.choice(["auto", "none", "required", {"type": "any"}, {"type": "required"}, named(), named()]))
        if P(.2): body["parallel_tool_calls"] = pick([True, False])
    if P(.12 if kind == "anthropic" else .01):
        shape = {**schema(), "additionalProperties": P(.05)}
        body["response_format"] = pick(lambda: R.choice([{"type": "text"}, {"type": "json_object"}] + [
            {"type": "json_schema", "json_schema": {"name": tidy(NAMES), "strict": P(.95), "schema": shape}}] * 5))
    if P(.08): body[R.choice(["user", "seed", "stop", "tools", "metadata", "store", "temperature", "stream_options", "n", "modalities", "audio"])] = None
    if P(.02): body[R.choice(["user", "seed", "thinking", "modalities", "metadata", "frequency_penalty"])] = R.choice(JUNK)
    if P(.3): body = dict(R.sample(list(body.items()), len(body)))
    return body

COUNTS = [0, 0, 1, 7, 1500, 10**7]
def usage(start=False):
    out = {"input_tokens": R.choice(COUNTS), "output_tokens": R.choice(COUNTS)}
    if P(.5): out["cache_read_input_tokens"] = R.choice(COUNTS)
    if P(.5):
        out["cache_creation_input_tokens"] = total = R.choice(COUNTS)
        if P(.5):
            long = R.randint(0, total)
            out["cache_creation"] = {"ephemeral_5m_input_tokens": total - long + P(.05), "ephemeral_1h_input_tokens": long}
    if P(.2): out["output_tokens_details"] = {R.choice(["thinking_tokens", "reasoning_tokens"]): R.choice([0, 5, 2.7, True, "x", None])}
    if P(.04): out[R.choice(list(out))] = R.choice([None, True, 1.0, "3", -1, 2**64, 10**30, {}])
    if P(.02): out.pop(R.choice(list(out)))
    if P(.2): out["service_tier"] = "standard"
    return out

REASONS = ["end_turn", "stop_sequence", "max_tokens", "model_context_window_exceeded", "refusal"]
def reason(calls): return R.choice(["pause_turn", None, "x", "tool_use"] + REASONS) if P(.06) else "tool_use" if calls and P(.9) else R.choice(REASONS)
def value(): return {k: R.choice([1, -0.0, 1.5, 1e16, 1e-5, 1e22, 123456789.125, "é🌍\u007f", text(), None, True, [1, [2]], {"z": 1, "a": 2}, 10**25]) for k in R.sample("abcdef", R.randint(0, 4))}

def claude_reply():
    blocks, calls = [], 0
    for _ in range(R.choice([0, 1, 1, 2, 3])):
        kind = R.choice(["text"] * 5 + ["tool_use"] * 3 + ["thinking", "redacted_thinking"] + ["server_tool_use"] * P(.1))
        block = {"type": kind}
        if kind == "text": block["text"] = text()
        if kind == "thinking": block.update(thinking=text(), signature="c2ln")
        if kind == "redacted_thinking": block["data"] = "x"
        if kind.endswith("tool_use"): block.update(id=R.choice(["toolu_1"] * 9 + IDS), name=tidy(NAMES), input=pick(value)); calls += 1
        blocks.append(block)
    return {"id": pick(["msg_1", "msg_é"]), "type": "message", "role": "assistant", "model": "claude-x", "content": blocks,
            "stop_reason": reason(calls), "stop_sequence": None, "usage": usage()}

def claude_events():
    first = usage()
    out = [{"type": "message_start", "message": {"id": pick(["msg_1"]), "type": "message", "role": "assistant", "content": [], "usage": first}}]
    calls = 0
    for i in range(R.choice([0, 1, 1, 2, 3])):
        kind = R.choice(["text"] * 5 + ["tool_use"] * 3 + ["thinking"] + ["redacted_thinking"] * P(.5))
        block, deltas = {"type": kind}, []
        if kind == "text":
            block["text"] = "" if P(.9) else text()
            deltas = [{"type": "text_delta", "text": text()} for _ in range(R.randint(0, 4))]
        elif kind == "tool_use":
            block.update(id=R.choice(["toolu_1"] * 12 + IDS), name=tidy(NAMES), input={}); calls += 1
            whole = json.dumps(value())
            cut = sorted(R.sample(range(len(whole) + 1), min(2, len(whole))))
            deltas = [{"type": "input_json_delta", "partial_json": p} for p in [whole[a:b] for a, b in zip([0, *cut], [*cut, None])]] if P(.85) else []
        elif kind == "thinking":
            block["thinking"] = ""
            if P(.3): block["signature"] = ""
            deltas = [{"type": "thinking_delta", "thinking": text()} for _ in range(R.randint(0, 2))] + [{"type": "signature_delta", "signature": "c2ln"}] * P(.9)
        else: block["data"] = "x"
        out.append({"type": "content_block_start", "index": i, "content_block": block})
        out += [{"type": "content_block_delta", "index": i, "delta": d} for d in deltas]
        out.append({"type": "content_block_stop", "index": i})
    last = {"output_tokens": first["output_tokens"] + R.choice([0, 3, 90])} if type(first.get("output_tokens")) is int and P(.9) else usage()
    if P(.4): last.update({k: first[k] for k in first if k != "output_tokens" and P(.6)})
    out.append({"type": "message_delta", "delta": {"stop_reason": reason(calls), "stop_sequence": None}, "usage": last})
    out.append({"type": "message_stop"})
    if P(.03): del out[-1]["type"]
    if P(.06): out.insert(R.randrange(len(out) + 1), R.choice([{"type": "ping"}, {"type": "error", "error": {"type": R.choice(["overloaded_error", "rate_limit_error", "x", None]),
        "message": R.choice(["Busy", "", None, "key secret-key-123 sk-abcdefgh1234", {"a": [1, "it's", None]}, 5, ["é\u200b\n"]])}}, {"type": "new_event"}]))
    if P(.08): out.insert(R.randrange(len(out) + 1), R.choice(out))
    if P(.08): del out[R.randrange(len(out))]
    if P(.03): a, b = R.sample(range(len(out)), 2) if len(out) > 1 else (0, 0); out[a], out[b] = out[b], out[a]
    return [(e.get("type") if isinstance(e, dict) else None, e) for e in out]

def chat_usage():
    a, b = R.choice(COUNTS), R.choice(COUNTS)
    out = {"prompt_tokens": a, "completion_tokens": b, "total_tokens": a + b + P(.05)}
    if P(.3): out["prompt_tokens_details"] = {"cached_tokens": R.randint(0, a)}
    return pick(lambda: out)

def error_member(): return R.choice([{"message": "Bad secret-key-123", "code": R.choice([400, 429, 599, 600, "x", True, None])}, {"message": "", "code": 503}, {}, None, "oops", [1.0, "x'\""], {"code": 5, "a": {"b": 1e16}}])

def chat_reply():
    choices = []
    for i in range(R.choice([0] * P(.2) + [1] * 5 + [2])):
        message = {"role": "assistant", "content": pick(text)}
        if P(.3): message["reasoning"] = pick(text)
        if P(.1): message["reasoning_content"] = pick(text)
        choices.append(pick(lambda: {"index": i, "message": pick(lambda: message), "finish_reason": "stop"}))
    out = {"id": "x", "object": "chat.completion", "model": "up", "choices": pick(lambda: choices), "usage": chat_usage()}
    if P(.1): del out[R.choice(["usage", "model", "choices"])]
    if P(.06): out["error"] = error_member()
    return out

def chat_events():
    out = []
    for i in range(R.randint(1, 5)):
        delta = {"content": pick(text)}
        if P(.2): delta = {"reasoning": pick(text), **delta}
        choice = {"index": 0, "delta": delta, "finish_reason": None}
        if P(.05): del choice["delta"]
        event = {"id": "x", "model": "up", "choices": [pick(lambda: choice, p=.02)]}
        if P(.4): event["usage"] = None if P(.9) else chat_usage()
        if P(.03): event["error"] = error_member()
        if P(.03): del event["model"]
        out.append(event)
    if P(.9): out.append({"id": "x", "model": "up", "choices": [] if P(.8) else [{"index": 0, "delta": {}}], "usage": chat_usage()})
    if P(.05): R.shuffle(out)
    return [(None, e) for e in out] + [(None, "[DONE]")] * (P(.95) + P(.05))

def mutate(root, times):
    """Change random places of a JSON tree."""
    for _ in range(times):
        spots, stack = [], [root]
        while stack:
            node = stack.pop()
            keys = list(node) if isinstance(node, dict) else range(len(node))
            for key in keys:
                spots.append((node, key))
                if isinstance(node[key], (dict, list)): stack.append(node[key])
        if not spots: return
        node, key = R.choice(spots)
        how = R.randrange(5)
        if how == 0: del node[key]
        elif how == 1 and isinstance(node, dict): node[R.choice(["extra", "type", "content", "cache_control", "name", "usage"])] = R.choice(JUNK)
        elif how == 2 and isinstance(node, dict): node[R.choice(["renamed", str(key).upper()])] = node.pop(key)
        else: node[key] = json.loads(json.dumps(R.choice(JUNK)))

def dump(value):
    return json.dumps(value, ensure_ascii=P(.5), separators=R.choice([(",", ":"), (", ", ": "), (" ,\t", " : ")]))

def spoil(raw):
    """Change the bytes of a reply."""
    how, at = R.randrange(9), R.randrange(len(raw) + 1)
    if how == 0: return raw[:at]
    if how == 1: return raw[:at] + R.choice([b"\xff", b"\x00", b"\\", b'"', b"}", b"\xe2\x82", b" "]) + raw[at:]
    if how == 2: return raw.replace(b"Hello", R.choice([b"\\ud800", b"\\udc00x", b"\\ud83d\\ude00", b"\xff", b"\\/\\b"]))
    if how == 3: return b"\xef\xbb\xbf" + raw
    if how == 4: return raw.replace(b"1", R.choice([b"NaN", b"1e999", b"-Infinity", b"01", b"1.0", b"-0"]), 1)
    if how == 5: return raw.replace(b'{"', b'{"id":"dup","usage":{"input_tokens":9},"', 1)
    if how == 6: return R.choice([b"", b"[]", b"null", b'"x"', b"<html>", raw + b" x", b" \n" + raw + b"\n"])
    if how == 7: return raw.replace(b"\n\n", b"\r\n\r\n")
    return raw.replace(b"\n\n", b"\n\n\n", 1)

def frame(name, event):
    data = event if isinstance(event, str) else dump(event)
    if P(.05): data = data.replace(", ", ",\ndata: ")
    line = f"data:{R.choice([' ', ' ', ''])}{data}"
    if name is not None and P(.97): line = f"event: {name}\n{line}"
    if P(.03): line = R.choice([": ping\n", "id: 5\n", "retry: 1\n"]) + line
    return (line + "\n\n").encode() + (b": keep-alive\n\n" if P(.02) else b"")

def case(i):
    kind = R.choice(["anthropic"] * 5 + ["claude"] * 3 + ["open"] * 3 + ["mistral"])
    stream = P(.5)
    body = request(kind, stream)
    pool = {"anthropic": ANTHROPIC, "claude": CLAUDE, "open": TOOLS if isinstance(body, dict) and "tools" in body and P(.95) else OPEN, "mistral": MISTRAL}[kind]
    if P(.2): mutate(body, R.choice([1, 1, 2, 4]))
    out = {
        "family": "anthropic" if kind == "anthropic" else "vertex", "model": R.choice(pool), "body": dump(body),
        "key": R.choice(["", "sk-ant-oat01-x", "a b", "é", "a=b", "=="]) if P(.01) else "secret-key-123",
        "project": R.choice(["p", "Project-1", "0123", "my-project-", "123456"]) if P(.02) else "my-project",
        "location": R.choice(["global"] * 6 + ["europe-west4"] * 6 + ["us", "us-central0", "US-central1", "a-b1c"]) if P(.25) else "us-central1",
    }
    if kind == "claude" and P(.6):  # Most models refuse sampling options.
        for name in ("temperature", "top_p"): body.pop(name, None) if isinstance(body, dict) else None
        out["body"] = dump(body)
    if kind in ("open", "mistral") and P(.9):  # They take few options and only plain texts.
        for name in ("max_completion_tokens", "stop", "n", "parallel_tool_calls", "response_format"): body.pop(name, None) if isinstance(body, dict) else None
        out["body"] = dump(body)
    claude = kind in ("anthropic", "claude")
    if stream:
        events = claude_events() if claude else chat_events()
        if P(.12): mutate([e for _, e in events], 1)
        raw = b"".join(frame(*e) for e in events)
    else:
        reply = claude_reply() if claude else chat_reply()
        if P(.12): mutate(reply, 1)
        raw = dump(reply).encode()
    if P(.12): raw = spoil(raw)
    # Both forms, because a change to the request can turn streaming on or off.
    pending = bytearray()
    out["chunks"] = [f.raw.hex() for f in split_events(pending, raw)] + ([bytes(pending).hex()] if pending else [])
    out["reply"] = raw.hex()
    return out

# --- Python's answer -------------------------------------------------------------------------

sent = []
def answer_with(case):
    async def body():
        for chunk in case["chunks"]: yield bytes.fromhex(chunk)
    async def send(url, *, headers, content, timeout, secrets=(), **_):
        sent.append((url, headers, content))
        return httpx.Response(200, content=bytes.fromhex(case["reply"]))
    async def open_stream(url, *, headers, content, timeout, translate=None, secrets=(), **_):
        sent.append((url, headers, content))
        response = httpx.Response(200, content=body())
        rest = transport._relay(response, translate)
        try: first = await anext(rest, None)
        except BaseException: await rest.aclose(); raise
        return transport.ProviderStream(response, first, rest, translator=translate)
    transport.send, transport.open_stream = send, open_stream

def problem(e): return {"status": e.status_code, "message": e.detail, "rejected": e.reply_rejected}

def whole(n): return type(n) is int and n >= 0

def settled(outcome):
    """What the recorder of the golden cases calls the proof."""
    u = outcome.usage
    if (case_stream and not outcome.usage_final) or outcome.usage_unverified or not isinstance(u, dict): return [outcome.state, "unknown"]
    a, b = u.get("prompt_tokens"), u.get("completion_tokens")
    good = whole(a) and whole(b) and type(t := u.get("total_tokens", a + b)) is int and t == a + b
    return [outcome.state, [a, b] if good else "unknown"]

async def python(case):
    global case_stream
    sent.clear()
    calls, ends = [], []
    async def admit(call):
        calls.append(call)
        async def finish(outcome): ends.append(outcome)
        return finish
    answer_with(case)
    place = (("project", case["project"]), ("location", case["location"])) if case["family"] == "vertex" else ()
    target = native.Target(case["family"], case["model"], case["key"], place)
    body = json.loads(case["body"])
    case_stream = isinstance(body, dict) and body.get("stream") is True
    result = {}
    try:
        reply = await native.invoke(target, "/v1/chat/completions", body, {}, admit)
    except GatewayError as e:
        if not sent: return {"refused": problem(e)}
        result["reply"] = {"error": problem(e), "out": ""}
    except Exception as e:
        return {"crash": type(e).__name__}
    else:
        if isinstance(reply, GatewayCompletion):
            try: result["reply"] = {"body": standalone_response._json_reply(reply.body).body.decode(), "end": settled(ends[0])}
            except UnusableReply as e: result["reply"] = {"error": {**problem(e), "proof": settled(ends[0])[1]}}
        else:
            out, error = [], None
            try:
                async for chunk in reply.chunks: out.append(chunk)
            except GatewayError as e: error = problem(e)
            except Exception as e: return {"crash": type(e).__name__}
            result["reply"] = {"out": b"".join(out).decode(), "error": error, "end": None if error else settled(ends[0])}
    url, headers, content = sent[0]
    call = calls[0]
    bound = call.prompt_bound
    media = bool(bound.images or bound.pdf_pages or bound.audio_seconds or bound.audio_tokens or bound.audio_out)
    return {**result, "url": url, "headers": headers, "sent": content.decode(), "call": [
        call.estimated_prompt_tokens, call.estimated_completion_tokens, bound.text, bound.unbounded, media, bound.cache_writes,
        call.requested_output_tokens, call.stream]}

# --- comparison ------------------------------------------------------------------------------

def plain(text): return json.dumps(json.loads(text))
def events(text): return [e if e == "data: [DONE]" else plain(e[6:]) for e in text.split("\n\n") if e]

def differ(case, want, got):
    """The first difference, or None."""
    if "unparsed" in got: return None if "refused" in want or "crash" in want else "unparsed"
    if "crash" in want: return None if "refused" in got or got["reply"].get("error") else "crash"
    if "refused" in want or "refused" in got:
        a, b = want.get("refused"), got.get("refused")
        if not a or not b: return "only one refuses"
        return None if (a["status"], a["message"]) == (b["status"], b["message"]) and b["proof"] == "unsent" else "refusal"
    if want["url"] != got["url"]: return "url"
    ours = {n.lower(): v for n, v in want["headers"].items() if n.lower() not in ("authorization", "x-api-key")}
    if {"accept": "*/*", **ours} != dict(got["headers"]): return "headers"
    if plain(want["sent"]) != plain(got["sent"]): return "provider request"
    if want["call"][6] is not None: want["call"][6] = min(want["call"][6], 2**64 - 1)
    if want["call"] != got["call"]: return "call"
    a, b = want["reply"], got["reply"]
    if bool(a.get("error")) != bool(b.get("error")): return "reply error"
    if a.get("error"):
        x, y = a["error"], b["error"]
        if any(x[k] != y[k] for k in ("status", "message", "rejected")): return "reply message"
        if x.get("proof", "unknown") != y["proof"]: return "reply proof"
        return None if events(a.get("out", "")) == events(b.get("out", "")) else "events before the error"
    if a["end"] != b["end"]: return "outcome"
    if "body" in a: return None if plain(a["body"]) == plain(b["body"]) else "body"
    return None if events(a["out"]) == events(b["out"]) else "events"

def huge(case, want, got):
    """Counters whose sum doesn't fit in 64 bits prove nothing in Rust."""
    end = want.get("reply", {}).get("end")
    return bool(end) and end[1] != "unknown" and sum(end[1]) >= 2**64 and got["reply"]["end"] == [end[0], "unknown"]

async def main(driver, count):
    process = subprocess.Popen([driver], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1 << 20)
    seen, found, shown, why = (collections.Counter() for _ in range(4))
    for family, model in [("anthropic", m) for m in ANTHROPIC] + [("vertex", m) for m in CLAUDE + OPEN + MISTRAL]:
        process.stdin.write(json.dumps({"options": True, "family": family, "model": model}) + "\n"); process.stdin.flush()
        got, want = json.loads(process.stdout.readline()), chat_parameters.for_model(family, model)
        if set(got) != set(want or ()): found["options"] += 1; print("options", family, model, got, want)
    for i in range(count):
        c = case(i)
        process.stdin.write(json.dumps(c) + "\n"); process.stdin.flush()
        line = process.stdout.readline()
        if not line: sys.exit(f"driver died on {json.dumps(c)}")
        got, want = json.loads(line), await python(c)
        end = want.get("reply", {})
        if "refused" in want: why[(c["family"], want["refused"]["message"])] += 1
        seen["crash in Python" if "crash" in want else "refused" if "refused" in want else ("stream " if "out" in end and case_stream else "buffered ") + ("error" if end.get("error") else "reply")] += 1
        what = differ(c, want, got)
        if what == "outcome" and huge(c, want, got): what = "sum beyond 64 bits (expected)"
        if what:
            found[what] += 1
            shown[what] += 1
            if shown[what] <= 3 and "expected" not in what: print(f"--- {what}\nbody {c['body'][:1500]}\nreply {bytes.fromhex(c['reply'])[-1200:]}\n" + "".join(f"{side} {str(x.get('reply', x))[-900:]}\n" for side, x in (("want", want), ("got", got))))
    print(f"{count} calls: {dict(seen)}\nrefusals: {dict(why)}\ndifferences: {dict(found)}")
    sys.exit(any("expected" not in what for what in found))

asyncio.run(main(sys.argv[1], int(sys.argv[2])))
