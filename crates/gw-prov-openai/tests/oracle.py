"""Compare this crate with the Python functions it replaces, on random and damaged input.

    python3 tests/oracle.py ORACLE SEED REQUESTS REPLIES STREAMS [--show N]

ORACLE is the built `examples/oracle`. Each request goes through both ways of the crate. The
result must be the same status, message, provider body (values and member order) and sizes.
Known differences are counted by name, see `expected`. Anything else fails.
"""

import asyncio
import collections
import copy
import json
import logging
import random
import re
import struct
import subprocess
import sys

import httpx

from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.providers import (
    chat_parameters, customer_gateway, direct_chat, execution, native, openai_chat, transport,
)
from forgebench_gateway.providers.gemini.replay import portable_history
from forgebench_gateway.providers.request_json import strict_json

KEY = "oracle-key-1"
SHARED = {
    "openai": sorted(openai_chat._openai_registry()) + ["gpt-9", "gpt-6.2-sol", "gpt-6.2-search-api", "whisper-1"],
    "vultr": ["llama-3", "gpt-oss", "o3-like", "ft:x", "org/gpt-5-mini"],
    "openrouter": ["anthropic/claude-sonnet-4", "openai/gpt-4o", "z-ai/glm", "Google/GEMINI-2"],
    "openai_compatible": ["own-model", "Modèle \"7\""],
}
TARGETS = [(f, m) for f, models in {**SHARED, **direct_chat.MODELS}.items() for m in sorted(models)]
WEIGHTS = [1 if f == "openai" else 3 for f, _ in TARGETS]


class Oracle:
    def __init__(self, path):
        self.child = subprocess.Popen([path], stdin=subprocess.PIPE, stdout=subprocess.PIPE)

    def ask(self, *fields):
        fields = [f.encode() if isinstance(f, str) else bytes(f) for f in fields]
        message = struct.pack("<I", len(fields)) + b"".join(struct.pack("<I", len(f)) + f for f in fields)
        self.child.stdin.write(message)
        self.child.stdin.flush()
        return [self._read(self._number()) for _ in range(self._number())]

    def _number(self):
        return struct.unpack("<I", self._read(4))[0]

    def _read(self, size):
        data = self.child.stdout.read(size)
        if len(data) != size:
            raise SystemExit(f"the oracle died with {self.child.wait()}")
        return data


# --- inputs ----------------------------------------------------------------------------------

TEXTS = [
    "Hello", "", " ", "Wörld 🌍", "日本語のテキスト", "line\nbreak\t\"q\" \\ /", "\u0000\u001f\u007f", "привет мир",
    "sk-abcdefgh12345", "x" * 300, "a", "null", "\u2028",
]
IDS = ["call_1", "call_2", "abcdefgh1", "t00000000", "t00000001", "", "null", "ünïcödé12", "c1__thought__SIG", "c1"]
JUNK = [None, True, False, 0, 1, -1, 1.0, 0.5, 2**70, "", "text", [], {}, [None], {"a": None}, [1, "a"], {"cache_control": {}}]
PATTERNS = [
    "^a+$", "(", "[a-z]{2,4}", "a{2,1}", r"\d{3}", r"\p{L}", "(?<n>x)", "(?P<n>x)(?P=n)", "(?i)x", "x(?i)", r"\1", r"(x)\1",
    "(?<=ab)c", "(?<=a*)c", "a{4294967296}", "*", "[z-a]", "[]", "[]]", r"\Z", r"\z", "(?>a)", "a++", "a**", "",
]
CACHE = {"type": "ephemeral"}


class Maker:
    def __init__(self, seed):
        self.r = random.Random(seed)

    def text(self):
        return self.r.choice(TEXTS) if self.r.random() < 0.9 else "".join(
            chr(self.r.choice([self.r.randrange(32, 127), self.r.randrange(160, 0xD000), 0x1F600])) for _ in range(self.r.randrange(40)))

    def maybe(self, chance):
        return self.r.random() < chance

    def pattern(self):
        if self.maybe(0.5):
            return self.r.choice(PATTERNS)
        alphabet = ["a", "b", "(", ")", "[", "]", "{", "}", "*", "+", "?", "|", "\\", "^", "$", ".", ",", "-", "1", "2", "0", ":",
                    "=", "!", "<", ">", "P", "n", "i", "x", "#", " ", "(?", "(?:", "(?P<n>", "(?P=n)", "(?<=", "(?<!", "(?=",
                    "(?(1)", "(?i", "\\1", "\\b", "\\d", "\\x4", "\\u00e9", "\\07", "[^", "a-z", "{2}", "{1,3}", "é", "(?x)", "\\400", "(?#"]
        return "".join(self.r.choice(alphabet) for _ in range(self.r.randrange(1, 9)))

    def schema(self, depth=0):
        r, out = self.r, {}
        out["type"] = r.choice(["object", "string", "array"])
        for _ in range(r.randrange(4)):
            key = r.choice(["properties", "pattern", "patternProperties", "items", "anyOf", "default", "additionalProperties",
                            "enum", "$defs", "not", "description", "required", "prefixItems", "if", "const", "x-extra"])
            child = (lambda: self.schema(depth + 1)) if depth < 3 else (lambda: {})
            if key == "pattern":
                out[key] = self.pattern() if self.maybe(0.95) else r.choice(JUNK)
            elif key in ("properties", "$defs", "patternProperties"):
                out[key] = {(self.pattern() if key == "patternProperties" else r.choice("abc")): child() for _ in range(r.randrange(3))}
            elif key in ("anyOf", "prefixItems"):
                out[key] = [child() for _ in range(r.randrange(3))]
            elif key in ("items", "additionalProperties", "not", "if"):
                out[key] = r.choice([child(), [child()], True])
            elif key == "default":
                out[key] = r.choice([{"pattern": "("}, None, 1.5, "é"])
            else:
                out[key] = r.choice([["a"], "text", None])
        if self.maybe(0.03):
            out["cache_control"] = CACHE
        return out

    def tool(self):
        function = {"name": self.r.choice(["lookup", "f", "get_weather"])}
        if self.maybe(0.8):
            function["parameters"] = self.schema() if self.maybe(0.6) else {
                "type": "object", "properties": {"a": {"type": "string"}}, "required": ["a"]}
        if self.maybe(0.3):
            function["description"] = self.text()
        if self.maybe(0.2):
            function["strict"] = self.r.choice([True, False, None])
        tool = {"type": "function", "function": function}
        if self.maybe(0.05):
            tool["cache_control"] = CACHE
        if self.maybe(0.03):
            tool["type"] = self.r.choice(["custom", None, 1])
        if self.maybe(0.02):
            del tool["function"]
        return tool

    def call(self, index):
        call = {"id": self.r.choice(IDS), "type": "function", "function": {
            "name": "lookup", "arguments": self.r.choice(['{"a":"é"}', "{}", "", "{bad"])}}
        if self.maybe(0.15):
            call["index"] = self.r.choice([index, index, 5, "0", 0.0])
        if self.maybe(0.1):
            call["function"]["parsed_arguments"] = {"a": 1}
        if self.maybe(0.05):
            call["function"]["provider_specific_fields"] = {"thought_signature": self.r.choice(["SIG", "OTHER"])}
        if self.maybe(0.03):
            call["provider_specific_fields"] = self.r.choice([{"thought_signature": "SIG"}, {"thought_signature": "SIG", "b": 1}, None])
        if self.maybe(0.03):
            del call[self.r.choice(list(call))]
        return call

    def parts(self):
        out = []
        for _ in range(self.r.randrange(4)):
            kind = self.r.random()
            if kind < 0.75:
                part = {"type": "text", "text": self.text()}
            elif kind < 0.9:
                image = {"url": self.r.choice(["https://example.com/a.png", "data:image/png;base64,iVBORw0KGgo="])}
                if self.maybe(0.4):
                    image["detail"] = self.r.choice(["low", "high"])
                if self.maybe(0.3):
                    image["format"] = "image/png"
                part = {"type": "image_url", "image_url": image if self.maybe(0.7) else image["url"]}
            else:
                part = self.r.choice([{"type": "file", "file": {}}, {"type": "text"}, {"type": "text", "text": None}, "text", {}, {"type": "image_url"}])
            if isinstance(part, dict) and self.maybe(0.1):
                part["cache_control"] = self.r.choice([CACHE, None])
            out.append(part)
        return out

    def message(self):
        r = self.r
        role = r.choices(["user", "assistant", "tool", "system", "developer"], [6, 5, 2, 2, 1])[0]
        message = {"role": role, "content": self.text()}
        if role == "tool" and self.maybe(0.97):
            message["tool_call_id"] = r.choice(IDS)
        if role == "assistant":
            if self.maybe(0.45):
                message["tool_calls"] = [self.call(i) for i in range(r.randrange(3))]
                if self.maybe(0.6):
                    message["content"] = None
                if self.maybe(0.05):
                    del message["content"]
            if self.maybe(0.2):
                message["reasoning_content"] = r.choice(["thinking é", "", None, "a\nb", 5])
            for name, values in {
                "refusal": [None, "no", ""], "annotations": [None, [], [{"a": 1}]], "audio": [None, {"id": "a"}],
                "function_call": [None, {"name": "f", "arguments": "{}"}], "parsed": [None, {"a": 1}],
                "provider_specific_fields": [None, {}, {"refusal": None}, {"refusal": "x"}, {"thought_signatures": ["SIG"]},
                                             {"thought_signatures": ["SIG"], "b": 1}, {"thought_signatures": [1]}],
                "thinking_blocks": [[], [{"type": "thinking", "thinking": "hmm", "signature": "SIG"}], [{"type": "thinking", "thinking": "hmm"}]],
                "images": [[]], "tool_calls": [None, []],
            }.items():
                if self.maybe(0.06):
                    message[name] = r.choice(values)
        elif self.maybe(0.05):
            message[r.choice(["tool_calls", "reasoning_content", "thinking_blocks"])] = r.choice([[], None, "x", [self.call(0)]])
        if role != "tool" and self.maybe(0.2):
            message["content"] = self.parts()
        if self.maybe(0.05):
            message["name"] = r.choice(["Ann", None])
        if self.maybe(0.05):
            message["cache_control"] = r.choice([CACHE, None])
        if self.maybe(0.03):
            items = list(message.items())
            r.shuffle(items)
            message = dict(items)
        if self.maybe(0.02):
            message[r.choice(["role", "content", "x"])] = r.choice(JUNK)
        return message

    def options(self, model):
        r = self.r
        choices = {
            "temperature": [0, 1, 1.0, 0.7, None, True, "1", 2], "top_p": [0.5, None, 1], "n": [1, 2, None, 0, 1.0],
            "stop": [["END"], "x", None], "max_tokens": [16, 4096, None, 0, 1.5, "9", 2**70], "max_completion_tokens": [32, 9000, None],
            "presence_penalty": [0.1], "frequency_penalty": [0.1, None], "logit_bias": [{"1": -1}], "logprobs": [True, False],
            "top_logprobs": [2], "seed": [7, None], "tool_choice": [
                "auto", "none", "required", None, {"type": "function", "function": {"name": "lookup"}}, {"function": {"name": "f"}, "type": "function"}, {"type": "x"}],
            "response_format": [{"type": "json_object"}, {"type": "text"}, None, "x", {"type": "json_schema", "json_schema": {
                "name": r.choice(["answer", "bad name", ""]), "strict": r.choice([True, True, False]),
                "schema": {"type": "object", "properties": {"é": {"type": "string"}}}}}],
            "parallel_tool_calls": [True, False], "service_tier": ["flex"], "store": [True, False], "prompt_cache_key": ["k"],
            "safety_identifier": ["s"], "user": ["u", None], "reasoning_effort": ["low", "medium", "high", "max", "none", "xhigh", None, {}, 1],
            "verbosity": ["low", "medium", None], "stream_options": [{}, {"include_usage": True}, {"include_usage": False}, {"include_obfuscation": False}, None, [], {"x": 1}],
            "metadata": [{"a": "b"}], "web_search_options": [{}, {"search_context_size": "low"}, {"search_context_size": "x"}],
            "source": ["s", None, 1], "trace_id": ["t"], "unknown": [None, 1], "transforms": [["middle-out"]], "modalities": [["text"]],
        }
        likely = ["temperature", "max_tokens", "max_completion_tokens", "reasoning_effort", "tool_choice", "stream_options", "user", "response_format"]
        out = {}
        for _ in range(r.choice([0, 0, 1, 1, 2, 3, 5])):
            name = r.choice(likely if self.maybe(0.5) else list(choices))
            out[name] = r.choice(choices[name][:3] if self.maybe(0.6) else choices[name])
        return out

    def body(self, model):
        r = self.r
        body = {"model": "alias", "messages": [self.message() for _ in range(r.choice([1, 1, 2, 3, 5, 8]))], **self.options(model)}
        if self.maybe(0.35):
            body["tools"] = [self.tool() for _ in range(r.choice([0, 1, 1, 2, 3]))]
        if self.maybe(0.4):
            body["stream"] = r.choice([True, True, True, False, None])
        if self.maybe(0.3):
            items = list(body.items())
            r.shuffle(items)
            body = dict(items)
        if self.maybe(0.03):
            body[r.choice(["messages", "tools", "stream", "stream_options", "tool_choice"])] = r.choice(JUNK)
        if self.maybe(0.03):
            self.damage(body)
        return body

    def damage(self, tree):
        """Put something wrong somewhere inside."""
        holders, pending = [], [tree]
        while pending:
            value = pending.pop()
            if isinstance(value, (dict, list)):
                if value:
                    holders.append(value)
                pending.extend(value.values() if isinstance(value, dict) else value)
        holder = self.r.choice(holders)
        key = self.r.choice(list(holder) if isinstance(holder, dict) else range(len(holder)))
        if holder is not tree or key != "model":
            holder[key] = copy.deepcopy(self.r.choice(JUNK))

    def dump(self, tree):
        r = self.r
        text = json.dumps(tree, ensure_ascii=self.maybe(0.3), separators=r.choice([(",", ":"), (", ", ": "), (" ,\n", " :\t")]))
        return text.encode("utf-8", "surrogatepass")

    # replies

    def usage(self):
        prompt, completion = self.r.randrange(50), self.r.randrange(50)
        out = {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}
        if self.maybe(0.2):
            out[self.r.choice(list(out))] = self.r.choice(JUNK)
        return out if self.maybe(0.95) else self.r.choice(JUNK)

    def said(self):
        out = {"role": "assistant", "content": self.text()}
        for name, values in {"reasoning": ["why é", None, {}], "reasoning_content": ["x", None], "refusal": [None], "function_call": [None, {"name": "f"}],
                             "tool_calls": [None, [], [{"index": 0, "id": "c", "model": "inner", "usage": None}]], "annotations": [[{"model": "gpt-up"}]]}.items():
            if self.maybe(0.08):
                out[name] = self.r.choice(values)
        return out

    def reply(self, holder="message"):
        r = self.r
        out = {"id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": r.choice(["gpt-up", "gpt-up", "alias", "é", None, 3]),
               "choices": [{"index": i, holder: self.said(), "finish_reason": r.choice([None, "stop"])} for i in range(r.choice([1, 1, 1, 0, 2]))]}
        if self.maybe(0.6 if holder == "message" else 0.2):
            out["usage"] = self.usage()
        if holder == "delta" and self.maybe(0.3):
            out["usage"] = None
        if self.maybe(0.05):
            out["error"] = r.choice([{"message": "bad " + KEY, "code": r.choice([429, 200, "x", 500.0])}, {"a": [1.5, None, True, "it's"]}, "text", None, {"message": {"b": "é\u00ad"}}])
        if self.maybe(0.05):
            out["_studio_response_cost_usd"] = 0.1
        if self.maybe(0.05):
            out.pop(r.choice(list(out)))
        if self.maybe(0.05):
            out["choices"] = r.choice(JUNK)
        if self.maybe(0.1):
            items = list(out.items())
            r.shuffle(items)
            out = dict(items)
        if self.maybe(0.05) and out:
            self.damage(out)
        return out

    def spoil(self, data):
        """Change the bytes, so that most of the results are not JSON."""
        data, r = bytearray(data), self.r
        for _ in range(r.randrange(1, 3)):
            at = r.randrange(len(data) + 1)
            kind = r.randrange(6)
            if kind == 0:
                del data[at:]
            elif kind == 1:
                del data[at:at + r.randrange(1, 4)]
            elif kind == 2:
                data[at:at] = r.choice([b'"', b"\\", b"{", b"}", b"]", b",", b":", b"0", b"-", b" ", b"\n", b"\xff", b"\xe2\x82", b"\\ud800", b"\\u12", b"NaN", b"\x01"])
            elif kind == 3:
                data[at:at] = r.choice([b'"a":1,"a":2,', b'"model":"x",', b'"usage":null,', b"1e999,", b"[" * 50])
            elif kind == 4 and at < len(data):
                data[at] = r.randrange(256)
            else:
                data += r.choice([b" ", b"x", b"{}", b"\n\n"])
        return bytes(data)

    def stream(self):
        r, out = self.r, []
        end = r.choices(["\n\n", "\r\n\r\n", "\n\r\n"], [20, 2, 1])[0]
        for _ in range(r.randrange(1, 7)):
            event = self.reply("delta")
            if self.maybe(0.7):
                event["model"] = "gpt-up"
            data = json.dumps(event, ensure_ascii=self.maybe(0.3), separators=r.choice([(",", ":"), (",", ":"), (", ", ": ")])).encode("utf-8", "surrogatepass")
            if self.maybe(0.07):
                data = self.spoil(data)
            if self.maybe(0.05):
                data = b'{"error":' + json.dumps(r.choice(["x", {"message": "no " + KEY, "code": 503}, {"message": None}, None])).encode() + b"}"
            if self.maybe(0.05):
                data = data.replace(b",", r.choice([b",\ndata: ", b",\r\ndata:", b",\n:x\ndata: ", b",\r"]), 2)
            head = r.choice([b"data: "] * 12 + [b"data:", b"event: x\ndata: ", b"id: 1\r\ndata: ", b": note\ndata: ", b" data: ", b"\xef\xbb\xbfdata: "])
            out.append(head + data + end.encode())
            if self.maybe(0.05):
                out.append(r.choice([b": ping", b"event: x", b"data:", b"", b"data: {}", b"data: []"]) + end.encode())
        if self.maybe(0.4):
            out.append(b"data: " + json.dumps({"id": "u", "model": "gpt-up", "choices": [], "usage": self.usage()}).encode() + end.encode())
        if self.maybe(0.8):
            out.append(b"data: [DONE]" + end.encode())
        if self.maybe(0.05):
            out.append(r.choice([b"data: tail", b'data: {"model":"gpt-up"}', b"\n", b'data: {"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2},"choices":[]}']))
        return out


# --- what Python does ------------------------------------------------------------------------

class Refused(Exception):
    def __init__(self, kind, status, message, proof="unknown"):
        self.fields = ["error", kind, str(status), message, proof]


def target(family, model):
    where = (("host", "chat.example.com"),) if family == "openai_compatible" else ()
    return native.Target(family, model, KEY, where)


def python_request(family, model, raw, bridged):
    try:
        body = strict_json(raw)
    except (ValueError, RecursionError):
        raise Refused("request", 400, "Expected JSON") from None
    for field in ("source", "trace_id"):
        value = body.pop(field, None)
        if value is not None and not isinstance(value, str):
            raise Refused("request", 400, f"Expected a string for {field}")
    where = target(family, model)
    # The gateway does this for Chat requests only, not for Messages requests that go through Chat.
    if not bridged and family in ("openai", "mistral") and isinstance(body.get("messages"), list):
        try:
            body = {**body, "messages": portable_history(body["messages"])}
        except ValueError as exc:
            raise Refused("request", 400, str(exc)) from None
    try:
        body = native._omit_null_options(where, execution.CHAT, body)
        native._validated_handler(where, execution.CHAT, body, None, None)
        body = native._replayable(where, execution.CHAT, body)
        adapter, kind, upstream = native._chat_request(where, body)
        call = execution.Call.from_request(execution.CHAT, "alias", kind.name, body.get("stream", False), upstream)
        full = execution.full_input_tokens(call, upstream)
    except openai_chat.UnknownChatModel:
        raise Refused("request", 400, "Model is not in the bundled OpenAI Chat catalog") from None
    except openai_chat.HandBack:
        raise Refused("request", 400, "Unsupported chat parameters for this model") from None
    except GatewayError as exc:
        raise Refused("adapter", exc.status_code, exc.detail) from None
    bound = call.prompt_bound
    requested = call.requested_output_tokens
    if requested is not None:
        requested = min(requested, 2**64 - 1)  # Ours stops there. No budget covers either.
    media = bool(bound.images or bound.pdf_pages or bound.audio_seconds or bound.audio_tokens or bound.audio_out)
    numbers = [call.estimated_prompt_tokens, call.estimated_completion_tokens, bound.text, bound.unbounded, media,
               bound.cache_writes, requested, full]
    return adapter._url(kind), kind.accept, upstream, numbers


async def python_reply(family, tools, alias, raw):
    kind = customer_gateway.build_request(target(family, "m"), {"messages": [{"role": "user", "content": "a"}], "model": alias})[0] \
        if family == "openai_compatible" else openai_chat.FAMILIES[family]

    async def send(*args, **kwargs):
        return httpx.Response(200, content=raw)

    transport.send, original = send, transport.send
    seen = []

    async def admit(call):
        async def finish(outcome):
            seen.append(outcome)
        return finish

    adapter = openai_chat.OpenAIChatSender(standalone_contract="enforce")
    payload = {"model": alias, "messages": [], **({"tools": [1]} if tools else {})}
    call = execution.Call.from_request(execution.CHAT, alias, family, False, {"model": "m", "messages": []})
    try:
        result = await execution.execute(call, admit, lambda: adapter.send_chat(payload, kind, {}, KEY, timeout=5))
    except GatewayError as exc:
        kind = "rejected" if exc.reply_rejected else "provider"
        # A reply that broke the contract is still charged, by the usage it reported.
        raise Refused(kind, exc.status_code, exc.detail, python_proof(seen[0], buffered=True)) from None
    finally:
        transport.send = original
    proof = python_proof(seen[0], buffered=True)
    try:
        json.dumps(result.body, ensure_ascii=False, allow_nan=False).encode()
    except (ValueError, RecursionError):
        raise Refused("rejected", 502, "Upstream response could not be encoded as JSON", proof) from None
    return result.body, f"{seen[0].state} {proof}"


def python_proof(outcome, *, buffered=False):
    usage = outcome.usage
    # gw-wire takes no counter beyond 64 bits, see its README.
    count = lambda v: type(v) is int and 0 <= v < 2**64  # noqa: E731
    if (
        not isinstance(usage, dict) or outcome.usage_unverified
        or not (buffered or outcome.usage_final)
        or not all(count(usage.get(k)) for k in ("prompt_tokens", "completion_tokens"))
        or not count(total := usage.get("total_tokens", usage["prompt_tokens"] + usage["completion_tokens"]))
        or total != usage["prompt_tokens"] + usage["completion_tokens"]
    ):
        return "unknown"
    return f"final {usage['prompt_tokens']} {usage['completion_tokens']}"


async def python_stream(family, alias, chunks):
    """Python's relay, fed with whole events. Returns the output, the outcome and the error."""
    relay, out, error = openai_chat._Relay(alias, secrets=(KEY,)), [], None
    try:
        for chunk in chunks:
            out.append(relay.feed(chunk))
        out.append(relay.finish())
    except GatewayError as exc:
        error = ["error", "rejected" if exc.reply_rejected else "provider", str(exc.status_code), exc.detail, "unknown"]
    seen = []

    async def finish(outcome):
        seen.append(outcome)

    async def replay():
        for chunk in out:
            if chunk:
                yield chunk

    call = execution.Call.from_request(execution.CHAT, alias, family, True, {"model": "m", "messages": []})
    async for _ in execution._ObservedStream(replay(), call, finish):
        pass
    return b"".join(out), f"{seen[0].state} {python_proof(seen[0])}", error


# --- comparison ------------------------------------------------------------------------------

def same(a, b):
    """Equal JSON values with equal member order. 1 and 1.0 differ, 1.0 and 1.00 don't."""
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        return list(a) == list(b) and all(same(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(map(same, a, b))
    return a == b or a != a and b != b


def pairs(raw):
    """A strict reading of our own output: no repeated names."""
    return strict_json(raw)


def loose(value):
    return json.loads(value.decode("utf-8", "replace") if isinstance(value, bytes) else value)


def frames(data):
    """Events as (other lines, value)."""
    from forgebench_gateway.providers.streams import SseEvents
    events = SseEvents()
    found = events.feed(data)
    tail = events.finish()
    out = []
    for frame in [*found, *([tail] if tail else [])]:
        rest = [line for line in frame.raw.splitlines() if not line.strip().startswith(b"data:") and line]
        try:
            value = loose(frame.data or b"")
        except (ValueError, RecursionError):
            # Not one JSON value, so compare it line by line.
            value = []
            for line in frame.raw.splitlines():
                try:
                    value.append(loose(line.strip().removeprefix(b"data:")))
                except (ValueError, RecursionError):
                    value.append(line)
        out.append((rest, value))
    return out


def without_keys(value):
    """Python passes on some errors as they are. We hide keys in them, see INTERFACE_NOTES.md."""
    if isinstance(value, dict):
        return {without_keys(k): without_keys(v) for k, v in value.items()}
    if isinstance(value, list | tuple):
        return type(value)(map(without_keys, value))
    if isinstance(value, bytes):
        return without_keys(value.decode("utf-8", "replace")).encode()
    return re.sub(KEY + r"|\bsk-[A-Za-z0-9_-]{8,}", "***", value) if isinstance(value, str) else value


def expected(python_error, answer, raw):
    """Name a known and wanted difference, or return None."""
    if isinstance(python_error, Exception) and answer[0] == b"error" and answer[2] == b"400":
        return f"Python crashes ({type(python_error).__name__}), we refuse with 400"
    return None


class Run:
    def __init__(self, oracle, show):
        self.oracle, self.show = oracle, show
        self.counts, self.bad = collections.Counter(), collections.Counter()

    def differ(self, what, *details):
        self.bad[what] += 1
        if self.bad[what] <= self.show:
            print(f"--- {what}")
            for detail in details:
                print("   ", repr(detail)[:1500])

    def request(self, family, model, raw, bridged=False):
        self.counts["requests"] += 1
        self.counts["requests from the Messages bridge"] += bridged
        answer = self.oracle.ask("request", family, model, raw, "true" if bridged else "false")
        cut = 1 + answer[0][0]
        ways = {"plain": answer[1:cut], "tree": answer[cut:]}
        try:
            wanted, crash = python_request(family, model, raw, bridged), None
        except Refused as exc:
            wanted, crash = [f.encode() for f in exc.fields], None
            wanted[4] = b"unknown"
        except Exception as exc:  # noqa: BLE001 - what crashes Python must be refused here
            wanted, crash = None, exc
        for way, got in ways.items():
            if crash is not None:
                name = expected(crash, got, raw)
                if name is None:
                    self.differ(f"{way}: Python crashes", family, model, raw, crash, got)
                elif way == "plain":
                    self.counts[name] += 1
                continue
            if isinstance(wanted, list):
                self.counts["refused"] += way == "plain"
                if got != wanted:
                    self.differ(f"{way}: refusal", family, model, raw, wanted, got)
                continue
            url, accept, upstream, numbers = wanted
            if got[0] != b"ok":
                self.differ(f"{way}: refused", family, model, raw, got)
                continue
            if way == "plain":
                self.counts["accepted"] += 1
                self.counts["accepted without a tree"] += got[5] == b"true"
            if got[1:3] != [url.encode(), accept.encode()]:
                self.differ(f"{way}: address", got[1:3])
            elif not same(pairs(got[3]), upstream):
                self.differ(f"{way}: body", family, model, raw, upstream, got[3])
            elif got[4].decode() != " ".join(str(n).lower() if isinstance(n, bool) else str(n) for n in numbers):
                self.differ(f"{way}: sizes", family, model, raw, numbers, got[4])

    async def reply(self, family, tools, alias, raw):
        self.counts["replies"] += 1
        got = self.oracle.ask("reply", family, "true" if tools else "false", alias, raw)
        try:
            body, outcome = await python_reply(family, tools, alias, raw)
        except Refused as exc:
            self.counts["replies refused"] += 1
            if got != [f.encode() for f in exc.fields] and json.detect_encoding(raw)[:5] != "utf-8":
                self.counts["replies that Python reads as UTF-16 or UTF-32, refused by both"] += 1
            elif got != [f.encode() for f in exc.fields]:
                self.differ("reply: refusal", family, tools, raw, exc.fields, got)
            return
        if got[0] != b"ok":
            self.differ("reply: refused", raw, got)
        elif not same(pairs(got[1]), body):
            if b"***" in got[1] and same(without_keys(pairs(got[1])), without_keys(body)):
                self.counts["replies that hide more than Python"] += 1
                return
            self.differ("reply: body", raw, body, got[1])
        elif got[2].decode() != outcome:
            self.differ("reply: outcome", raw, outcome, got[2])

    async def stream(self, maker, family, alias, events):
        self.counts["streams"] += 1
        self.counts["events"] += len(events)
        whole = b"".join(events)
        # Python drops good events that share a read with a broken one, so give it single events.
        frames_only = [f.raw for f in self.split(whole)]
        out, outcome, error = await python_stream(family, alias, frames_only)
        cuts = sorted(maker.r.randrange(len(whole) + 1) for _ in range(maker.r.randrange(1, 12)))
        ways = {"whole": [whole], "events": frames_only, "bytes": [whole[i:i + 1] for i in range(len(whole))],
                "random": [whole[a:b] for a, b in zip([0, *cuts], [*cuts, len(whole)])]}
        for way, chunks in ways.items():
            got = self.oracle.ask("stream", family, "false", alias, *chunks)
            shown = got[1] if error is None else got[5]
            if b"***" in shown and shown != out and self.alike(*(without_keys(frames(x)) for x in (shown, out))):
                self.counts["stream runs that hide more than Python"] += 1
                got[1 if error is None else 5] = out
            if error is not None:
                if [f.decode() for f in got[:5]] != error or got[5] != out and frames(got[5]) != frames(out):
                    self.differ(f"stream {way}: error", events, error, out, got)
            elif got[0] != b"ok":
                self.differ(f"stream {way}: refused", events, got)
            elif got[1] != out and not self.alike(frames(got[1]), frames(out)):
                self.differ(f"stream {way}: events", events, out, got[1])
            elif got[2].decode() != outcome:
                self.differ(f"stream {way}: outcome", events, outcome, got[2])

    @staticmethod
    def split(data):
        from forgebench_gateway.providers.streams import SseEvents
        events = SseEvents()
        found = events.feed(data)
        tail = events.finish()
        return [*found, *([tail] if tail else [])]

    @staticmethod
    def alike(a, b):
        return len(a) == len(b) and all(x[0] == y[0] and same(x[1], y[1]) for x, y in zip(a, b))

    def options(self):
        for family, model in TARGETS:
            self.counts["option lists"] += 1
            want = chat_parameters.for_model(family, model)
            got = self.oracle.ask("options", family, model)
            if got != ([b"none"] if want is None else [b"ok", " ".join(sorted(want)).encode()]):
                self.differ("options", family, model, want, got)


def main():
    path, seed, *numbers = sys.argv[1:6]
    logging.disable()
    show = int(sys.argv[7]) if len(sys.argv) > 7 else 2
    requests, replies, streams = map(int, numbers)
    maker, run = Maker(int(seed)), Run(Oracle(path), show)
    run.options()
    for i in range(requests):
        family, model = maker.r.choices(TARGETS, WEIGHTS)[0]
        raw = maker.dump(maker.body(model))
        if maker.maybe(0.02):
            raw = maker.spoil(raw)
            try:
                if not isinstance(strict_json(raw).get("model"), str):
                    continue
            except (ValueError, RecursionError, AttributeError):
                pass
        run.request(family, model, raw, maker.maybe(0.3))

    async def rest():
        for _ in range(replies):
            raw = maker.dump(maker.reply())
            if maker.maybe(0.25):
                raw = maker.spoil(raw)
            family = maker.r.choice(["openai", "openrouter", "openai_compatible"])
            await run.reply(family, maker.maybe(0.3), maker.r.choice(["alias", "gpt-up", "älias"]), raw)
        for _ in range(streams):
            family = maker.r.choice(["openai", "openai", "openrouter", "openai_compatible"])
            await run.stream(maker, family, maker.r.choice(["alias", "alias", "gpt-up", "älias"]), maker.stream())

    asyncio.run(rest())
    for name, count in run.counts.items():
        print(f"{count:8} {name}")
    for name, count in run.bad.most_common():
        print(f"{count:8} DIFFERENT {name}")
    raise SystemExit(bool(run.bad))


if __name__ == "__main__":
    main()
