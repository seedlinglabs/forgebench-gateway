"""Ask the Python gateway what it does with random Responses requests and replies.

    PYTHONPATH=/p/src python3 tests/oracle.py OUT SEED COUNT

Writes one JSON object per case: the request, the provider's reply, and everything Python made of
them. tests/python.rs gives the same input to the Rust crate. All text is synthetic.
"""
import asyncio, base64, copy, json, random, re, sys

import httpx

from forgebench_gateway.gateway_core.errors import GatewayError, NativeHTTPError, public_retry_after
from forgebench_gateway.gateway_core.text_pricing import PricedTextFinish
from forgebench_gateway.providers import execution, native, response_compaction, responses, transport

out, seed, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
rng = random.Random(seed)
R, pick = rng.random, rng.choice

RESPONSES, COUNT, COMPACT = "/v1/responses", "/v1/responses/input_tokens", "/v1/responses/compact"
KEY = "golden-key-secret-0123456789"
SEALED = ["gAAAA-sealed-" + "".join(rng.choices("ABCDEFGHJKLMNPQRSTUVWXYZabcdefghkmnpqrstuvwxyz0123456789", k=n)) for n in (40, 90, 400)]
SUMMARY = "Thinking about it"
ALIASES = ["public-alias"] * 8 + ["a", "alias é 🌍", "x y", "bad\u200balias", "model", "completed"]
TEXTS = ["Say hello.", "", " ", "Hello wörld 🌍\n\"quoted\" \\ done", "漢字かな", "x" * 700, "\x7f\u2028", "Привет, мир", "a"]


# A header is enough: 640 by 480 pixels.
PIXEL = "data:image/png;base64," + base64.b64encode(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\x02\x80\0\0\x01\xe0\x08\x02\0\0\0").decode()


def chance(p):
    return R() < p


def text():
    return pick(TEXTS)


# ---- requests ----

def item_id(prefix):
    return prefix + pick(("1", "abc_-9", "up1")) if chance(.93) else pick(("", prefix, "x1", prefix + "é", None, 7))


def message(sdk=False):
    role = pick(("user", "user", "assistant", "system", "developer"))
    item = {"type": "message", "role": role} if chance(.6) else {"role": role}
    if chance(.5):
        item["content"] = text()
    else:
        kind = "output_text" if role == "assistant" else "input_text"
        item["content"] = [{"type": kind, "text": text()} for _ in range(pick((1, 1, 2, 3)))]
        if role == "assistant" and chance(.15):
            item["content"].append({"type": "refusal", "refusal": text()})
    if sdk:
        item.update(type="message", role="assistant", id=item_id("msg_"), status="completed")
        item["content"] = [{"type": "output_text", "text": text(), "annotations": [], "logprobs": pick(([], None)), "parsed": None}]
        if chance(.3):
            item["phase"] = pick((None, "commentary", "final_answer"))
        if chance(.2):
            item["parsed"] = {"a": 1}
    return item


def tool_round(sdk=False):
    call = pick(("call_1", "call_2", " ", "é"))
    first = {"type": "function_call", "name": pick(("look", "look_up", "bad name")), "arguments": pick(('{"q":"x"}', "{}", "")), "call_id": call}
    if sdk:
        first.update(id=item_id("fc_"), status="completed", parsed_arguments={"q": "x"})
        if chance(.2):
            first["namespace"] = None
    result = text() if chance(.6) else [{"type": "input_text", "text": text()} for _ in range(pick((1, 2)))]
    if isinstance(result, list) and chance(.2):
        result.append(image())
    items = [first, {"type": "function_call_output", "call_id": call, "output": result}]
    return items if chance(.9) else items[:1]


def image():
    part = {"type": "input_image", "image_url": pick(("https://example.com/a.png", PIXEL, PIXEL, "data:image/png;base64,AAAA"))}
    if chance(.5):
        part["detail"] = pick(("auto", "low", "high", "original", "low", None, "huge"))
    if chance(.05):
        part["file_id"] = "file-1"
    return part


def client_tool():
    if chance(.5):
        return {"type": "function", "name": pick(("wait", "look", "a b")), "description": text(), "parameters": {"type": "object"}, "strict": pick((False, True, None))}
    tool = {"type": "custom", "name": "exec", "description": text()}
    if chance(.6):
        tool["format"] = pick(({"type": "text"}, {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}))
    return tool


def openai_tool():
    p = R()
    if p < .5:
        return {"type": "namespace", "name": "functions", "description": text(), "tools": [client_tool() for _ in range(pick((1, 2)))]}
    if p < .6:
        return {"type": pick(("web_search", "web_search", "file_search")), "external_web_access": True}
    return client_tool()


def codex_items():
    """What Codex adds to a conversation. Its items have IDs of their own."""
    space = {"namespace": "functions"} if chance(.6) else {}
    p = R()
    if p < .25:
        return [{"type": "additional_tools", "role": "developer", "id": item_id("at_"), "tools": [openai_tool() for _ in range(pick((1, 2)))]}]
    if p < .5:
        return [{**message(), "type": "message", "id": item_id("msg_")}]
    if p < .6:
        return [{"type": "web_search_call", "id": item_id("ws_"), "status": "completed", "action": {"type": "search", "query": text()}}]
    result = text() if chance(.5) else [{"type": "input_text", "text": text()}] + ([image()] if chance(.3) else [])
    if p < .65:
        return [{"type": "message", "role": pick(("user", "user", "assistant", "system")), "content": [{"type": "input_text", "text": text()}, image()]}]
    if p < .66:
        return [{"type": "item_reference", "id": item_id("msg_")}]
    if p < .75:
        return [{"type": "function_call", "id": item_id("fc_"), "call_id": "c", "name": "wait", "arguments": "{}", **space},
                {"type": "function_call_output", "id": item_id("fco_"), "call_id": "c", "output": result}]
    call = {"type": "custom_tool_call", "id": item_id("ctc_"), "call_id": "c", "name": "exec", "input": text(), **space}
    if chance(.3):
        call["status"] = "completed"
    return [call, {"type": "custom_tool_call_output", "id": item_id("ctco_"), "call_id": "c", "output": result}]


def reasoning():
    item = {"type": "reasoning", "id": item_id("rs_"), "summary": [], "encrypted_content": pick(SEALED)}
    if chance(.4):
        item["summary"] = [{"type": "summary_text", "text": SUMMARY}]
    if chance(.3):
        item["content"] = pick(([], None))
    if chance(.3):
        item["status"] = pick(("completed", "in_progress", None))
    if chance(.05):
        item["encrypted_content"] = pick((None, "", " ", 5))
    return item


def compaction():
    item = {"type": "compaction", "encrypted_content": pick(SEALED)}
    if chance(.6):
        item["id"] = item_id("cmp_")
    if chance(.3):
        item["created_by"] = pick((None, "gpt", " "))
    return item


def window_message():
    item = message()
    if chance(.3):
        item["id"] = item_id("msg_")
    if chance(.2):
        item["status"] = "completed"
    if chance(.2):
        item["phase"] = pick((None, "commentary"))
    if isinstance(item["content"], list) and chance(.3):
        for part in item["content"]:
            if part["type"] == "output_text":
                part["annotations"] = []
    return item


def conversation(family):
    items = []
    for _ in range(pick((1, 1, 2, 3, 6))):
        p = R()
        if family == "openai" and chance(.3):
            items += codex_items()
        elif p < .55:
            items.append(message())
        elif p < .7:
            items.append(message(sdk=True))
        elif p < .8:
            items += tool_round()
        elif p < .88:
            items += tool_round(sdk=True)
        elif p < .97 and family == "openai":
            items.append(reasoning())
    return items or [message()]


def tools():
    tool = {"type": "function", "name": "look", "description": "Looks things up", "parameters": {"type": "object", "properties": {"q": {"type": "string"}}}}
    if chance(.3):
        tool["strict"] = pick((True, False, None))
    return [tool] + ([{"type": "function", "name": "look_up"}] if chance(.3) else []) + ([openai_tool()] if chance(.3) else [])


OPTIONS = {
    "instructions": lambda: text(), "max_output_tokens": lambda: pick((16, 1, 4096, 50, 0, -1, 2**31, 1.5)),
    "temperature": lambda: pick((0, 1, 0.5, 2, 1e-7, 1.0, 2.5)), "top_p": lambda: pick((0, 1, 0.9, 1.5)),
    "tools": tools, "tool_choice": lambda: pick(("auto", "none", "required", {"type": "function", "name": "look"}, {"type": "allowed_tools", "mode": "auto", "tools": [{"type": "function", "name": pick(("look", "gone"))}]})),
    "parallel_tool_calls": lambda: pick((True, False)), "reasoning": lambda: pick(({"effort": "low"}, {"effort": "low", "summary": "auto"}, None)),
    "text": lambda: pick(({"format": {"type": "text"}}, {"format": {"type": "json_schema", "name": "s", "schema": {"type": "object", "é": 1.50}}}, {"verbosity": "low"}, None)),
    "truncation": lambda: pick(("auto", "disabled")), "store": lambda: pick((False, False, False, True, None)),
    "include": lambda: pick(([], ["reasoning.encrypted_content"])), "user": lambda: "someone", "service_tier": lambda: pick(("default", "default", "flex")),
    "safety_identifier": lambda: "id", "background": lambda: pick((False, True)), "max_tool_calls": lambda: 3,
    "stream_options": lambda: {"include_obfuscation": False}, "top_logprobs": lambda: 2, "prompt_cache_key": lambda: pick(("k", "k", None)),
    "client_metadata": lambda: pick(({"session": "s"}, {"session": "s"}, None, {}, {"a": 1}, "a")),
    "metadata": lambda: {"a": "b"}, "previous_response_id": lambda: "resp_1", "n": lambda: 2,
}
COMMON = ["instructions", "max_output_tokens", "temperature", "top_p", "tools", "tool_choice", "text", "reasoning", "parallel_tool_calls", "prompt_cache_key"]
JUNK = [None, True, False, 0, 1, -1, 1.5, "", " ", "x", [], {}, [None], {"type": "text"}, "completed", "message", 10**20, [[]], {"cache_control": {}}]


def nodes(value, found=None):
    """Every (container, key) of a tree."""
    found = [] if found is None else found
    pairs = value.items() if isinstance(value, dict) else enumerate(value) if isinstance(value, list) else ()
    for key, child in list(pairs):
        found.append((value, key))
        nodes(child, found)
    return found


def mutate(value, protect=()):
    places = [(box, key) for box, key in nodes(value) if not (box is value and key in protect)]
    if not places:
        return
    box, key = pick(places)
    p = R()
    if p < .4:
        box[key] = copy.deepcopy(pick(JUNK))
    elif p < .6:
        del box[key]
    elif p < .75 and isinstance(box, dict):
        box[pick(("id", "type", "x", "status", "content", "phase", "name", "annotations", "usage", "error", "model", "parsed", "response"))] = copy.deepcopy(pick(JUNK))
    elif p < .9:
        other, name = pick(places)
        box[key] = copy.deepcopy(other[name])
    elif isinstance(box, list):
        box.insert(key, copy.deepcopy(box[key]))


def make_request(path, family):
    alias = pick(ALIASES)
    body = {"model": alias}
    if path == COMPACT or (path == RESPONSES and chance(.12)):
        body["input"] = text() if path == COMPACT and chance(.2) else [
            compaction() if chance(.35) else window_message() for _ in range(pick((1, 2, 3, 4)))]
        if path == RESPONSES:
            body["store"] = False
            for name in ("instructions", "max_output_tokens", "text", "reasoning", "temperature"):
                if chance(.15):
                    body[name] = OPTIONS[name]()
        else:
            if chance(.3):
                body["instructions"] = text()
            if chance(.2):
                body["service_tier"] = pick(("default", "default", "flex"))
    elif path == COUNT:
        body["input"] = text() if chance(.4) else [message() for _ in range(pick((1, 2)))]
        for name in ("instructions", "truncation"):
            if chance(.3):
                body[name] = OPTIONS[name]()
    elif family == "openai_compatible_responses":
        body["input"] = text() if chance(.4) else [message() for _ in range(pick((1, 1, 2)))]
        body["store"] = False
        for name in ("instructions", "max_output_tokens", "temperature", "top_p"):
            if chance(.2):
                body[name] = OPTIONS[name]()
    else:
        body["input"] = text() if chance(.3) else conversation(family)
        for name in COMMON:
            if chance(.13):
                body[name] = OPTIONS[name]()
        if family == "openai" and chance(.2):
            body["client_metadata"] = OPTIONS["client_metadata"]()
    if path == RESPONSES and chance(.55):
        body["stream"] = True
    if chance(.08):
        name = pick(list(OPTIONS))
        body[name] = OPTIONS[name]()
    if chance(.04):
        body["stream"] = pick((False, True, None, "true", 1))
    if chance(.25):
        for _ in range(pick((1, 1, 2))):
            mutate(body, protect=("model",))
        body["model"] = alias  # Without one the server refuses first.
    if chance(.2):
        names = list(body)
        rng.shuffle(names)
        body = {name: body[name] for name in names}
    return body


def render(value):
    """JSON text in one of the forms clients and providers write."""
    style = R()
    if style < .6:
        return json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    if style < .8:
        return json.dumps(value)
    return " " + json.dumps(value, ensure_ascii=False, indent=pick((1, 2))) + "\n"


# ---- replies ----

PRIVATE = [KEY, "sk-abcdefgh12345", "Bearer abcdefghijkl", "Oops"]


def quote(target, sealed):
    words = PRIVATE + [target.model, *(v for _, v in target.destination)] + sealed * 3
    if sealed and chance(.3):
        word = pick(sealed)
        start = rng.randrange(len(word) - 12)
        words = [word[start:start + pick((5, 12, 60))]]
    return f"Bad {pick(words)} here"


def usage():
    a, b = pick((0, 11, 11, 500)), pick((0, 7, 7, 90))
    value = {"input_tokens": a, "input_tokens_details": {"cached_tokens": min(a, pick((0, 2)))}, "output_tokens": b,
             "output_tokens_details": {"reasoning_tokens": min(b, pick((0, 3)))}, "total_tokens": a + b}
    if chance(.1):
        value["input_tokens_details"]["cache_write_tokens"] = pick((0, 0, 1))
    if chance(.15):
        del value[pick(list(value))]
    if chance(.12):
        value[pick(list(value))] = pick((-1, 1.5, "11", None, True, 12, 2**31, {}))
    return value


def error(target, sealed):
    value = {"code": pick(("server_error", quote(target, sealed), None)), "message": quote(target, sealed)}
    if chance(.3):
        value["param"] = quote(target, sealed)
    if chance(.2):
        value["metadata"] = {"raw": quote(target, sealed)}
    return value


def response(target, sealed, status="completed"):
    value = {"id": "resp_up1", "object": "response", "created_at": 1700000000, "status": status, "error": None, "incomplete_details": None,
             "model": target.model, "output": [], "store": False, "usage": None}
    if status != "in_progress":
        value["output"] = [{"type": "message", "id": "msg_up1", "status": "completed", "role": "assistant",
                            "content": [{"type": "output_text", "text": text(), "annotations": []}]}]
        value["usage"] = usage()
    if status == "failed":
        value["error"] = error(target, sealed)
        if chance(.3):
            value["metadata"] = {"trace": quote(target, sealed)}
        if chance(.2):
            value["output"] = [{"type": "note", "message": quote(target, sealed), "text": quote(target, sealed)}]
    elif chance(.05):
        value["error"] = error(target, sealed)
    if status == "incomplete":
        value["incomplete_details"] = {"reason": "max_output_tokens"}
    if chance(.05):
        del value["model"]
    return value


def any_status():
    return pick(("completed",) * 5 + ("failed", "failed", "incomplete", "in_progress"))


def compact_reply(target, sealed):
    output = [window_message() | {"type": "message", "id": "msg_up1", "status": "completed"} for _ in range(pick((0, 1, 2)))]
    for item in output:
        if isinstance(item["content"], str) and chance(.9):
            item["content"] = [{"type": "input_text", "text": item["content"]}]
    output.append(compaction())
    value = {"id": "resp_up1", "object": "response.compaction", "created_at": 1700000000, "usage": usage(), "output": output}
    if chance(.2):
        value["model"] = target.model
    if chance(.05):
        value["error"] = error(target, sealed)
    return value


def damage(raw):
    """Break JSON text in ways a tree can't show."""
    p = R()
    if p < .15:
        return raw[:rng.randrange(len(raw) + 1)]
    if p < .3:
        return b"\xef\xbb\xbf" + raw
    if p < .45:
        return raw.replace(b"Oops", b"\xff\xfe").replace(b"done", b"\xf0\x9f").replace(b"hello", b"\xc3")
    if p < .6:
        return raw.replace(b"1700000000", pick((b"NaN", b"1e999", b"-Infinity", b"1.0", b"1E2", b"-0", b"01")))
    if p < .75:
        return raw.replace(b"hello", pick((b"\\ud83d", b"\\ud83d\\ude00", b"\\u0068\\u0065", b"\\/", b"\\x", b"\\udc00")))
    if p < .9:
        return raw.replace(b"{", b'{"model":"twice","x":1,"x":2,' if chance(.5) else b'{"status":"failed",', pick((1, 2, 3)))
    return raw + pick((b"x", b" ", b"\n\n", b"{}"))


def make_stream(target, sealed):
    """Whole events, each a list of bytes before the blank line."""
    events, number = [], 0

    def add(kind, **more):
        nonlocal number
        event = {"type": kind, "sequence_number": number, **more}
        number += pick((1,) * 30 + (0, 2))
        events.append(event)

    place = {"item_id": "msg_up1", "output_index": 0, "content_index": 0}
    add("response.created", response=response(target, sealed, "in_progress"))
    if chance(.5):
        add("response.in_progress", response=response(target, sealed, "in_progress"))
    if chance(.5):
        add("response.output_item.added", output_index=0, item={"type": "message", "id": "msg_up1", "role": "assistant", "content": []})
        add("response.content_part.added", **place, part={"type": "output_text", "text": "", "annotations": []})
    words = [text() for _ in range(pick((0, 1, 2, 4)))]
    if chance(.06):
        cut = rng.randrange(1, len(KEY))
        words += [KEY[:cut], KEY[cut:]]
    for word in words:
        more = {"logprobs": []} if chance(.2) else {}
        if chance(.1):
            more["obfuscation"] = "xx"
        add("response.output_text.delta", **place, delta=word, **more)
    if chance(.1):
        add("response.refusal.delta", **place, delta="No")
    if chance(.1):
        add("response.function_call_arguments.delta", item_id="fc_1", output_index=1, delta="{")
    if chance(.5):
        add("response.output_text.done", **place, text="".join(words))
        add("response.output_item.done", output_index=0, item={"type": "message", "id": "msg_up1", "role": "assistant", "model": target.model, "content": [{"type": "output_text", "text": "x"}]})
    if chance(.1):
        add(pick(("error", "response.error")), code="server_error", message=quote(target, sealed), param=pick((None, quote(target, sealed))))
    if chance(.05):
        add("response.odd", error=pick((None, error(target, sealed), quote(target, sealed))))
    if chance(.92):
        status = pick(("completed",) * 5 + ("failed", "failed", "incomplete"))
        add("response." + status, response=response(target, sealed, status))
    if chance(.06):
        events.append(copy.deepcopy(pick(events)))
    if chance(.15):
        for _ in range(pick((1, 2))):
            mutate(events)
    ending = pick(("\n",) * 8 + ("\r\n",) * 2)
    raw = b""
    for event in events:
        data = json.dumps(event, ensure_ascii=False, separators=(",", ":")) if chance(.85) else json.dumps(event)
        if chance(.06):
            data = json.dumps(event, ensure_ascii=False, indent=1)
        data = data.encode()
        if chance(.03):
            data = damage(data)
        lines = []
        if chance(.03):
            lines.append(b": " + pick((b"ping", KEY.encode(), SEALED[0].encode())))
        if chance(.8):
            kind = event.get("type") if isinstance(event, dict) else None
            lines.append(b"event: " + (kind if isinstance(kind, str) else "odd").encode())
        if chance(.03):
            lines.append(pick((b"id: 7", b"retry: 100", b"odd line", b"event: other")))
        head = pick((b"data: ",) * 12 + (b"data:",))
        lines += [head + line for line in data.split(b"\n")]
        if chance(.03):
            lines.append(b"id: 8")
        raw += ending.encode().join(lines) + ending.encode() * 2
    if chance(.05):
        raw = b": hello\n\n" + raw
    if chance(.25):
        raw += b"data: [DONE]" + ending.encode() * pick((2, 2, 2, 1))
    if chance(.03):
        raw = raw.replace(b"\n", b"\r", pick((1, 3, 999)))
    if chance(.04):
        raw = raw[:rng.randrange(len(raw) + 1)]
    if chance(.02):
        raw += pick((b"\n", b": bye", b"data: {}", b"\n\n"))
    return raw


def make_reply(path, target, body):
    sealed = [s for s in SEALED if s in json.dumps(body, ensure_ascii=False)]
    if chance(.12):
        status = pick((400, 400, 429, 500, 503, 302, 401))
        content = render({"error": {**error(target, sealed), "type": pick(("invalid_request_error", quote(target, sealed)[4:-5]))}}).encode()
        headers = [["content-type", "application/json"]]
        if chance(.3):
            headers.append(["retry-after", pick(("7", "soon", "Tue, 15 Dec 2026 12:00:00 GMT"))])
        return {"status": status, "headers": headers, "raw": content if chance(.9) else damage(content), "end": "clean"}
    streams = body.get("stream") is True
    if streams and chance(.97):
        mime = pick(("text/event-stream",) * 20 + ("text/event-stream; charset=utf-8", "Text/Event-Stream", "application/json"))
        return {"status": pick((200,) * 40 + (201,)), "headers": [["content-type", mime]], "raw": make_stream(target, sealed), "end": pick(("clean",) * 12 + ("cut",))}
    if path == COUNT:
        data = {"object": "response.input_tokens", "input_tokens": pick((0, 5, 12, -1, 1.0))}
    elif path == COMPACT:
        data = compact_reply(target, sealed)
    else:
        data = response(target, sealed, any_status())
    if chance(.2):
        mutate(data)
    raw = render(data).encode()
    return {"status": pick((200,) * 30 + (201,)), "headers": [["content-type", "application/json"]], "raw": damage(raw) if chance(.12) else raw, "end": "clean"}


# ---- running Python ----

TARGETS = {
    "openai": lambda: native.Target("openai", pick(("gpt-5.4", "gpt-4o-mini", "gpt-5-search-api" if chance(.05) else "o3")), KEY),
    "openrouter": lambda: native.Target("openrouter", "vendor/model-1", KEY),
    "xai": lambda: native.Target("xai", "grok-4.6", KEY),
    "bedrock_mantle": lambda: native.Target("bedrock_mantle", "openai.gpt-5.5", KEY, (("region", pick(("us-east-1", "eu-west-2", "us-gov-west-1"))),)),
    "azure": lambda: native.Target("azure", pick(("deploy", "completed", "res", "gpt.5")), KEY, (("resource", "golden-res"), ("api_version", pick(("v1", "preview", "2026-01-01", "2026-01-01-preview"))))),
    "openai_compatible_responses": lambda: native.Target("openai_compatible_responses", pick(("own-model", "msg", "response")), KEY, (("host", pick(("models.golden.example", "API.golden.example"))),)),
}
CASES = [(f, RESPONSES) for f in TARGETS for _ in range(2)] + [("openai", RESPONSES)] * 3 + [("openai", COUNT), ("openai", COMPACT), ("openai", COMPACT)]
EVENT_END = re.compile(rb"\r?\n\r?\n")


def chunks_of(raw, streams):
    """At most one event ends in each chunk, because Python drops the events before a bad one."""
    if not streams:
        return [raw] if raw else []
    cuts = {0, len(raw), *(m.end() for m in EVENT_END.finditer(raw))}
    cuts |= {rng.randrange(len(raw) + 1) for _ in range(pick((0, 0, 3)))}
    cuts = sorted(cuts)
    return [raw[a:b] for a, b in zip(cuts, cuts[1:])]


current = {}


async def provider(request):
    current["sent"] = {
        "url": str(request.url), "body": base64.b64encode(await request.aread()).decode(),
        "headers": sorted([n.decode().lower(), v.decode()] for n, v in request.headers.raw
                          if n.lower() not in (b"host", b"content-length", b"user-agent", b"accept-encoding", b"connection", b"transfer-encoding")),
    }
    reply = current["reply"]

    async def body():
        for chunk in reply["chunks"]:
            yield chunk
        if reply["end"] == "cut":
            raise httpx.ReadError("Connection reset")

    return httpx.Response(reply["status"], headers=reply["headers"], content=body())


def whole(value):
    return type(value) is int and value >= 0


def proof(call, outcome):
    usage = outcome.usage
    if outcome.unsent or outcome.usage_unverified or (call.stream and not outcome.usage_final) or not isinstance(usage, dict):
        return None
    a, b = usage.get("prompt_tokens"), usage.get("completion_tokens")
    return [a, b] if whole(a) and whole(b) and usage.get("total_tokens", a + b) == a + b else None


def sized(target, path, body, call):
    bound = call.prompt_bound
    record = {
        "stream": call.stream, "prompt": call.estimated_prompt_tokens, "completion": call.estimated_completion_tokens,
        "text": bound.text, "unbounded": bound.unbounded, "cache_writes": bound.cache_writes,
        "requested": call.requested_output_tokens, "model": call.upstream_model, "full": None,
    }
    if path == RESPONSES and target.family != "openai_compatible_responses":
        items = body.get("input")
        kinds = [i.get("type") for i in items] if isinstance(items, list) else []
        if "reasoning" not in kinds and "compaction" not in kinds:
            upstream = {**native._replayable(target, path, body), "model": target.model}
            if target.family == "openai":
                upstream = getattr(responses, "sized_body", lambda b: b)(upstream)
            record["full"] = execution.full_input_tokens(call, upstream)
    return record


async def ask(target, path, body):
    seen = {}

    async def finish(outcome):
        seen["outcome"] = {"state": outcome.state, "status": outcome.status, "proof": proof(seen["raw"], outcome)}

    async def admit(call):
        seen["raw"] = call
        return PricedTextFinish(finish)

    result = {}
    try:
        value = await native.invoke(target, path, copy.deepcopy(body), {}, admit)
        if value.chunks is None:
            try:
                content = json.dumps(value.json_body, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()
                result = {"status": value.status_code, "body": base64.b64encode(content).decode()}
            except (TypeError, ValueError, RecursionError):
                result = {"error": 502, "message": "Upstream response could not be encoded as JSON", "rejected": True}
        else:
            parts, clean = [], True
            try:
                async for part in value.chunks:
                    parts.append(part)
            except Exception as exc:  # The server would break the connection here.
                clean = False
                result["crash"] = not isinstance(exc, (GatewayError, httpx.HTTPError))
            result |= {"stream": base64.b64encode(b"".join(parts)).decode(), "clean": clean}
    except GatewayError as exc:
        result = {"error": exc.status_code, "message": exc.detail, "rejected": exc.reply_rejected}
        if isinstance(exc, NativeHTTPError):
            result |= {"code": exc.provider_fields.get("code"), "type": exc.provider_fields.get("type"),
                       "retry": public_retry_after(exc.retry_after), "unmetered": exc.unmetered_429}
    except Exception as exc:
        result = {"crash": type(exc).__name__}
    if "raw" in seen:
        result["call"] = sized(target, path, body, seen["raw"])
    result["outcome"] = seen.get("outcome")
    return result


def payloads(family, body):
    """The payloads that reached OpenAI as such. Elsewhere the same text is part of a prompt."""
    items = body.get("input") if family == "openai" else None
    kinds = ("reasoning", "compaction")
    return [i["encrypted_content"] for i in items if isinstance(i, dict) and i.get("type") in kinds and i.get("encrypted_content") in SEALED] \
        if isinstance(items, list) else []


async def main():
    pools = transport.ClientPools(mock_provider=provider)
    with open(out, "w") as file:
        async with pools.lifespan():
            with pools.bind():
                for n in range(count):
                    family, path = pick(CASES)
                    target = TARGETS[family]()
                    text = render(make_request(path, family))
                    body = json.loads(text)
                    reply = make_reply(path, target, body)
                    raw = reply.pop("raw")
                    reply["chunks"] = chunks_of(raw, body.get("stream") is True)
                    current.clear()
                    current["reply"] = reply
                    expected = await ask(target, path, body)
                    record = {
                        "n": n, "family": family, "path": path, "model": target.model, "key": KEY,
                        "destination": dict(target.destination), "body": text,
                        "reply": {**reply, "chunks": [base64.b64encode(c).decode() for c in reply["chunks"]]},
                        "sent": current.get("sent"), "expected": expected,
                        "sealed": payloads(family, body),
                    }
                    file.write(json.dumps(record) + "\n")


asyncio.run(main())
