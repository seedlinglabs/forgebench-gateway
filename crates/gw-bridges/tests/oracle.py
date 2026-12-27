"""Cases for tests/python.rs: random and damaged input, and what the Python gateway does with it.

    oracle.py SEED COUNT     COUNT cases of each kind, one JSON object per line
"""
import asyncio, copy, json, random, sys
from types import SimpleNamespace

from fastapi import HTTPException
from starlette.datastructures import QueryParams
from starlette.responses import JSONResponse

from forgebench_gateway import gemini_formats
from forgebench_gateway.gateway_core.contracts import UpstreamContractViolation
from forgebench_gateway.gateway_core.errors import GatewayError, NativeHTTPError, UnusableReply
from forgebench_gateway.providers import direct_chat, messages_bridge, messages_reply
from forgebench_gateway.providers.gemini import routes
from forgebench_gateway.providers.request_json import _client_json, strict_json
from forgebench_gateway.providers.streams import SseEvents
from forgebench_gateway.standalone_response import error_response

r = random.Random(int(sys.argv[1]))
COUNT = int(sys.argv[2])
odds = lambda p: r.random() < p
pick = r.choice

TEXTS = ["", "a", "Hello", " lead and trail ", "line\nbreak\ttab", 'quote " back \\ slash /', "é", "日本語", "😀 \u200d x",
         "\x00\x1f\x7f\x80\u2028\ufeff", "x" * 70, "</script>", "[1]", "null", "a" * 300 + "é"]
NAMES = ["look", "Read", "search-web", "tool_1", "x" * 64]
BAD_NAMES = ["", "x" * 65, "bad name", "é", "a.b", "look\n"]
IDS = ["t1", "t2", "call_9", "toolu_01A-b", "c" * 80]
NUMBERS = [0, 1, -1, 2, 7, 1024, 1025, 8192, 8193, 0.5, 1.0, 0.0, -0.0, 1.5, 1e16, 1e-5, 9.9e-5, 1.5e-7, 1e22, 0.1, 2**63, 2**64, -(2**70),
           1832919029306661.25, 1e300, 5e-324, 123456789012345678.0]
JUNK = [None, True, False, "", "x", [], {}, [None], {"a": 1}, ["direct"], {"type": "direct"}, {"user_id": None}, {"user_id": "u"}, "text", "user",
        "assistant", "object", "tool_use", [[]], [""], "stop"] + NUMBERS
KEYS = [*sorted(messages_bridge._NAMED_FIELDS), "text", "type", "id", "name", "content", "role", "index", "thought", "n", "é", "sk-secret-abcdefgh", "input",
        "is_error", "description", "strict", "parameters", "error", "refusal", "audio", "annotations", "function_call", "usage", "args", "result"]
SPLIT_SAFE = [t for t in TEXTS if t.strip()]


def junk():
    return copy.deepcopy(pick(JUNK))


def slots(value, found=None):
    """Every (container, key) in a tree."""
    found = [] if found is None else found
    for key in (value if isinstance(value, dict) else range(len(value)) if isinstance(value, list) else ()):
        found.append((value, key))
        slots(value[key], found)
    return found


def damage(value, times):
    value = copy.deepcopy(value)
    for _ in range(times):
        places = slots(value)
        if not places:
            return value
        box, key = pick(places)
        action = r.random()
        if action < 0.4:
            box[key] = junk()
        elif action < 0.6:
            del box[key]
        elif action < 0.75 and isinstance(box, dict):
            box[pick(KEYS)] = junk()
        elif action < 0.85 and isinstance(box, dict):
            items = [(pick(KEYS) if k == key else k, v) for k, v in box.items()]
            box.clear()
            box.update(items)
        elif isinstance(box, list):
            box.insert(key, copy.deepcopy(pick(places)[0]) if odds(0.5) else copy.deepcopy(box[key]))
        else:
            other, name = pick(places)
            box[key] = copy.deepcopy(other[name])
        if len(json.dumps(value)) > 200_000:
            return value
    return value


def wire(value):
    """JSON text in one of several spellings."""
    ascii_only = odds(0.5)
    text = json.dumps(value, ensure_ascii=ascii_only, separators=pick([(",", ":"), (", ", ": ")]), indent=pick([None] * 6 + [1]))
    if odds(0.05):
        text = text.replace("/", "\\/")
    if odds(0.03):
        text = text.replace('"type"', '"\\u0074ype"', 1)
    return text


def tree(depth=3):
    kind = r.random()
    if depth == 0 or kind < 0.5:
        return pick([pick(TEXTS), pick(NUMBERS), None, True, False])
    if kind < 0.7:
        return [tree(depth - 1) for _ in range(r.randrange(4))]
    return {pick(TEXTS + KEYS): tree(depth - 1) for _ in range(r.randrange(5))}


def tree_object():
    value = {pick(TEXTS + KEYS): tree() for _ in range(r.randrange(4))}
    if odds(0.01):
        value["many"] = [0] * pick([4090, 4096, 4100, 16390]) + [1e16]
    if odds(0.01):
        deep = 1e16
        for _ in range(pick([252, 253, 254, 255, 300])):
            deep = [deep]
        value["deep"] = deep
    return value


def schema(depth=2, upper=False):
    case = str.upper if upper else str
    if depth == 0 or odds(0.4):
        return {"type": case(pick(["string", "integer", "number"])), "description": pick(TEXTS)}
    names = r.sample(["a", "b", "type", "é", "properties"], r.randrange(4))
    out = {"type": case("object"), "properties": {n: schema(depth - 1, upper) for n in names}}
    if odds(0.5):
        out["required"] = [n for n in names if odds(0.8)]
    if odds(0.4):
        out["additionalProperties"] = pick([False, False, True])
    if odds(0.2):
        out = dict(r.sample(list(out.items()), len(out)))
    if odds(0.1):
        out.pop("properties")
    if odds(0.1):
        out["enum"] = [tree(1)]
    return out


# Messages requests

def text_blocks():
    if odds(0.5):
        return pick(TEXTS)
    blocks = [{"type": "text", "text": pick(TEXTS)} for _ in range(r.randrange(1, 4))]
    if odds(0.15):
        blocks[0][pick(["cache_control", "citations"])] = pick([None, None, [], {"type": "ephemeral"}])
    return blocks


def messages_body():
    messages, n = [], 0
    for _ in range(r.randrange(1, 4)):
        messages.append({"role": "user", "content": text_blocks()})
        if odds(0.6):
            calls = [{"type": "tool_use", "id": f"{pick(IDS)}{(n := n + 1)}", "name": pick(NAMES), "input": tree_object()}
                     for _ in range(r.randrange(0, 4))]
            blocks = text_blocks()
            blocks = [{"type": "text", "text": blocks}] if isinstance(blocks, str) else blocks
            if odds(0.1) and calls:
                calls[0]["caller"] = pick([None, {"type": "direct"}, {"type": "x"}])
            content = (blocks if odds(0.6) or not calls else []) + calls
            messages.append({"role": "assistant", "content": content})
            results = []
            for call in r.sample(calls, len(calls)):
                result = {"type": "tool_result", "tool_use_id": call["id"]}
                if odds(0.8):
                    result["content"] = pick([text_blocks(), []])
                if odds(0.3):
                    result["is_error"] = odds(0.6)
                results.append(result)
            if results or odds(0.5):
                extra = [{"type": "text", "text": pick(TEXTS)}] if odds(0.4) or not results else []
                messages.append({"role": "user", "content": results + extra})
    if messages[-1]["role"] != "user" and odds(0.9):
        messages.append({"role": "user", "content": "go"})
    body = {"model": pick(["alias", "a/b", "é"]), "max_tokens": pick([1, 5, 32000, 2**70]), "messages": messages}
    if odds(0.4):
        body["system"] = pick([text_blocks(), []])
    if odds(0.4):
        body["stream"] = odds(0.7)
    for name in ("temperature", "top_p"):
        if odds(0.3):
            body[name] = pick([0, 1, 0.5, 1.0, 0.0, -0.0, 1e-7, 1.5, -1])
    if odds(0.5):
        names = r.sample(NAMES, r.randrange(0, 4))
        body["tools"] = []
        for name in names:
            tool = {"name": name, "input_schema": schema()}
            tool["input_schema"]["type"] = "object"
            if odds(0.3):
                tool["type"] = pick(["custom", None, "custom", "bash_20250124"])
            if odds(0.5):
                tool["description"] = pick(TEXTS)
            if odds(0.3):
                tool["strict"] = odds(0.5)
            if odds(0.1):
                tool[pick(["defer_loading", "eager_input_streaming", "input_examples", "allowed_callers"])] = junk()
            body["tools"].append(tool)
        if odds(0.6):
            choice = {"type": pick(["auto", "any", "tool", "none"])}
            if choice["type"] == "tool":
                choice["name"] = pick(names or NAMES)
            if odds(0.4):
                choice["disable_parallel_tool_use"] = odds(0.7)
            body["tool_choice"] = choice
    if odds(0.1):
        body[pick(sorted(messages_bridge._INERT))] = junk()
    return body


def compact(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":"), allow_nan=False)


def refusal(exc):
    return {"status": exc.status_code, "message": exc.detail}


def client_text(text):
    """The Messages routes refuse repeated keys. Google's take the last. The port refuses both (ruling 3.3)."""
    try:
        return strict_json(text.encode())
    except (ValueError, RecursionError):
        return ...


def messages_request():
    text = wire(damage(messages_body(), pick([0, 0, 0, 1, 1, 2, 4])))
    body = client_text(text)
    if body is ...:
        return None
    try:
        want = {"body": compact(messages_bridge.messages_to_chat(body))}
    except GatewayError as exc:
        want = refusal(exc)
    except Exception as exc:
        want = {"crash": type(exc).__name__}
    return {"body": text, "want": want}


def preserved():
    chat = damage(messages_body(), pick([0, 1]))
    chat = chat if isinstance(chat, dict) else {}
    if odds(0.4):
        sent = damage(chat, pick([0, 1, 1, 2]))
    else:
        sent = {**chat, "model": "gpt", "stream_options": {}}
        if odds(0.5):
            sent[pick(KEYS + ["temperature", "x" * 65])] = pick([None, 1])
    if odds(0.4):
        sent = json.loads(json.dumps(sent).replace(" 1,", " 1.0,").replace(" 0,", " false,"))
    if odds(0.2) and isinstance(sent, dict):
        sent = dict(r.sample(list(sent.items()), len(sent)))
    a, b = wire(chat), wire(sent)
    if client_text(a) is ... or client_text(b) is ... or not isinstance(sent, dict):
        return None
    try:
        messages_bridge.require_preserved(json.loads(a), json.loads(b))
        want = {"ok": True}
    except GatewayError as exc:
        want = refusal(exc)
    return {"chat": a, "sent": b, "want": want}


# Chat replies

def usage():
    prompt, output = pick([0, 1, 5, 100, 2**65]), pick([0, 3, 50])
    out = {"prompt_tokens": prompt, "completion_tokens": output, "total_tokens": prompt + output}
    if odds(0.4):
        out["prompt_tokens_details"] = pick([None, {}, {"cached_tokens": min(prompt, 4)}, {"cached_tokens": None, "audio_tokens": 0}])
    if odds(0.4):
        out["completion_tokens_details"] = pick([None, {"reasoning_tokens": min(output, 2)}, {"reasoning_tokens": 60}])
    return out


def arguments():
    text = pick([json.dumps, compact])(tree_object())
    return pick([text] * 12 + ["", " ", "{", text[:-1], text + " ", "[]", "null", "\n\t" + text, '{"a":1,"a":2}', '{"a":NaN}', '{"a":"\\ud800"}', "{'a':1}",
                              '{"a":1e999}', "\ufeff{}"])


def call(n, extras):
    out = {"id": f"{pick(IDS)}{n}", "type": "function", "function": {"name": pick(NAMES), "arguments": arguments()}}
    if extras and odds(0.4):
        where = pick([out, out["function"]])
        where["provider_specific_fields"] = {"thought_signature": pick(["sig", "", None, "é"])}
    if extras and odds(0.2):
        out["id"] += "__thought__" + pick(["", "abc", "a__thought__b"])
    if extras and odds(0.1):
        out["id"] = pick([None, "", 5, 1.5, True])
    return out


def completion(extras):
    message = {"role": "assistant", "content": pick(TEXTS + [None])}
    if odds(0.2):
        message["refusal"] = pick(TEXTS + [None])
    if odds(0.5):
        message["tool_calls"] = pick([None, [], *[[call(i, extras) for i in range(r.randrange(1, 4))] for _ in range(4)]])
    if extras and odds(0.3):
        message["reasoning_content"] = pick(TEXTS)
    if extras and odds(0.3):
        message["thinking_blocks"] = [{"type": "thinking", "thinking": pick(TEXTS)}, {"type": "redacted_thinking"}]
    if extras and odds(0.2):
        message["content"] = [{"type": "text", "text": pick(TEXTS)} for _ in range(2)]
    if extras and odds(0.2):
        message["provider_specific_fields"] = {"thought_signature": "sig"}
    finish = "tool_calls" if message.get("tool_calls") else "stop"
    choice = {"index": 0, "message": message, "finish_reason": pick([finish] * 5 + ["stop", "length", "content_filter", "tool_calls", None, "other"])}
    return {"id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "m", "choices": [choice], "usage": usage()}


# Python can print a value here that isn't JSON, or `str()` of a list. The port refuses those.
strange = []
real_part = gemini_formats._function_call_part


def watched_part(call_id, name, raw, signature=None):
    part = real_part(call_id, name, raw, signature)
    text = json.dumps(part["functionCall"]["args"], ensure_ascii=False)
    try:
        strict_json(text.encode())
    except ValueError:
        strange.append("args")
    if isinstance(call_id, (list, dict)) and call_id or isinstance(name, (list, dict)) and name:
        strange.append("name")
    return part


gemini_formats._function_call_part = watched_part


def huge_counter(event):
    """A count or a call index from 2**128."""
    if any(isinstance(box[key], float) and box[key] >= 2**128 for box, key in slots(event) if key == "index" or "tokens" in str(key)):
        strange.append("usage")


def list_id(value, beside):
    """A list or an object as the ID or name of a call."""
    found = slots(value)
    return any(isinstance(box[key], (list, dict)) and box[key] for box, key in found if key in ("id", "name") and beside & box.keys())


ALIAS = 'my "alias" é'


def reply_wire(value):
    text = wire(value)
    if odds(0.03):
        text = pick([text[:-1], "[]", "null", "", text + "x", text.replace("{", '{"id":"old",', 1), text.replace('"Hello"', '"\\ud83d"')])
    return text


def messages_buffered():
    text = reply_wire(damage(completion(False), pick([0, 0, 0, 1, 2])))
    try:
        body = json.loads(text)
    except ValueError:
        body = None
    try:
        want = {"body": JSONResponse(messages_reply.chat_to_message(body, ALIAS)).body.decode()}
    except messages_reply.InvalidChatReply:  # standalone_dispatch.py shows this text instead.
        want = {"status": 502, "message": "Upstream response could not be converted"}
    except Exception as exc:
        want = {"crash": type(exc).__name__}
    return {"body": text, "want": want}


def google_buffered():
    text = reply_wire(damage(completion(True), pick([0, 0, 0, 1, 2])))
    try:
        body = json.loads(text)
    except ValueError:
        return None  # The provider's adapter refuses it first.
    if not isinstance(body, dict):
        return None
    strange.clear()
    if isinstance(body.get("id"), (list, dict)) and body["id"]:
        strange.append("id")
    huge_counter(body)
    try:
        result = gemini_formats.from_chat(body, ALIAS)
        want = {"body": JSONResponse(result).body.decode()}
    except routes._CONVERSION_ERRORS:
        want = {"status": 502, "message": "Upstream response could not be converted"}
    return {"body": text, "want": want, "strange": bool(strange)}


# Streams

def cut(text):
    out = []
    while text:
        n = r.randrange(1, max(2, len(text)))
        out.append(text[:n])
        text = text[n:]
    return out


def stream_events(extras):
    head = {"id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1, "model": "m"}
    events, reply = [], completion(extras)
    message = reply["choices"][0]["message"]
    emit = lambda delta, finish=None: events.append({**head, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
    if odds(0.8):
        emit({"role": "assistant", "content": pick(["", None])})
    for field in ("reasoning_content", "content", "refusal"):
        value = message.get(field)
        for part in cut(value) if isinstance(value, str) else [value] if value else []:
            emit({field: part})
    if message.get("thinking_blocks"):
        emit({"thinking_blocks": message["thinking_blocks"]})
    calls = message.get("tool_calls") or []
    parts = []
    for i, item in enumerate(calls):
        pieces = cut(item["function"]["arguments"]) or [""]
        first = {**item, "index": i, "function": {**item["function"], "arguments": pieces[0] if odds(0.5) else ""}}
        rest = pieces[1:] if first["function"]["arguments"] else pieces
        lane = [first]
        for piece in rest:
            more = {"index": i, "function": {"arguments": piece}}
            if odds(0.1):
                more["id"] = pick([item["id"], None, "other"] if odds(0.2) else [item["id"], None])
            lane.append(more)
        parts.append(lane)
    if odds(0.4):  # Interleave, but announce the calls in order.
        merged = [lane.pop(0) for lane in parts]
        while any(parts):
            merged.append(pick([lane for lane in parts if lane]).pop(0))
        parts = [merged]
    flat = [part for lane in parts for part in lane]
    while flat:
        n = r.randrange(1, 4) if odds(0.3) else 1
        emit({"tool_calls": flat[:n]})
        flat = flat[n:]
    emit(pick([{}, {}, {"content": None}]), reply["choices"][0]["finish_reason"] or "stop")
    if odds(0.9):
        if odds(0.2):
            events[-1]["usage"] = usage()
        else:
            events.append({**head, "choices": [], "usage": usage()})
    if odds(0.05):
        events.insert(r.randrange(len(events) + 1), pick([{"error": {"message": "secret"}}, {}, {**head, "choices": []}, None, [], events[0]]))
    if odds(0.25):
        i = r.randrange(len(events))
        events[i] = damage(events[i], pick([1, 1, 2]))
    if odds(0.02):
        emit({"content": "late"})
    return events


def sse(events):
    end, out = pick(["\n\n"] * 6 + ["\r\n\r\n", "\n\r\n"]), ""
    for event in events:
        text = wire(event)
        if "\n" in text:
            text = text.replace("\n", "\ndata: ")
        if odds(0.01):
            text = pick([text[:-1], text.replace("{", '{"id":"old",', 1), text.replace("Hello", "\\ud83d"), "NaN", ""])
        out += pick(["data: "] * 8 + ["data:", "event: x\ndata: ", ": ping\n\ndata: ", " data: "]) + text + end
    if odds(0.95):
        out += "data: [DONE]" + end
    if odds(0.02):
        out += pick(["data: [DONE]\n\n", "data: {}\n\n", "data: x", ": bye\n\n", "\n"])
    return out


drained = []


async def drain(chunks):
    drained.append(True)


messages_reply.drain_usage_tail = routes.drain_usage_tail = drain


async def collect(make, text):
    async def source():
        data, at = text.encode(), 0
        while at < len(data):
            n = r.randrange(1, 400)
            yield data[at:at + n]
            at += n
    return b"".join([part async for part in make(source())])


def stream_case(extras, make):
    events = stream_events(extras)
    text = sse(events)
    drained.clear()
    strange.clear()
    for event in events:
        huge_counter(event)
    if extras and list_id(events, {"function", "choices", "arguments", "object"}):
        strange.append("id")
    try:
        want = {"body": asyncio.run(collect(make, text)).decode(), "drained": bool(drained)}
    except Exception as exc:
        want = {"crash": type(exc).__name__}
    return {"body": text, "want": want, "strange": bool(strange)}


def messages_stream():
    offered = pick([None, None, NAMES, NAMES[:3]])
    allowed = None if offered is None else frozenset(offered)
    case = stream_case(False, lambda chunks: messages_reply.relay(chunks, ALIAS, allowed))
    return {**case, "offered": offered}


def google_stream():
    return stream_case(True, lambda chunks: routes._relay(chunks, ALIAS))


# Google requests

def spell(name):
    return pick([name, name, routes.re.sub(r"[A-Z]", lambda m: "_" + m[0].lower(), name)])


def google_body():
    turns, open_calls, n = [], [], 0
    for _ in range(r.randrange(1, 5)):
        if odds(0.6) or not turns:
            parts = []
            for name, call_id in open_calls:
                if odds(0.9):
                    reply = {"name": name, "response": pick([tree_object(), {"result": tree(2)}, None, tree(1)])}
                    if call_id is not None and odds(0.8):
                        reply["id"] = call_id
                    parts.append({spell("functionResponse"): reply})
            open_calls = []
            if odds(0.7) or not parts:
                parts += [{"text": pick(TEXTS)} for _ in range(r.randrange(1, 3))]
            if odds(0.05):
                parts.append({spell("functionResponse"): {"name": "stray", "response": {"a": "é"}}})
            turn = {"role": pick(["user", "user", "function", None]), "parts": parts}
            if odds(0.2):
                del turn["role"]
        else:
            parts = [{"text": pick(TEXTS)} for _ in range(r.randrange(0, 3))]
            for _ in range(r.randrange(0, 3)):
                n += 1
                call_id = pick([None, f"c{n}", f"c{n}", 5, "", True, 2.5])
                item = {"name": pick(NAMES + ["é", "any name"])}
                if odds(0.9):
                    item["args"] = pick([tree_object(), None, {}, tree(1)])
                if call_id is not None:
                    item["id"] = call_id
                open_calls.append((item["name"], call_id))
                parts.append({spell("functionCall"): item})
            for part in parts:
                if odds(0.2):
                    part[spell("thoughtSignature")] = pick(["sig", "", None, "é", "c2ln"])
                if odds(0.1):
                    part["thought"] = pick([True, False, None, 1])
            turn = {"role": "model", "parts": parts or [{"text": "ok"}]}
        turns.append(turn)
    body = {"contents": turns}
    if odds(0.4):
        body[spell("systemInstruction")] = pick([
            pick(TEXTS), {"parts": [{"text": pick(TEXTS)} for _ in range(r.randrange(3))]}, {"role": "user", "parts": [{"text": "s"}]}])
    if odds(0.5):
        names, tools = r.sample(NAMES + ["é"], r.randrange(1, 4)), []
        for name in names:
            item = {"name": name}
            if odds(0.5):
                item["description"] = pick(TEXTS)
            kind = r.random()
            if kind < 0.5:
                item["parameters"] = schema(upper=True)
            elif kind < 0.8:
                item[spell("parametersJsonSchema")] = schema()
            if tools and odds(0.5):
                next(iter(tools[-1].values())).append(item)
            else:
                tools.append({spell("functionDeclarations"): [item]})
        body["tools"] = tools
        if odds(0.6):
            calling = {"mode": pick(["AUTO", "ANY", "NONE", "ANY", "VALIDATED"] if odds(0.2) else ["AUTO", "ANY", "NONE"])}
            if calling["mode"] == "ANY" and odds(0.6):
                calling[spell("allowedFunctionNames")] = [pick(names)]
            body[spell("toolConfig")] = {spell("functionCallingConfig"): calling}
    if odds(0.6):
        options = {
            "temperature": NUMBERS, "topP": [0.5, 1], "seed": [1, -5, 2**70], "topK": [1, 40], "maxOutputTokens": [1, 500, 2**70],
            "stopSequences": [[], ["a", "é"]], "presencePenalty": [0.5, -1], "frequencyPenalty": [1], "candidateCount": [1, 1, 2],
            "responseModalities": [["TEXT"], ["TEXT"], ["AUDIO"]], "responseMimeType": ["text/plain", "application/json"],
        }
        config = {spell(name): pick(values) for name, values in options.items() if odds(0.25)}
        if odds(0.3):
            config = {k: v for k, v in config.items() if not k.startswith(("responseMime", "response_mime"))}
            config[spell("responseMimeType")] = "application/json"
            config[spell(pick(["responseSchema", "responseJsonSchema"]))] = schema(upper=odds(0.5))
        if odds(0.3):
            thinking = pick([{spell("thinkingLevel"): pick(["LOW", "MEDIUM", "HIGH", "low"])},
                             {spell("thinkingBudget"): pick([1, 1024, 1025, 8192, 8193, 2**70, 0, -1])}])
            if odds(0.4):
                thinking[spell("includeThoughts")] = pick([True, True, False])
            config[spell("thinkingConfig")] = thinking
        body[spell("generationConfig")] = config
    return body


PATHS = {"generateContent": routes.GENERATE, "streamGenerateContent": routes.STREAM, "countTokens": routes.COUNT}


def google_request():
    alias, method = pick(["alias", "a/b:c", "é"]), pick(list(PATHS))
    body = google_body()
    if method == "countTokens" and odds(0.5):
        inner = {"model": pick([alias, "models/" + alias, "models/" + alias, "other"]), **body} if odds(0.6) else body
        body = {spell("generateContentRequest"): inner}
    text = wire(damage(body, pick([0, 0, 0, 1, 1, 2, 3])))
    body = client_text(text)
    if body is ...:
        return None
    query = pick(["", "", "", "alt=sse", "alt=json", "alt=sse&alt=sse", "x=1&alt=s%73e", "alt", "alt="])
    request = SimpleNamespace(path_params={"model": alias}, query_params=QueryParams(query))
    try:
        chat = routes.translate(request, body, PATHS[method])
        want = {"body": compact(chat)}
        if method == "countTokens":
            want["tokens"] = routes.estimate(SimpleNamespace(family="openai", model="m"), chat).estimated_prompt_tokens
    except HTTPException as exc:
        want = refusal(exc)
    except Exception as exc:
        want = {"crash": type(exc).__name__}
    return {"alias": alias, "method": method, "query": query, "body": text, "want": want, "strange": list_id(body, {"name"})}


# Small things

def discovery():
    aliases = r.sample(["a", "b/c", "é", 'q"', "d:1", "e", "f"], r.randrange(8))
    methods = r.sample(list(PATHS), r.randrange(4))
    allowed = {PATHS[name] for name in methods}
    query = "&".join(f"{pick(['pageSize', 'pageToken', 'x'])}={pick(['0', '1', '2', '3', '7', '1000', '1001', '', 'x', '-1', '%31', '99999999999', '00002'])}"
                     for _ in range(r.randrange(4)))
    alias = pick([None, None, *aliases, "missing"])
    request = SimpleNamespace(path_params={} if alias is None else {"model": alias}, query_params=QueryParams(query))
    try:
        want = {"body": JSONResponse(routes.discovery(request, aliases, allowed)).body.decode()}
    except HTTPException as exc:
        want = refusal(exc)
    return {"aliases": aliases, "methods": methods, "query": query, "alias": alias, "want": want}


def credentials():
    names = ["x-goog-api-key", "X-Goog-Api-Key", "x-api-key", "authorization", "Authorization", "accept"]
    headers = r.sample(names, r.randrange(1, 3))
    query = pick(["", "", "", "alt=sse", "key=1", "alt=sse&key", "k%65y=1", "KEY=1", "monkey=1"])
    scope = {"type": "http", "headers": [(n.encode(), b"v") for n in headers], "query_string": query.encode()}
    try:
        request = routes._credentials(routes.Request(scope))
        found = [n.lower() for n, _ in request.scope["headers"] if n.lower() in (b"x-api-key", b"authorization")]
        want = {"found": found[0].decode()}
    except HTTPException as exc:
        want = refusal(exc)
    return {"headers": headers, "query": query, "want": want}


MODELS = [(family, model) for family in ("gemini", "openai", "anthropic") for model in sorted(direct_chat.text_models()[family])]


def support():
    family, model = pick(MODELS)
    listed = family
    if odds(0.4):
        family = pick(["vertex", "vertex_express", "xai", "openai", "gemini"])
    alias = pick(["a", "a/b", "a//b", "/a", "a/", "a b", "é", "a.b:c@d-e", "-a", "_a", "a/.b", "", "a\n"])
    return {"alias": alias, "family": family, "model": model, "listed": sorted(f for f, m in MODELS if m == model),
            "want": {"ok": bool(routes.supported(alias, SimpleNamespace(family=family, model=model)))}}


def error():
    kind, status = pick(["provider", "unsupported", "transport", "rejected", "contract"]), pick([400, 401, 403, 404, 413, 429, 500, 503, 529])
    detail = "private “text”"
    if kind == "provider":
        exc = NativeHTTPError(status, detail, headers=pick([{}, {"retry-after": "7"}]), fields=pick([{}, {"code": "c", "type": "t"}]))
    elif kind == "unsupported":
        status, exc = 400, GatewayError(400, detail)
    elif kind == "transport":
        exc = GatewayError(None, detail)
    elif kind == "contract":
        exc = UpstreamContractViolation(SimpleNamespace(
            code="unrequested_tool_calls", detail="the reply calls a tool but the request declared no tools", usage=None))
    else:
        exc = UnusableReply(detail)
    request = SimpleNamespace(scope={"type": "http", "path": "/v1/messages", "root_path": "", "headers": []}, headers={})
    response = error_response(request, exc, translated=True)
    headers = {k: v for k, v in response.headers.items() if k not in ("content-length", "content-type")}
    return {"kind": kind, "status": status, "detail": detail, "retry": exc.retry_after,
            "want": {"status": response.status_code, "headers": headers, "body": response.body.decode()}}


KINDS = [messages_request, preserved, messages_buffered, google_buffered, messages_stream, google_stream, google_request]
SMALL = [discovery, credentials, support, error]
for kind in KINDS + SMALL:
    made = 0
    while made < (COUNT if kind in KINDS else min(COUNT, 3000)):
        try:
            case = kind()
        except RecursionError:  # Damage can copy a deep value into itself.
            continue
        if case is not None:
            made += 1
            print(json.dumps({"op": kind.__name__, **case}))
