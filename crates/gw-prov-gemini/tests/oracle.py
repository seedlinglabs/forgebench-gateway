"""Drive the Python gateway with generated inputs and print what it does, one JSON line each.

    python3 oracle.py KIND SEED COUNT

Everything runs through ``native.invoke`` with only the network replaced, so the order of checks,
the sizing and the settlement evidence are Python's own.
"""

import asyncio
import base64
import copy
import json
import random
import sys

from forgebench_gateway.gateway_core.errors import GatewayError, UnusableReply
from forgebench_gateway.gateway_core.results import GatewayCompletion
from forgebench_gateway.providers import execution, native, transport
from forgebench_gateway.providers.chat_parameters import for_model
from forgebench_gateway.providers.gemini.replay import portable_history
from forgebench_gateway.providers.unit_execution import UnitCall
from forgebench_gateway.sse_frame import split_events

KIND, SEED, COUNT = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
R = random.Random(f"{KIND}:{SEED}")
EMBED = "/v1/embeddings"

MODELS = {
    "gemini": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-2.5-flash-lite", "gemini-3-flash-preview",
               "gemini-3.1-pro-preview", "gemini-3.1-flash-lite", "gemini-3.8-flash", "gemini-flash-latest",
               "gemini-pro-latest", "gemini-flash-lite-latest", "gemini-gemma-2-27b-it", "gemini-gemma-2-9b-it",
               "gemini-robotics-er-2-preview", "gemini-2.5-pro-preview-06-05"],
    "vertex": ["gemini-2.5-flash", "gemini-2.5-pro", "gemini-3.1-pro-preview", "gemini-3.8-flash-cyber"],
    "vertex_express": ["gemini-2.5-flash", "gemini-3-flash-preview", "gemini-3.8-flash", "gemini-robotics-er-2-preview"],
}
ODD_MODELS = ["gemini-1.5-pro", "gemini-3.-x", "gemini-3.10-", "gemini-3.10-a/b", "x/gemini-2.5-flash", "gemini-4-pro",
              "gemini-2.5-", "gemini-2.5-flash?x", "gemini-3", "", "gemini-omni-1.1-flash", "gemini-3x-pro"]
TEXTS = ["", " ", "a", "Hello", "héllo wörld", "日本語のテキスト", "😀 emoji", "line\nbreak\ttab", 'quote " back \\ slash/',
         "\x01\x1f\x7f", "null", "type", "object", "data:image/png;base64,AAAA", "DATA:IMAGE/x", "__thought__", "{", "{}",
         '{"a": 1}', ' {"a": 1.50, "b": [1e3, -0, 1E-7], "a": 2}', '{"k": NaN}', '{"k": "\\ud83d"}', '{"k": "\\ud83d\\ude00"}',
         "[1]", '"x"', "\u2028", "x" * 300, '{"a":{"b":{"c":null}},"é":"\\u00e9\\/"}', '\ufeff{"a":1}', '\u00a0{"a":1}']
SIGS = ["c2ln", "c2lnbmF0dXJl", "", "sig/+=", "é"]
IDS = ["call_1", "call_2", "call_1__thought__c2ln", "__thought__c2ln", "a__thought__", "", "x__thought__y__thought__z", "call_3"]
SCALARS = [None, True, False, 0, 1, -1, 2, 1.0, 1.5, -0.0, 1e20, 1e-7, 100000000000000000000, 0.1, "", "x", "auto", "none", "function",
           "object", "array", "string", "null", [], {}, ["a"], [None], {"a": 1}, {"type": "text"}, [[]], [{}], {"type": "object"}]


def text():
    return R.choice(TEXTS)


def maybe(p):
    return R.random() < p


# --- schemas -------------------------------------------------------------------------------------

NAMES = ["a", "b", "city", "type", "properties", "items", "strict", "enum", "$ref", "definitions", "anyOf", "é", "x y", "required",
         "title", "a\"b"]
PLAIN = ["a", "b", "c", "city", "name", "é", "x y", "title", "a\"b"]
DEFS = ["A", "B", "C", "Node", "é"]
TYPES = ["string", "integer", "number", "boolean", "object", "array", "null", "STRING", "Array", "OBJECT", "any"]


def ref():
    return {"$ref": R.choice(["#/$defs/", "#/definitions/", "", "x/"]) + R.choice(DEFS + ["Missing"])}


def schema(depth, wild):
    if depth <= 0 or maybe(0.12):
        return R.choice([{"type": R.choice(TYPES)}, {}, ref(), {"type": "string", "enum": ["a", "", "b"]}, {"type": "null"}])
    if maybe(0.15):
        out = ref()
        if maybe(0.2):
            out["description"] = "beside"
        return out
    out = {}
    kind = R.random()
    if kind < 0.75:
        out["type"] = R.choice(TYPES)
    elif kind < 0.9:
        out["type"] = R.choices(TYPES + ["object", "array", "null"], k=R.randint(0, 4))
    if maybe(0.5) or out.get("type") == "object":
        names = R.sample(NAMES if wild else PLAIN, R.randint(0, 4))
        out["properties"] = {n: schema(depth - 1, wild) for n in names}
        if maybe(0.5):
            out["required"] = names[:R.randint(0, 3)] if maybe(0.85) else None
    if maybe(0.2) or out.get("type") == "array" and maybe(0.7):
        out["items"] = schema(depth - 1, wild) if maybe(0.85) else {}
    for key in ("anyOf", "oneOf", "allOf"):
        if maybe(0.22 if key == "anyOf" else 0.08):
            out[key] = [R.choice([schema(depth - 1, wild), {"type": "null"}, {}]) for _ in range(R.randint(0 if wild else 1, 5))]
    for key, make in (
        ("enum", lambda: R.choices(["a", "", 1, None, "b", 1.5, True], k=R.randint(0, 4))),
        ("format", lambda: R.choice(["enum", "date-time", "int32", "email", None, 5] + ([[], {}] if wild else []))),
        ("title", lambda: R.choice(["T", "", None, "Long title"])), ("description", text),
        ("default", lambda: R.choice(SCALARS + [{"type": "array"}, [{"type": "array"}], [[{"type": "ARRAY"}]]])),
        ("additionalProperties", lambda: R.choice([False, True, {}, {"type": "string"}])), ("strict", lambda: R.choice([True, False, None])),
        ("nullable", lambda: True), ("minimum", lambda: R.choice([0, 1.0, 1e20])), ("maxLength", lambda: 5), ("pattern", lambda: "^\\d+$"),
        ("minItems", lambda: 1), ("maxItems", lambda: 3), ("minProperties", lambda: 1), ("const", lambda: "x"), ("$schema", lambda: "u"),
        ("propertyOrdering", lambda: ["b", "a"]), ("example", lambda: {"type": "array"}), ("examples", lambda: [1]),
        ("prefixItems", lambda: [{"type": "array"}]), ("not", lambda: {"type": "array", "strict": 1}),
    ):
        if maybe(0.07):
            out[key] = make()
    if maybe(0.12):
        out[R.choice(["$defs", "definitions"])] = {n: schema(depth - 1, wild) for n in R.sample(DEFS, R.randint(0, 3))}
    items = list(out.items())
    if maybe(0.5):
        R.shuffle(items)
    return dict(items)


def root_schema():
    wild = maybe(0.35)
    out = schema(R.randint(1, 5), wild)
    if maybe(0.55):
        out[R.choice(["$defs", "definitions"])] = {n: schema(R.randint(0, 3), wild) for n in R.sample(DEFS, R.randint(1, 5))}
    if maybe(0.02):
        for _ in range(R.randint(95, 105)):
            out = {"type": "object", "properties": {"d": out}} if maybe(0.5) else {"type": "array", "items": out}
    if maybe(0.15):
        mutate(out)
    return out


def places(value, found):
    if isinstance(value, dict):
        for k, v in value.items():
            found.append((value, k))
            places(v, found)
    elif isinstance(value, list):
        for i, v in enumerate(value):
            found.append((value, i))
            places(v, found)
    return found


def mutate(value):
    spots = places(value, [])
    if not spots:
        return
    parent, key = R.choice(spots)
    act = R.random()
    if act < 0.55:
        parent[key] = copy.deepcopy(R.choice(SCALARS)) if maybe(0.75) else text()
    elif act < 0.75:
        del parent[key]
    elif isinstance(parent, dict):
        if act < 0.9:
            parent[R.choice(NAMES + ["extra", "name", "role", "index", "error", "signature", "thought"])] = copy.deepcopy(R.choice(SCALARS))
        else:
            other, k = R.choice(spots)
            parent[key] = copy.deepcopy(other[k]) if k in other or isinstance(other, list) else None
    else:
        parent.insert(key, copy.deepcopy(parent[key]))


# --- chat ----------------------------------------------------------------------------------------

def content():
    roll = R.random()
    if roll < 0.6:
        return text()
    if roll < 0.95:
        return [{"type": "text", "text": text()} for _ in range(R.randint(0, 3))]
    return R.choice([None, [{"type": "image_url", "image_url": {"url": "https://x/y.png"}}], [{"type": "text", "text": "a", "x": 1}], 5, [5]])


def arguments():
    return R.choice(["{}", '{"a":1}', '{"a": 1.0, "b": "é\\n"}', "", None, "[1]", "{bad", '{"a":NaN}', '{"a":"\\ud800"}', '{"a":1e999}',
                     '{"b":[1,2,{"c":null}],"b":3}', '{"a":true}', "5", text()])


def tool_call(i):
    call = {"id": R.choice(IDS), "type": "function", "function": {"name": R.choice(["f", "g", "é", ""] if maybe(0.1) else ["f", "g"]), "arguments": arguments()}}
    if maybe(0.2):
        call["index"] = R.choice([i, i, 0, 1.0, "0"])
    if maybe(0.25):
        call["provider_specific_fields"] = {"thought_signature": R.choice(SIGS + [5, None])}
    if maybe(0.1):
        call["function"]["provider_specific_fields"] = {"thought_signature": R.choice(SIGS)}
    if maybe(0.1):
        call["function"]["parsed_arguments"] = R.choice([None, {"a": 1}])
    if maybe(0.05):
        call["type"] = R.choice(["custom", None])
        if maybe(0.5):
            del call["type"]
    return call


def assistant():
    msg = {"role": "assistant", "content": content() if maybe(0.7) else None}
    if maybe(0.5):
        msg["tool_calls"] = [tool_call(i) for i in range(R.randint(0, 3))] if maybe(0.95) else None
    for key, make in (
        ("reasoning_content", lambda: R.choice([None, "", "hm", "思考", 5])),
        ("thinking_blocks", lambda: R.choice([None, [], [{"type": "thinking", "thinking": text(), "signature": R.choice(SIGS)}],
                                              [{"type": "thinking", "thinking": "x"}], [{"type": "redacted_thinking"}]])),
        ("provider_specific_fields", lambda: R.choice([None, {}, {"thought_signatures": R.choices(SIGS, k=R.randint(0, 2))},
                                                       {"thought_signatures": "abc"}, {"thought_signatures": [5]}, {"refusal": None}])),
        ("images", lambda: R.choice([[], None, [1]])), ("refusal", lambda: R.choice([None, "no"])), ("annotations", lambda: R.choice([[], None, [1]])),
        ("audio", lambda: None), ("function_call", lambda: R.choice([None, {"name": "f", "arguments": "{}"}])), ("parsed", lambda: R.choice([None, {"a": 1}])),
        ("name", lambda: "bot"),
    ):
        if maybe(0.1):
            msg[key] = make()
    return msg


def messages():
    out = []
    for _ in range(R.randint(1, 6)):
        roll = R.random()
        if roll < 0.4:
            out.append({"role": "user", "content": content()})
        elif roll < 0.5:
            out.append({"role": R.choice(["system", "system", "developer"]), "content": content()})
        elif roll < 0.75:
            out.append(assistant())
        else:
            calls = [c["id"] for m in out for c in m.get("tool_calls") or []]
            msg = {"role": "tool", "tool_call_id": R.choice(calls) if calls and maybe(0.8) else R.choice(IDS + [5]), "content": content()}
            if maybe(0.3):
                msg["name"] = R.choice(["f", "", 7])
            out.append(msg)
    return out


def tool():
    fn = {"name": R.choice(["f", "g", "lookup"])}
    if maybe(0.5):
        fn["description"] = R.choice(["Find", "", None, "é"])
    if maybe(0.8):
        fn["parameters"] = root_schema() if maybe(0.85) else R.choice(["", None, "x", [], 5, {}])
    if maybe(0.2):
        fn["strict"] = True
    return {"type": "function", "function": fn}


def strict_format():
    schema = {"type": "object", "properties": {"a": {"type": "string"}, "b": {"type": R.choice(["integer", ["string", "null"]])}},
              "required": ["a", "b"], "additionalProperties": False}
    return {"type": "json_schema", "json_schema": {"name": R.choice(["answer", "a b", "x" * 65, "ok-1_"] if maybe(0.3) else ["answer"]), "strict": True, "schema": schema}}


OPTIONS = {
    "temperature": lambda: R.choice([0, 0.5, 1, 1.0, 2.5, "hot"]), "top_p": lambda: 0.9, "top_k": lambda: 40, "seed": lambda: 7,
    "max_tokens": lambda: R.choice([1, 100, 0, -5, 1.5, 10**25]), "max_completion_tokens": lambda: R.choice([64, 5000]), "n": lambda: R.choice([1, 2, 0]),
    "logprobs": lambda: True, "top_logprobs": lambda: 2, "frequency_penalty": lambda: 0.5, "presence_penalty": lambda: -0.5,
    "stop": lambda: R.choice(["END", ["a", "é"], [], 5]), "reasoning_effort": lambda: R.choice(["low", "medium", "high", "none", "minimal", "disable", "max", {"effort": "low"}, {"effort": "low", "summary": "auto"}, {}, True]),
    "response_format": lambda: R.choice([{"type": "json_object"}, {"type": "text"}, strict_format(), strict_format(), {"type": "json_object", "x": 1}]),
    "service_tier": lambda: R.choice(["default", "auto"]), "parallel_tool_calls": lambda: R.choice([True, False, "yes"]),
    "tool_choice": lambda: R.choice(["auto", "none", "required", {"type": "function", "function": {"name": "f"}}, "any", {"type": "auto"}]),
    "stream_options": lambda: R.choice([{"include_usage": True}, {"include_usage": False}, {}, {"include_usage": 1}, {"x": True}, []]),
    "user": lambda: "u", "verbosity": lambda: "low",
}


def chat_body():
    body = {"model": "public-alias", "messages": messages()}
    if maybe(0.3):
        body["stream"] = R.choice([True, True, False, None, 1] if maybe(0.2) else [True, False])
    if maybe(0.35):
        body["tools"] = [tool() for _ in range(R.randint(0, 3))]
    for key in R.sample(list(OPTIONS), R.choice([0, 0, 1, 1, 2, 3])):
        body[key] = OPTIONS[key]() if maybe(0.92) else None
    items = list(body.items())
    if maybe(0.3):
        R.shuffle(items)
    body = dict(items)
    if maybe(0.3):
        mutate(body)
    return body


# --- replies -------------------------------------------------------------------------------------

def meta():
    p, c, t, k = R.randint(0, 50), R.randint(0, 50), R.randint(0, 20), R.randint(0, 20)
    out = {"promptTokenCount": p, "candidatesTokenCount": c, "totalTokenCount": R.choice([p + c, p + c + t, p + c + t, p + c + t, 7])}
    if maybe(0.5):
        out["thoughtsTokenCount"] = t
    if maybe(0.4):
        out["cachedContentTokenCount"] = k
    if maybe(0.1):
        out["toolUsePromptTokenCount"] = R.choice([0, 5])
    for key in ("promptTokensDetails", "cacheTokensDetails", "candidatesTokensDetails"):
        if maybe(0.15):
            out[key] = R.choice([[{"modality": "TEXT", "tokenCount": 3}], [{"modality": "AUDIO", "tokenCount": 4}, {"modality": "AUDIO"}], [], None, 5, "x"])
    if maybe(0.12):
        out[R.choice(list(out))] = R.choice([-1, 1.0, "5", None, True, 10**22])
    if maybe(0.08):
        del out[R.choice(list(out))]
    return out


def part():
    roll = R.random()
    if roll < 0.55:
        out = {"text": text()}
    elif roll < 0.7:
        out = {"text": text(), "thought": True}
    elif roll < 0.95:
        out = {"functionCall": {"name": R.choice(["f", "é"]), "args": R.choice([{}, {"a": 1, "b": [1.50, "é\n\"\\", None, True]}, {"x": "\ud800"}, {"n": 1e22, "m": -0.0}, [1], "s"])}}
        if maybe(0.5):
            out["functionCall"]["id"] = R.choice(["fc-1", "", 5, "é"])
        if maybe(0.05):
            del out["functionCall"]["args"]
    else:
        out = {"inlineData": {"mimeType": "image/png", "data": "aGk="}}
    if maybe(0.25):
        out["thoughtSignature"] = R.choice(SIGS + ([5, {"a": 1}] if maybe(0.1) else []))
    return out


FINISH = ["STOP", "MAX_TOKENS", "SAFETY", "OTHER", "RECITATION", "NEW_REASON", "MALFORMED_FUNCTION_CALL", "IMAGE_SAFETY", "FINISH_REASON_UNSPECIFIED", " "]


def candidate(i, finish):
    out = {"content": {"role": "model", "parts": [part() for _ in range(R.randint(0, 3))]}}
    if maybe(0.8):
        out["index"] = i
    if finish:
        out["finishReason"] = R.choice(["STOP"] * 6 + FINISH)
    for key, make in (("groundingMetadata", lambda: R.choice([{"webSearchQueries": ["q"]}, {"groundingChunks": [{"maps": {}}]}, {"groundingChunks": [{"web": {}}]}, {}])),
                      ("safetyRatings", lambda: [{"category": "X", "p": 1.0}]), ("citationMetadata", lambda: {"c": []}), ("urlContextMetadata", lambda: {"u": 1})):
        if maybe(0.06):
            out[key] = make()
    return out


def reply(finish=True, usage=True):
    out = {"candidates": [candidate(i, finish) for i in range(R.choice([1, 1, 1, 1, 2, 0]))]}
    if maybe(0.9):
        out["modelVersion"] = R.choice(["gemini-2.5-flash", "gemini-x@001"])
    if maybe(0.85):
        out["responseId"] = R.choice(["resp-1", "resp-é", ""])
    if usage and maybe(0.9):
        out["usageMetadata"] = meta()
    if maybe(0.04):
        out["promptFeedback"] = R.choice([{"blockReason": "SAFETY"}, {}, None, {"safetyRatings": []}, "blockReason", ["blockReason"]])
    if maybe(0.03):
        out["error"] = R.choice([{"code": R.choice([400, 503, 200, "x", 429]), "message": R.choice(["Bad key sk-abcdefgh1234", None, "", "it's\n", {"a": ["x'y", 1.0]}])}, "text", None, 5, []])
    if maybe(0.12):
        mutate(out)
    return out


def dumped(value):
    return json.dumps(value, ensure_ascii=maybe(0.4), separators=R.choice([(",", ":"), (", ", ": ")])).encode("utf-8", "replace")


def buffered_reply():
    raw = dumped(reply())
    roll = R.random()
    if roll < 0.02:
        raw = raw[:R.randint(0, len(raw))]
    elif roll < 0.04 and raw:
        at = R.randrange(len(raw))
        raw = raw[:at] + R.choice([b"\xff", b"{", b'"', b"\\", b"\n", b"0", b"NaN"]) + raw[at + 1:]
    elif roll < 0.05:
        raw = b"\xef\xbb\xbf" + raw
    elif roll < 0.06:
        raw = raw.replace(b'"candidates"', b'"candidates":[],"candidates"', 1)
    return raw


def stream_reply():
    count = R.randint(1, 5)
    events = []
    for i in range(count):
        last = i == count - 1
        event = reply(finish=last and maybe(0.95) or maybe(0.05), usage=last or maybe(0.3))
        if maybe(0.8):
            event["candidates"] = event.get("candidates", [])[:1] if isinstance(event.get("candidates"), list) else event.get("candidates")
        events.append(dumped(event))
    if maybe(0.12):
        events.append(dumped({"usageMetadata": meta()}))
    if maybe(0.05):
        events.insert(R.randint(0, len(events)), R.choice([b"[DONE]", b"", b"{bad", b"[1]", b"null", b"\xff\xfe", b'{"a":1}']))
    out = b""
    end = R.choice([b"\n\n"] * 5 + [b"\r\n\r\n", b"\n\r\n"])
    for data in events:
        head = R.choice([b"data: "] * 8 + [b"data:", b"event: x\ndata: ", b": c\n\ndata: ", b"id: 1\r\ndata: ", b"odd line\ndata: ", b" data: ", b"data: \r"])
        if maybe(0.02):
            data = data.replace(b",", b",\ndata: ", 1)
        out += head + data + end
    if maybe(0.05):
        out = out[:-R.randint(1, 4)]
    if maybe(0.03):
        out += b": tail"
    return out


# --- running -------------------------------------------------------------------------------------

class Response:
    status_code = 200
    headers = {}

    def __init__(self, raw):
        self.content = raw

    def json(self):
        return json.loads(self.content)


class Opened:
    """The part of ``transport``'s stream that adapters use. One event per feed keeps every event before an error."""

    response = Response(b"")

    def __init__(self, raw, translate):
        pending = bytearray()
        self.frames = [f.raw for f in split_events(pending, raw)] + ([bytes(pending)] if pending else [])
        self.translate, self.ended = translate, False

    @property
    def usage_final(self):
        return self.translate.usage_final

    def __aiter__(self):
        return self

    async def __anext__(self):
        while self.frames:
            if chunk := self.translate.feed(self.frames.pop(0)):
                return chunk
        if not self.ended:
            self.ended = True
            if chunk := self.translate.finish():
                return chunk
        raise StopAsyncIteration

    async def aclose(self):
        self.frames, self.ended = [], True


def shown(exc):
    if not isinstance(exc, GatewayError):
        return {"crash": type(exc).__name__}
    return {"status": exc.status_code, "message": str(exc.detail).encode("utf-8", "replace").decode(), "rejected": isinstance(exc, UnusableReply)}


async def run(family, model, path, raw, answer):
    key = {"gemini": "test-key-1234567", "vertex": "ya29.test-token", "vertex_express": "test-express-key"}[family]
    place = (("project", "my-project"), ("location", "us-central1")) if family == "vertex" else ()
    seen = {}

    async def send(url, *, headers, content, timeout, secrets):
        seen["sent"] = {"url": url, "headers": sorted(headers.items()), "body": content.decode()}
        return Response(answer)

    async def open_stream(url, *, headers, content, timeout, secrets, translate):
        seen["sent"] = {"url": url, "headers": sorted(headers.items()), "body": content.decode()}
        return Opened(answer, translate)

    transport.send, transport.open_stream = send, open_stream

    async def admit(call):
        if isinstance(call, UnitCall):
            seen["call"] = {"units": int(call.estimated_quantity)}
        else:
            bound = call.prompt_bound
            seen["call"] = {
                "prompt": call.estimated_prompt_tokens, "completion": call.estimated_completion_tokens, "text": bound.text,
                "unbounded": bound.unbounded, "media": bool(bound.images or bound.pdf_pages or bound.audio_seconds or bound.audio_tokens or bound.audio_out), "cache_writes": bound.cache_writes, "requested": call.requested_output_tokens,
                "full": seen["full"](call),
            }

        async def finish(outcome):
            usage = getattr(outcome, "usage", None)
            if isinstance(call, UnitCall) and outcome.actual_quantity is not None and not outcome.usage_unverified:
                usage = {"prompt_tokens": outcome.prompt_tokens, "completion_tokens": 0}
            elif isinstance(call, UnitCall):
                usage = None
            seen["outcome"] = {"state": outcome.state, "usage": usage, "final": getattr(outcome, "usage_final", None)}
        return finish

    body = json.loads(raw)

    def full(call):
        try:
            sized = native._replayable(target, path, native._omit_null_options(target, path, body))
            return execution.full_input_tokens(call, sized)
        except Exception:
            return None
    seen["full"] = full
    target = native.Target(family, model, key, place)
    hooks = (None, admit) if path == EMBED else (admit, None)
    try:
        result = await native.invoke(target, path, body, {}, *hooks)
        if isinstance(result, GatewayCompletion):
            seen["reply"] = {"body": json.dumps(result.body)}
        elif result.chunks is None:
            seen["reply"] = {"body": json.dumps(result.json_body)}
        else:
            text = b""
            try:
                async for chunk in result.chunks:
                    text += chunk
                seen["reply"] = {"stream": text.decode()}
            except Exception as exc:  # noqa: BLE001
                seen["reply"] = {"stream": text.decode(), "error": shown(exc)}
    except Exception as exc:  # noqa: BLE001
        seen["reply"] = {"error": shown(exc)}
    del seen["full"]
    return seen


def pick():
    family = R.choice(["gemini", "gemini", "vertex", "vertex_express"])
    return family, R.choice(MODELS[family]) if maybe(0.97) else R.choice(ODD_MODELS)


GOOD = {"model": "public-alias", "messages": [{"role": "user", "content": "Hi"}]}
EMBED_MODELS = {"gemini": ["gemini-embedding-001", "text-embedding-004", "bad"], "vertex": ["text-embedding-005", "gemini-embedding-001", "textembedding-gecko@003", "text-multilingual-embedding-002"]}


def embed_case():
    family = R.choice(["gemini", "vertex"])
    model = R.choice(EMBED_MODELS[family])
    body = {"model": "public-alias", "input": R.choice([text(), [text() or "x" for _ in range(R.randint(1, 3))], "hello", ["a", "b"], [1, 2], [[1], [2, 3]], [], 5])}
    for key, values in (("encoding_format", ["float", "base64", "hex", None]), ("dimensions", [3, 0, "3", 1.0, True, 10**20]), ("stream", [False, True]),
                        ("task_type", ["RETRIEVAL_DOCUMENT", "RETRIEVAL_DOCUMENT", "RETRIEVAL_QUERY", "x", None]), ("input_type", ["RETRIEVAL_DOCUMENT", "CLASSIFICATION"]),
                        ("title", ["Doc", " ", "é\n", None, "t" * 3000000]), ("user", ["u"])):
        if maybe(0.18):
            body[key] = R.choice(values)
    if len(str(body.get("title"))) > 100 and maybe(0.95):
        body["title"] = "Short"
    count = len(body["input"]) if isinstance(body["input"], list) and body["input"] else 1
    size = R.randint(1, 4)

    def vector():
        return [R.choice([0.25, -0.5, 1, 1e-8, 0, 1e39 if maybe(0.05) else 2.5, R.random()]) for _ in range(size)]
    if family == "vertex":
        answer = {"predictions": [{"embeddings": {"values": vector(), "statistics": {"token_count": R.choice([2, 3.0, 4, 2.5 if maybe(0.1) else 5])}}} for _ in range(count)]}
    else:
        rows = [{"values": vector()} for _ in range(count)]
        answer = {"embedding": rows[0]} if count == 1 else {"embeddings": rows}
        if maybe(0.8):
            p = R.randint(0, 9)
            answer["usageMetadata"] = R.choice([{"promptTokenCount": p, "totalTokenCount": p}, {"promptTokenCount": p, "totalTokenCount": p + 1}, {"totalTokenCount": p}, {}, {"promptTokenCount": 5, "totalTokenCount": 2}])
    if maybe(0.25):
        mutate(answer)
    return family, model, body, dumped(answer)


def history_case():
    out = []
    for _ in range(R.randint(1, 5)):
        if maybe(0.5):
            calls = [{"id": R.choice(["c1", "c2", "c1__thought__s1", "c2__thought__s1", "c3__thought__s2", "__thought__s1"]), "type": "function",
                      "function": {"name": "f", "arguments": "{}"}} for _ in range(R.randint(0, 3))]
            for call in calls:
                if maybe(0.4):
                    call["provider_specific_fields"] = R.choice([{"thought_signature": "s1"}, {"thought_signature": "s2", "x": 1}, {}, {"thought_signature": 5}])
                if maybe(0.1):
                    call["function"]["provider_specific_fields"] = {"thought_signature": "s1"}
            msg = {"role": "assistant", "content": text(), "images": [], "reasoning_content": "r", "thinking_blocks": [{"type": "thinking", "thinking": "t", "signature": R.choice(["s1", "zz"])}],
                   "provider_specific_fields": {"thought_signatures": R.choice([["s1"], ["s1", "s2"], [], ["s1", "s1"], None, [""]])}, "tool_calls": calls}
            for key in list(msg):
                if key != "role" and maybe(0.2):
                    del msg[key]
            out.append(msg)
            for call in calls:
                if maybe(0.8):
                    out.append({"role": "tool", "tool_call_id": call["id"], "content": "ok"})
        else:
            out.append({"role": R.choice(["user", "tool", "system"]), "content": "x", "tool_call_id": "c1"})
    if maybe(0.25):
        mutate(out)
    return out


async def main():
    if KIND == "options":
        from forgebench_gateway.providers.direct_chat import text_models
        for family in MODELS:
            for model in sorted(set(MODELS[family]) | set(ODD_MODELS) | {m for m in text_models().get(family, ()) if m.startswith(("gemini", "deep"))}):
                found = for_model(family, model)
                print(json.dumps({"family": family, "model": model, "options": None if found is None else sorted(found)}))
        return
    for _ in range(COUNT):
        if KIND == "history":
            value = history_case()
            line = {"input": json.dumps(value)}
            try:
                new = portable_history(value)
                line["output"] = None if new is value else json.dumps(new)
            except ValueError as exc:
                line["error"] = str(exc)
            print(json.dumps(line))
            continue
        path, answer = execution.CHAT, b"{}"
        if KIND == "schema":
            family, model = "gemini", "gemini-2.5-flash"
            body = {**GOOD, "tools": [{"type": "function", "function": {"name": "f", "parameters": root_schema()}}]}
        elif KIND == "request":
            family, model = pick()
            body = chat_body()
        elif KIND == "reply":
            family, model = pick()
            body, answer = GOOD, buffered_reply()
        elif KIND == "stream":
            family, model = pick()
            body, answer = {**GOOD, "stream": True}, stream_reply()
        else:
            path = EMBED
            family, model, body, answer = embed_case()
        raw = json.dumps(body, ensure_ascii=maybe(0.3))
        seen = await run(family, model, path, raw, answer)
        if KIND == "request" and maybe(0.7):
            # Most random requests are refused. Prefer some that are not.
            for _ in range(20):
                if "sent" in seen:
                    break
                family, model = pick()
                raw = json.dumps(chat_body(), ensure_ascii=maybe(0.3))
                seen = await run(family, model, path, raw, answer)
        print(json.dumps({"family": family, "model": model, "body": raw, "answer": base64.b64encode(answer).decode(), **seen}))


asyncio.run(main())
