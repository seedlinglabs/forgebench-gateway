"""Generate Chat requests and replies, run Python's adapters on them, and print golden cases.

usage: python oracle.py requests|replies|streams SEED COUNT

It calls `native.invoke`, which is everything between admission and the network, and renders the
result like `standalone_dispatch`. The provider is a script. Most inputs are close to valid, and
about half of them are damaged in one to three places.
"""

import asyncio
import copy
import json
import os
import random
import struct
import sys
import zlib
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "gw-golden" / "python"))
import recorder  # noqa: E402  Fixes the clock and the identifiers.

import httpx  # noqa: E402
from forgebench_gateway.gateway_core.errors import GatewayError  # noqa: E402
from forgebench_gateway.gateway_core.results import GatewayStream  # noqa: E402
from forgebench_gateway.providers import cohere, execution, native, transport  # noqa: E402
from forgebench_gateway.providers.request_json import strict_json  # noqa: E402
from forgebench_gateway.standalone_response import error_response, hide_chat_usage, _json_reply  # noqa: E402

recorder.INLINE_LIMIT = 1 << 30


class Ordered(frozenset):
    """Python iterates over this set in an order that changes with the process. Pick one."""

    def __and__(self, other):
        return [name for name in ("temperature", "top_p", "frequency_penalty", "presence_penalty") if name in other]


cohere._NUMERIC = Ordered(cohere._NUMERIC)
FAMILIES = {
    "bedrock": ("us.anthropic.claude-sonnet-4-5-20250929-v1:0", {"BEDROCK_REGION": "us-east-1"}),
    "azure": ("gpt-prod", {"AZURE_OPENAI_RESOURCE": "golden-resource"}),
    "azureai": ("model.v1", {"AZURE_AI_RESOURCE": "golden-foundry"}),
    "cohere": ("command-a-03-2025", {}),
}
DESTINATION = {"bedrock": ("region", "BEDROCK_REGION"), "azure": ("resource", "AZURE_OPENAI_RESOURCE"),
               "azureai": ("resource", "AZURE_AI_RESOURCE")}
WORDS = ["Hello", " wörld", " ", "", "\n", "\u001f", "🌍 \"quoted\" \\ /", "a" * 300, "<b>", "\u2028", "\x7f", "日本語 текст",
         "0", "null", "sk-abcdefgh12345678", "Bearer abcdefgh12345", "golden-key-azure", "\u0000x", "\u0085"]
NASTY = [None, True, False, 0, 1, -1, 2, 0.0, -0.0, 1.0, 0.5, 2.5, 1e-7, 1e16, 1e300, 10 ** 30, -10 ** 30, "", " ", "a", "none", "auto",
         "required", "text", "function", "user", "assistant", "tool", "system", "developer", [], {}, [None], [[]], [{}], ["a"], ["a", ""],
         {"a": None}, {"type": "text"}, {"type": "text", "text": "x"}, {"role": "user", "content": "x"}, "tool_use", "COMPLETE", "1h"]
KEYS = ["cache_control", "name", "type", "text", "extra", "content", "tool_calls", "refusal", "annotations", "audio", "function_call",
        "parsed", "reasoning", "reasoning_content", "provider_specific_fields", "index", "error", "usage", "thinking_blocks", "n",
        "stream_options", "seed", "stop", "metadata", "user", "store", "max_tokens", "max_completion_tokens", "temperature", "top_p",
        "parallel_tool_calls", "service_tier", "tool_plan", "citations", "thinking", "description", "parameters", "pattern", "parsed_arguments"]
PATTERNS = ["^[a-z]+$", "[z-a]", "(", "a{2,1}", "\\p{L}+", "(?<year>\\d{4})", "(?P<y>\\d)(?P=y)", "a{4294967295}", "a{4294967296}", "\\d+(?=x)",
            "(?<=a+)b", "(?i)x", "x(?i)", "\\Z", "\\z", "[\\w-.]", "a++", "a**", ""]


class Gen:
    def __init__(self, seed):
        self.r = random.Random(seed)

    def p(self, chance):
        return self.r.random() < chance

    def pick(self, items):
        return self.r.choice(items)

    def text(self, blank=0.05):
        if self.p(blank):
            return self.pick(["", " ", "\n\t", "\u001f\u00a0", "\u200b"])
        return "".join(self.pick(WORDS) for _ in range(self.r.randint(1, 4)))

    def schema(self, depth=0):
        r, s = self.r, {"type": self.pick(["object", "object", "string", "array", "integer"])}
        if depth == 0 and self.p(.9):
            s["type"] = "object"
        for key in ("properties", "patternProperties", "$defs", "definitions", "dependentSchemas"):
            if self.p(.25 if key != "properties" else .6) and depth < 4:
                names = PATTERNS if key == "patternProperties" else ["a", "b", "pattern", "cache_control", "items"]
                s[key] = {self.pick(names): self.schema(depth + 1) for _ in range(r.randint(0, 3))}
        for key in ("items", "additionalProperties", "not", "contains", "if", "propertyNames", "anyOf", "allOf", "prefixItems", "enum"):
            if self.p(.06 if depth else .02) and depth < 4:
                s[key] = self.schema(depth + 1) if self.p(.6) else [self.schema(depth + 1) for _ in range(r.randint(0, 2))]
        if self.p(.3):
            s["pattern"] = self.pick(PATTERNS) if self.p(.9) else self.pick(NASTY)
        if self.p(.1):
            s["default"] = {"pattern": "("}
        if self.p(.1):
            s["cache_control"] = {"type": "ephemeral"}
        if self.p(.2):
            s["required"] = ["a"]
        items = list(s.items())
        r.shuffle(items)
        return dict(items)

    def tools(self):
        out = []
        for i in range(self.r.randint(1, 3)):
            f = {"name": f"tool_{i}"}
            if self.p(.6):
                f["description"] = self.text()
            if self.p(.8):
                f["parameters"] = self.schema() if self.p(.85) else {}
            t = {"type": "function", "function": f}
            if self.p(.05):
                t["cache_control"] = {"type": "ephemeral"}
            out.append(t)
        return out

    def message(self, role):
        # Only Bedrock takes parts, and only Azure takes most extra fields.
        parts = {"bedrock": .2, "azure": .01}.get(self.family, .01)
        extra = {"bedrock": .15, "azure": .3}.get(self.family, .1)
        m = {"role": role, "content": self.text(.05 if self.family == "azure" else .01)}
        if self.p(parts):
            m["content"] = [{"type": "text", "text": self.text()} for _ in range(self.r.randint(1, 3))]
        if role == "assistant" and self.p(extra):
            for key, value in (("refusal", None), ("annotations", []), ("audio", None), ("function_call", None), ("tool_calls", None),
                               ("parsed", None), ("parsed", {"a": 1}), ("reasoning_content", "thought"), ("reasoning", None),
                               ("thinking_blocks", [{"type": "thinking", "thinking": "deep"}])):
                if self.p(.4 if value in (None, []) or self.family == "azure" else .05):
                    m[key] = value
        if self.p(.05 if self.family == "azure" else .01):
            m["name"] = "someone"
        if self.p(.04 if self.family == "azure" else .01):
            m["cache_control"] = {"type": "ephemeral"}
        return m

    def chat(self, family, stream=None):
        r, self.family = self.r, family
        body = {"model": "public-alias"}
        plain = {"temperature", "top_p", "max_tokens", "max_completion_tokens", "stop", "n", "seed", "presence_penalty", "frequency_penalty"}
        tools = self.tools() if family in ("bedrock", "azure") and self.p(.5) else None
        messages = []
        for _ in range(r.choice([0, 0, 1, 2])):
            messages.append(self.message(self.pick(["system", "system", "developer"]) if family == "azure" else "system"))
        serial = 0
        for _ in range(r.randint(1, 3)):
            messages.append(self.message("user"))
            if tools and self.p(.5):
                calls = []
                for i in range(r.randint(1, 3)):
                    serial += 1
                    args = self.pick(['{}', '{"a": 1}', '{"a":1.50,"b":[1e5,"\\u00e9\\ud83d\\ude00"]}', '{"a":1,"a":2}', '{"a":"\\ud800"}',
                                      '[]', '', '{"a":NaN}', '{"a":1e999}', ' {"x": {"y": null}} ', '{"a"'] if self.p(.12) else ['{}', '{"a": 1}'])
                    call = {"id": f"call_{serial}", "type": "function", "function": {"name": f"tool_{r.randint(0, 2)}", "arguments": args}}
                    if self.p(.1):
                        call["index"] = i if self.p(.7) else self.pick(NASTY)
                    if self.p(.1):
                        call["function"]["parsed_arguments"] = {"a": 1}
                    calls.append(call)
                m = {"role": "assistant", "content": self.pick([None, "", "Let me see.", self.text()]), "tool_calls": calls}
                if self.p(.1):
                    del m["content"]
                if self.p(.2):
                    m["refusal"] = None
                messages.append(m)
                for call in calls if self.p(.9) else calls[:-1]:
                    t = {"role": "tool", "tool_call_id": call["id"], "content": self.text()}
                    if self.p(.2):
                        t["name"] = call["function"]["name"]
                    messages.append(t)
            if self.p(.5):
                messages.append(self.message("assistant"))
        body["messages"] = messages
        if tools is not None:
            body["tools"] = tools
            if self.p(.4):
                body["tool_choice"] = self.pick(["auto", "none", "required", {"type": "function", "function": {"name": "tool_0"}},
                                                 {"function": {"name": "tool_9"}, "type": "function"}])
            if self.p(.2):
                body["parallel_tool_calls"] = self.pick([True, False])
        for key, values in {
            "temperature": [0, 1, 0.5, 1.5, 2, 1e-3, 2.1, -1], "top_p": [0, 1, 0.9, 1.0, 1.1], "max_tokens": [1, 100, 0, 10 ** 20],
            "max_completion_tokens": [5, 9, 1.0], "stop": ["END", ["a", "b", "c"], ["a"] * 5, ["a"] * 6, [], ""], "n": [1, 1, 2, 1.0], "seed": [7, -1, 0.5],
            "presence_penalty": [0.5, -2, 3], "frequency_penalty": [0.5, 2, -2.5], "user": ["u"], "store": [True, False],
            "response_format": [{"type": "json_object"}, {"type": "json_schema", "json_schema": {"name": "x", "schema": {"pattern": "("}}}],
            "prompt_cache_key": ["k"], "logprobs": [True], "service_tier": ["flex"], "reasoning_effort": ["low"], "metadata": [{"a": "b"}],
        }.items():
            if self.p(.15 if key in plain else .06 if family == "azure" else .01):
                # The first values are the likely ones.
                body[key] = self.pick(values[:2] if self.p(.8) else values) if self.p(.9) else None
        if stream or (stream is None and self.p(.4)):
            body["stream"] = True
            if self.p(.4):
                body["stream_options"] = self.pick([{"include_usage": True}, {"include_usage": False}, {}, None, {"include_obfuscation": False},
                                                    {"include_obfuscation": True, "include_usage": False}, {"include_usage": 1}, []])
        elif self.p(.1):
            body["stream"] = self.pick([False, False, None, 0, "true"])
        if self.p(.2):
            items = list(body.items())
            r.shuffle(items)
            body = dict(items)
        return body

    def damage(self, value, times):
        """Change parts of a tree in place."""
        for _ in range(times):
            places = []

            def walk(node):
                for key in (list(node) if isinstance(node, dict) else range(len(node))):
                    places.append((node, key))
                    if isinstance(node[key], (dict, list)):
                        walk(node[key])

            walk(value)
            if not places:
                return value
            node, key = self.pick(places)
            how = self.r.random()
            if how < .45:
                node[key] = copy.deepcopy(self.pick(NASTY) if self.p(.8) else self.pick(places)[0])
            elif how < .65:
                del node[key]
            elif isinstance(node, dict):
                node[self.pick(KEYS)] = copy.deepcopy(self.pick(NASTY))
            else:
                node.insert(self.r.randint(0, len(node)), copy.deepcopy(self.pick(NASTY) if self.p(.5) else node[key]))
        return value

    def dumps(self, value):
        style = self.r.random()
        return json.dumps(value, ensure_ascii=self.p(.5), separators=(",", ":") if style < .6 else None, indent=1 if style > .95 else None)

    def scribble(self, text):
        """Damage JSON text itself."""
        for _ in range(self.r.randint(1, 2)):
            at = self.r.randint(0, len(text))
            how = self.r.random()
            if how < .3:
                text = text[:at] + self.pick(["NaN", "1e999", "-Infinity", "\\ud800", "\\udc00", "\\ud83d\\ude00", "\\u0041", "\\", "\"", "\t", "-0",
                                              "01", ",", "}", "]", "9" * 4400, "\ufeff", "\\/"]) + text[at:]
            elif how < .5:
                text = text[:at]
            elif how < .75:
                # Numbers and strings, where these have a chance to be valid.
                for old, new in self.r.sample([("Hello", "\\ud800"), ("Hello", "\\ud83d\\ude00"), (":7", ":NaN"), (":7", ":1e999"), (": 7", ": -0"),
                                               ("null", "NaN"), ("true", "Infinity"), ("\"id\"", "\"i\\u0064\""), (":0", ":-0")], 3):
                    text = text.replace(old, new, 1)
            else:
                # A repeated member.
                cut = text.find("{") + 1
                name = self.pick(["model", "error", "id", "usage", "choices", "role", "type", "message", "stopReason", "content"])
                text = text[:cut] + f"\"{name}\":{json.dumps(self.pick(NASTY))}," + text[cut:]
        return text

    # --- replies -------------------------------------------------------------------------------

    def openai_usage(self):
        a, b = self.pick([0, 7, 11, 2 ** 63, 10 ** 25]) if self.p(.2) else 11, 7
        usage = {"prompt_tokens": a, "completion_tokens": b, "total_tokens": a + b}
        if self.p(.4):
            usage["prompt_tokens_details"] = {"cached_tokens": 2}
        return usage

    def openai_part(self):
        part = {"role": "assistant", "content": self.pick(["Hello", None, "", self.text()])}
        if self.p(.3):
            part[self.pick(["reasoning", "reasoning_content", "refusal"])] = self.pick(["thought", None, 5])
        if self.p(.2):
            part["tool_calls"] = [{"index": 0, "id": "c1", "type": "function", "function": {"name": "tool_0", "arguments": "{}"}}]
        return part

    def openai_reply(self):
        reply = {"id": "chatcmpl-up1", "object": "chat.completion", "created": 1700000000, "model": self.pick(["gpt-prod", None, 5]), "choices": [
            {"index": i, "message": self.openai_part(), "finish_reason": self.pick(["stop", "length", None])} for i in range(self.pick([1, 1, 1, 2]))]}
        if self.p(.1):
            del reply["model"]
        if self.p(.9):
            reply["usage"] = self.openai_usage()
        if self.p(.1):
            reply["x"] = self.pick([1.50, 1e100, 1e-7, 12345678901234567890123, 0.1])
        if self.p(.12):
            reply["error"] = self.error()
        return reply

    def error(self):
        message = self.pick(["bad golden-key-azure", "Bearer abcdefgh12345", "sk-abcdefgh12345678", "", None, 5, 1.50, True, [1, "a'b"], {"a": "x\n\"'\u00ad\u2028"}])
        return self.pick([message, {"message": message, "code": self.pick([429, 400, 200, "x", None, 599, 600, True, 429.0]), "type": "t'\"\\é\x7f\U000e0001"}])

    def bedrock_usage(self):
        u = {"inputTokens": 9, "outputTokens": 7}
        read = write = 0
        if self.p(.4):
            read = u["cacheReadInputTokens"] = self.pick([0, 2, 10 ** 25])
        if self.p(.4):
            write = self.pick([0, 5])
            if self.p(.7):
                u["cacheWriteInputTokens"] = write
            if self.p(.5):
                u["cacheDetails"] = [{"ttl": "5m", "inputTokens": write - 2}, {"ttl": "1h", "inputTokens": 2}] if write and self.p(.7) else (
                    [{"ttl": self.pick(["5m", "1h", ""]), "inputTokens": write}])
            elif "cacheWriteInputTokens" not in u:
                write = 0
        if self.p(.8):
            u["totalTokens"] = 16 + read + write
        return u

    def bedrock_reply(self):
        parts, calls = [], self.p(.4)
        for _ in range(self.r.randint(0 if calls else 1, 2)):
            parts.append({"text": self.pick(["Hello", "", self.text()])})
        for i in range(self.r.randint(1, 2) if calls else 0):
            parts.insert(self.r.randint(0, len(parts)), {"toolUse": {"toolUseId": f"t-{i}", "name": f"tool_{self.pick([0, 0, 0, 1])}", "input": self.pick(
                [{}, {"a": 1.50, "é": ["\U0001f600", None, True, 1e-7, 1e22, -0.0, 10 ** 25]}, {"a\"\\\n": {"b": []}}])}})
        return {"output": {"message": {"role": "assistant", "content": parts}}, "stopReason": "tool_use" if calls else self.pick(
            ["end_turn", "stop_sequence", "max_tokens", "guardrail_intervened", "content_filtered", "malformed"]),
            "usage": self.bedrock_usage(), "metrics": {"latencyMs": 5}}

    def cohere_reply(self):
        message = {"role": "assistant", "content": [{"type": "text", "text": self.pick(["Hello", "", self.text()])} for _ in range(self.pick([1, 1, 2]))]}
        for key in ("tool_plan", "tool_calls", "citations"):
            if self.p(.2):
                message[key] = self.pick([None, "", [], [], "x"])
        return {"id": self.pick(["co-up1", "é\"\\", ""] if self.p(.2) else ["co-up1"]), "finish_reason": self.pick(["COMPLETE", "MAX_TOKENS", "STOP_SEQUENCE", "COMPLETE", "ERROR"]),
                "message": message, "usage": {"billed_units": {}, "tokens": {"input_tokens": self.pick([11, 11, 0, 10 ** 25]), "output_tokens": 7}}}

    def reply(self, family):
        value = {"bedrock": self.bedrock_reply, "cohere": self.cohere_reply}.get(family, self.openai_reply)()
        if self.p(.35):
            value = self.damage(value, self.r.randint(1, 3))
        if self.p(.04):
            value = copy.deepcopy(self.pick(NASTY))
        if self.p(.03) and isinstance(value, dict):
            value["type"] = "error"
        text = self.dumps(value)
        if self.p(.25):
            text = self.scribble(text)
        data = text.encode("utf-8", "replace")
        if self.p(.03):
            data = b"\xef\xbb\xbf" + data
        if self.p(.03):
            at = self.r.randint(0, len(data))
            data = data[:at] + self.pick([b"\xff", b"\xc3", b"\xe2\x82"]) + data[at:]
        return data

    # --- streams -------------------------------------------------------------------------------

    def sse(self, events, names=False):
        out = b""
        for event in events:
            text = event if isinstance(event, str) else self.dumps(event)
            if self.p(.05):
                text = self.scribble(text)
            end = self.pick(["\n", "\n", "\n", "\r\n"])
            block = ""
            if names or self.p(.05):
                block += f"event: {event.get('type') if isinstance(event, dict) else 'x'}{end}"
            text = text.replace("\n", f"{end}data: ")
            block += f"{self.pick(['data: ', 'data: ', 'data:'])}{text}{end}{end}"
            if self.p(.04):
                block = self.pick([": ping\n\n", "\n\n", "event: x\n\n", "id: 1\nretry: 5\n", ": a\r\n: b\r\n\r\n", "data:\n\n", "data\n\n"]) + block
            out += block.encode("utf-8", "replace")
        if self.p(.06):
            out = out[:self.r.randint(0, len(out))]
        elif self.p(.05):
            out = out.rstrip(b"\r\n")
        if self.p(.03) and out:
            at = self.r.randint(0, len(out))
            out = out[:at] + self.pick([b"\xff", b"\xc3", b"\xf0\x9f", b"\r", b"\n\n"]) + out[at:]
        # One read never completes two events, so that Python can't lose the first of them.
        lines = [line + b"\n" for line in out.split(b"\n")]
        lines[-1] = lines[-1][:-1]
        return [line for line in lines if line]

    def shuffle(self, events):
        if self.p(.35):
            for _ in range(self.r.randint(1, 2)):
                how, at = self.r.random(), self.r.randrange(len(events)) if events else 0
                if not events:
                    break
                if how < .3:
                    del events[at]
                elif how < .5:
                    events.insert(at, json.loads(json.dumps(events[self.r.randrange(len(events))])))
                elif how < .6:
                    self.r.shuffle(events)
                elif isinstance(events[at], (dict, list)):
                    events[at] = self.damage(events[at], 1)
        return events

    def openai_stream(self):
        def event(choices, **more):
            return {"id": "chatcmpl-up1", "object": "chat.completion.chunk", "created": 1700000000, "model": "gpt-prod", "choices": choices, **more}

        events = []
        if self.p(.2):
            events.append(event([], prompt_filter_results=[{"prompt_index": 0}]))
        events.append(event([{"index": 0, "delta": {"role": "assistant", "content": ""}, "finish_reason": None}]))
        for _ in range(self.r.randint(0, 4)):
            choice = {"index": 0, "delta": self.openai_part(), "finish_reason": None}
            if self.p(.1):
                choice["delta"] = None
            if self.p(.1):
                del choice["delta"]
                choice["content_filter_results"] = {}
            events.append(event([choice], **({"usage": None} if self.p(.3) else {})))
        events.append(event([{"index": 0, "delta": {}, "finish_reason": "stop"}]))
        if self.p(.9):
            events.append(event([] if self.p(.95) else [{"index": 0, "delta": {}}], usage=self.openai_usage()))
        if self.p(.12):
            events.insert(self.r.randint(0, len(events)), {"error": self.error()})
        if self.p(.95):
            events.append("[DONE]")
        return self.sse(self.shuffle(events))

    def cohere_stream(self):
        events = [{"type": "message-start", "id": "co-up1", "delta": {"message": {"role": "assistant", "content": [], "tool_plan": "", "tool_calls": [], "citations": []}}}]
        for i in range(self.pick([1, 1, 2])):
            events.append({"type": "content-start", "index": i, "delta": {"message": {"content": self.pick([{"type": "text", "text": ""}, {"type": "text"}, {"type": "thinking"}] if self.p(.3) else [{"type": "text", "text": ""}])}}})
            for _ in range(self.r.randint(0, 3)):
                events.append({"type": "content-delta", "index": i, "delta": {"message": {"content": {"text": self.pick(["Hello", "", self.text()])}}}})
            events.append({"type": "content-end", "index": i})
        events.append({"type": "message-end", "delta": {"finish_reason": self.pick(["COMPLETE", "MAX_TOKENS", "ERROR"] if self.p(.2) else ["COMPLETE"]), "usage": {"tokens": {"input_tokens": 11, "output_tokens": 7}}}})
        if self.p(.05):
            events.append(self.pick(["[DONE]", {"type": "error", "message": "x"}, {}]))
        return self.sse(self.shuffle(events), names=True)

    def bedrock_stream(self):
        events, index = [("messageStart", {"role": "assistant"})], 0
        calls = self.p(.45)
        for block in ["text"] * self.r.randint(0 if calls else 1, 2) + ["tool"] * (self.r.randint(1, 2) if calls else 0):
            if block == "text":
                for _ in range(self.r.randint(1, 3)):
                    events.append(("contentBlockDelta", {"contentBlockIndex": index, "delta": {"text": self.pick(["Hello", "", self.text()])}}))
            else:
                events.append(("contentBlockStart", {"contentBlockIndex": index, "start": {"toolUse": {"name": "tool_0", "toolUseId": f"t-{index}"}}}))
                for part in self.pick([[], [""], ["{}"], ["{\"a\"", ": \"é\\n\"}"], ["{\"a\":1,\"a\":2}"], ["[]"], ["{\"a\":NaN}"], ["", "{\"a\": 1e999}"], [" "]]
                                      if self.p(.5) else [[], ["{\"a\"", ": 1}"]]):
                    events.append(("contentBlockDelta", {"contentBlockIndex": index, "delta": {"toolUse": {"input": part}}}))
            events.append(("contentBlockStop", {"contentBlockIndex": index}))
            index += 1
        events.append(("messageStop", {"stopReason": "tool_use" if calls else self.pick(["end_turn", "max_tokens", "odd"] if self.p(.2) else ["end_turn"])}))
        events.append(("metadata", {"usage": self.bedrock_usage(), "metrics": {"latencyMs": 5}}))
        if self.p(.35):
            for _ in range(self.r.randint(1, 2)):
                how, at = self.r.random(), self.r.randrange(len(events))
                if how < .25 and len(events) > 1:
                    del events[at]
                elif how < .45:
                    events.insert(at, events[self.r.randrange(len(events))])
                elif how < .55:
                    self.r.shuffle(events)
                elif how < .65:
                    events[at] = (events[at][0], {**events[at][1], self.pick(["usage", "error", "extra"]): self.pick(NASTY)})
                else:
                    events[at] = (events[at][0], self.damage(json.loads(json.dumps(events[at][1])), 1))
        frames = []
        for name, data in events:
            text = self.dumps(data)
            if self.p(.03):
                text = self.scribble(text)
            headers = [(":event-type", name), (":content-type", "application/json"), (":message-type", "event")]
            frames.append(self.frame(headers, text.encode("utf-8", "replace")))
        if self.p(.15):
            name = self.pick(["throttlingException", "validationException", "serviceUnavailableException", "internalServerException",
                              "modelStreamErrorException", "modelTimeoutException", "odd", b"x", None])
            payload = self.pick([{"message": "Slow down golden-key-bedrock"}, {"message": "sk-abcdefgh12345678 é"}, {}, {"message": None}, [], {"Message": "x"}])
            headers = [(":exception-type", name), (":content-type", "application/json"), (":message-type", "exception")]
            if self.p(.2):
                headers = [(":error-code", "x"), (":error-message", "golden-key-bedrock"), (":message-type", "error")]
            frames.insert(self.r.randint(0, len(frames)), self.frame([h for h in headers if h[1] is not None], json.dumps(payload).encode()))
        if self.p(.12) and frames:
            at = self.r.randrange(len(frames))
            data = bytearray(frames[at])
            data[self.r.randrange(len(data))] ^= 1 << self.r.randrange(8)
            frames[at] = bytes(data)
        if self.p(.05) and frames:
            frames[-1] = frames[-1][:self.r.randrange(len(frames[-1]))]
        return [f for f in frames if f]

    def frame(self, headers, payload):
        r = self.r
        if self.p(.04):
            headers = list(headers)
            how = r.random()
            if how < .3:
                headers.pop(r.randrange(len(headers)))
            elif how < .6:
                at = r.randrange(len(headers))
                headers[at] = (headers[at][0], self.pick([b"bytes", 5, True, "other", "application/json; charset=utf-8"]))
            elif how < .8:
                headers.append(headers[0])
            else:
                headers.append((self.pick(["x", "é"]), self.pick([True, False, 5, b"b", "s", 2 ** 40, 1.5])))
        head = b""
        for name, value in headers:
            raw = name.encode()
            head += bytes([len(raw)]) + raw
            if isinstance(value, bool):
                head += bytes([0 if value else 1])
            elif isinstance(value, int):
                head += b"\x04" + struct.pack(">i", value) if value < 2 ** 31 else b"\x05" + struct.pack(">q", value)
            elif isinstance(value, float):
                head += self.pick([b"\x09" + bytes(16), b"\x08" + bytes(8), b"\x02\x01", b"\x03\x00\x01", b"\x0a"])
            else:
                kind, data = (b"\x06", value) if isinstance(value, bytes) else (b"\x07", value.encode())
                head += kind + struct.pack(">H", len(data)) + data
        start = struct.pack(">II", 16 + len(head) + len(payload), len(head))
        start += struct.pack(">I", zlib.crc32(start))
        body = start + head + payload
        return body + struct.pack(">I", zlib.crc32(body))

    def stream(self, family):
        return {"bedrock": self.bedrock_stream, "cohere": self.cohere_stream}.get(family, self.openai_stream)()


def environment(g, family):
    model, settings = FAMILIES[family]
    settings = dict(settings)
    key = f"golden-key-{family}"
    if g.p(.04):
        how = g.r.random()
        if how < .4:
            model = g.pick(["a", "bad model", "é", "a/b", "-a", "a" * 65, "a.b_c-D", "a:b", "x" * 3000, "a+b"])
        elif how < .7 and settings:
            name = next(iter(settings))
            settings[name] = g.pick(["a", "ab", "-ab", "ab-", "a" * 63, "a" * 64, "a.b", "us-gov-west-1", "eu-central-0", "US-east-1", "us-east-1\n", "us-gov-gov-1", "ab-c-1"])
        else:
            key = g.pick(["", "with space", "é", "sk-a+b/c=_.-", "a!~", "tab\t"])
    return model, key, {
        "FORGEBENCH_GATEWAY_MODELS": json.dumps({"public-alias": f"{family}/{model}"}), f"{family.upper()}_API_KEY": key, **settings,
    }, tuple((name, settings[setting]) for name, setting in [DESTINATION[family]] ) if family in DESTINATION else ()


class Body(httpx.AsyncByteStream):
    def __init__(self, chunks, end):
        self.chunks, self.end = chunks, end

    async def __aiter__(self):
        for chunk in self.chunks:
            yield chunk
        if self.end == "cut":
            raise httpx.RemoteProtocolError("peer closed connection without sending complete message body")


async def run(kind, seed, count, out):
    seen, reply = [], None

    async def provider(request):
        seen.append((request.method, str(request.url), request.headers.raw, await request.aread()))
        return httpx.Response(200, headers=reply.headers, stream=Body(reply.chunks, reply.end))

    pools = transport.ClientPools(mock_provider=provider)
    writer = recorder.Writer(".")
    async with pools.lifespan():
        with pools.bind():
            for number in range(count):
                g = Gen(seed * 1_000_003 + number)
                family = g.pick(list(FAMILIES))
                model, key, env, destination = environment(g, family)
                while True:
                    if kind == "requests":
                        body = g.chat(family)
                        if g.p(.4):
                            body = g.damage(body, g.pick([1, 1, 2, 3]))
                        body["model"] = "public-alias"
                    else:
                        body = {"model": "public-alias", "messages": [{"role": "user", "content": "x"}]}
                        if family == "bedrock" and g.p(.8):
                            body["tools"] = [{"type": "function", "function": {"name": "tool_0"}}]
                        if kind == "streams":
                            body["stream"] = True
                            if g.p(.5):
                                body["stream_options"] = {"include_usage": g.p(.5)}
                    raw = g.dumps(body).encode()
                    try:
                        body = strict_json(raw)
                        break
                    except ValueError:
                        continue
                asked = body.get("stream") is True
                end = "clean"
                if asked:
                    chunks = g.stream(family)
                    if kind == "streams" and g.p(.08):
                        end = "cut"
                        chunks = chunks[:g.r.randint(0, len(chunks))]
                    mime = "application/vnd.amazon.eventstream" if family == "bedrock" else "text/event-stream"
                else:
                    chunks, mime = [g.reply(family)], "application/json"
                reply = recorder.Reply(chunks=chunks, headers=[("content-type", mime)], end=end)
                seen.clear()
                attempts = []

                async def admit(call):
                    attempt = {"call": call, "outcome": None}
                    attempts.append(attempt)

                    async def finish(outcome):
                        attempt["outcome"] = outcome

                    return finish

                target = native.Target(family, model, key, destination)
                note = ""
                try:
                    response = await answer(target, body, admit)
                except Exception as error:  # A crash. The server would answer 500.
                    note = f"crash {type(error).__name__}"
                    response = {"status": 500, "headers": [], "body": b""}
                records = [{
                    "call": recorder.call_record(a["call"]), "held": None,
                    "outcome": recorder.outcome_record(a["call"], a["outcome"]), "charged": None,
                } for a in attempts]
                for record in records:
                    # Python's own fields can hold numbers that JSON has no text for.
                    record["call"].pop("python")
                    (record["outcome"] or {}).pop("python", None)
                    # Counts are 64 bits wide. A larger limit stays the largest number, and larger
                    # usage proves nothing.
                    for name in ("requested_output", "completion_tokens"):
                        if (wanted := record["call"][name]) is not None:
                            record["call"][name] = min(wanted, 2 ** 64 - 1)
                    proof = record["outcome"] and record["outcome"]["proof"]
                    if isinstance(proof, dict) and sum(proof["final"].values()) >= 2 ** 64:
                        record["outcome"]["proof"] = "unknown"
                if attempts and not seen and records[0]["outcome"] and response["status"] == 400:
                    # Without a policy nobody watches the sends. Here it is known.
                    records[0]["outcome"]["proof"] = "unsent"
                out.write(writer.line({
                    "id": f"{family}/chat/{kind}/{seed}-{number}", "python": "", "now": recorder.NOW, "env": env, "accounting": "policy",
                    "policy": None, "clients": [], "note": note,
                    "request": {"method": "POST", "path": execution.CHAT, "headers": [["content-type", "application/json"]], "body": raw},
                    "provider": [{"expect": recorder.expected(s), "reply": recorder.reply_record(reply)} for s in seen],
                    "response": response, "call": None, "outcome": None, "attempts": records,
                }) + "\n")


async def answer(target, body, admit):
    status, headers = 200, []
    request = httpx.Request("POST", "http://gateway" + execution.CHAT)
    request.scope = {"path": execution.CHAT, "type": "http"}
    request.headers = {}
    try:
        result = await native.invoke(target, execution.CHAT, body, {}, admit)
        if isinstance(result, GatewayStream):
            options = body.get("stream_options")
            if not isinstance(options, dict) or options.get("include_usage") is not True:
                result.chunks = hide_chat_usage(result.chunks)
            writes, end = [], "clean"
            try:
                async for chunk in result.chunks:
                    writes.append(recorder.generated(chunk))
            except (GatewayError, httpx.HTTPError):
                end = "cut"
            return {"status": 200, "headers": [["content-type", "text/event-stream; charset=utf-8"], ["x-request-id", "<gen:0:hex32>"]],
                    "writes": writes, "end": end}
        response = _json_reply(result.body)
    except GatewayError as error:
        response = error_response(request, error)
    headers = [[n.decode(), v.decode()] for n, v in response.raw_headers if n != b"content-length"]
    return {"status": response.status_code, "headers": headers + [["x-request-id", "<gen:0:hex32>"]], "body": recorder.generated(response.body)}


def options():
    """What discovery shows for the four families."""
    from forgebench_gateway.providers.chat_parameters import for_model

    print(json.dumps({family: sorted(for_model(family, model)) for family, (model, _) in FAMILIES.items()}))


if __name__ == "__main__":
    if sys.argv[1] == "options":
        options()
    else:
        asyncio.run(run(sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), sys.stdout))
