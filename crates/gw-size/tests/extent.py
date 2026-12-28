"""Random requests and what the Python gateway measures on them, one JSON line each: extent.py SEED COUNT"""
import base64, json, random, struct, sys, zlib

from forgebench_gateway.gateway_core import media_sizing, strict_holds
from forgebench_gateway.providers.execution import Call
from forgebench_gateway.request_limits import BODY_LENGTH

rng = random.Random(int(sys.argv[1]))
pick, chance = rng.choice, lambda p: rng.random() < p
CHAT, MESSAGES, RESPONSES = "/v1/chat/completions", "/v1/messages", "/v1/responses"
MODELS = {
    CHAT: [("openai", "gpt-5.4"), ("openai", "gpt-4o-mini"), ("anthropic", "claude-opus-5"), ("gemini", "gemini-2.5-flash"),
           ("gemini", "gemini-3.5-flash"), ("azure", "deploy"), ("openrouter", "vendor/sonar"), ("groq", "openai/gpt-oss-120b"), ("mistral", "small")],
    MESSAGES: [("anthropic", "claude-opus-5"), ("anthropic", "claude-haiku-4-5")],
    RESPONSES: [("openai", "gpt-5.4"), ("openai", "gpt-4o-mini"), ("azure", "deploy"), ("xai", "grok-4.6")],
}


def png(w, h):
    head = struct.pack(">IIBBBBB", w, h, 8, 2, 0, 0, 0)
    chunk = lambda name, data: struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))
    return base64.b64encode(b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", head) + chunk(b"IDAT", rng.randbytes(pick((5, 300)))) + chunk(b"IEND", b"")).decode()


def words():
    return pick(("Hi", "漢字かな", "x" * 700, '{"type":"image","source":{"type":"base64","data":"AAAA"}}', "data:image/png;base64,AAAA", 'say "type": "audio"', ""))


def data():
    return pick((png(pick((1, 40, 1000, 4000)), pick((1, 300, 3000))), "AAAA", "AA=A", "not base64!", "", "AAA=", "é"))


def url():
    return pick(("data:image/png;base64,", "data:IMAGE/png;base64,", "data:image/svg+xml;base64,", "data:image/png;charset=x;base64,", "data:text/plain;base64,", "https://x.example/")) + data()


def mark(value):
    if chance(.1):
        value["cache_control"] = pick(({"type": "ephemeral"}, {"type": "ephemeral", "ttl": "5m"}, {"type": "ephemeral", "ttl": "1h"}))
    return value


def chat_part():
    return pick((
        lambda: mark({"type": "text", "text": words()}), lambda: mark({"type": "text", "text": words()}),
        lambda: {"type": "image_url", "image_url": {"url": url(), "detail": pick(("low", "high", "auto"))}},
        lambda: {"type": "image_url", "image_url": url()},
        lambda: {"type": "file", "file": {"file_data": pick(("data:text/plain;base64,", "data:application/pdf;base64,")) + data()}},
        lambda: {"type": "input_audio", "input_audio": {"data": data(), "format": "wav"}},
        lambda: {"type": "video_url", "video_url": {"url": "https://x.example/v"}},
        lambda: {"type": "refusal", "refusal": words()},
    ))()


def block(deep=True):
    one = pick((
        lambda: mark({"type": "text", "text": words()}), lambda: mark({"type": "text", "text": words()}),
        lambda: {"type": "image", "source": pick(({"type": "base64", "media_type": "image/png", "data": data()}, {"type": "url", "url": url()}, {"type": "file", "file_id": "f"}))},
        lambda: {"type": "tool_use", "id": "t", "name": "look", "input": {"type": pick(("image", "text")), "source": {"type": "base64", "data": data()}}},
        lambda: {"type": "thinking", "thinking": words(), "signature": "c2ln"},
        lambda: {"type": "document", "source": pick(({"type": "text", "data": words()}, {"type": "base64", "media_type": "application/pdf", "data": data()}, {"type": "url", "url": "https://x.example/a.pdf"}))},
        lambda: {"type": "tool_result", "tool_use_id": "t", "content": [block(False) for _ in range(pick((0, 1, 2)))] if deep else words()},
    ))()
    return one


def item():
    part = lambda: pick((lambda: {"type": "input_text", "text": words()}, lambda: {"type": "input_image", "image_url": url(), **({"detail": pick(("low", "high"))} if chance(.5) else {})}))()
    return pick((
        lambda: {"role": "user", "content": words()}, lambda: {"type": "message", "role": "user", "content": [part() for _ in range(pick((1, 2)))]},
        lambda: {"role": "assistant", "content": [{"type": "output_text", "text": words()}]},
        lambda: {"type": "function_call", "call_id": "c", "name": "look", "arguments": json.dumps({"image_url": url()})},
        lambda: {"type": "function_call_output", "call_id": "c", "output": pick((words(), [part()]))},
    ))()


TOOLS = {
    CHAT: [{"type": "function", "function": {"name": "look", "parameters": {"type": "object", "properties": {"type": {"type": "string"}}}}}, {"type": "custom", "custom": {"name": "x"}},
           {"type": "openrouter:web_search"}, {"type": "web_search"}, {"googleSearch": {}}, {"functionDeclarations": []}, {"name": "x"}],
    MESSAGES: [{"name": "look", "input_schema": {"type": "object"}}, {"type": "custom", "name": "look", "input_schema": {}}, {"type": "bash_20250124", "name": "bash"}, {"type": "browser_toolset_20260801", "name": "b"},
               {"type": "text_editor_20250728", "name": "e"}, {"type": "code_execution_20250825", "name": "c"}, {"type": "web_fetch_20250910", "name": "w"}, {"type": "computer_20250124", "name": "computer"}],
    RESPONSES: [{"type": "function", "name": "look", "parameters": {"type": "object"}}, {"type": "custom", "name": "x"}, {"type": "namespace", "name": "n", "description": "", "tools": [{"type": "function", "name": "look"}]}],
}
OPTIONS = {
    CHAT: {"max_tokens": (5, 4096, 200000), "max_completion_tokens": (7,), "n": (1, 2, 0, None, 1.0), "service_tier": ("auto", "priority", "flex", None), "temperature": (.5,), "plugins": ([{"id": "web"}], []),
           "models": (["a"],), "route": ("fallback",), "search_parameters": ({"mode": "on"},), "web_search_options": ({"search_context_size": "low"},), "modalities": (["text"], ["text", "audio"])},
    MESSAGES: {"max_tokens": (5, 32000), "service_tier": ("auto", "standard_only", "priority"), "speed": ("fast", "standard"), "inference_geo": ("us", "global"), "mcp_servers": ([{"url": "u"}], None),
               "container": ("c",), "context_management": ({"edits": [{"type": "clear_tool_uses_20250919"}]}, {"edits": [{"type": "compact_20260112"}]}), "system": ("Be brief.", [{"type": "text", "text": "x"}]), "thinking": ({"type": "adaptive"},)},
    RESPONSES: {"max_output_tokens": (5, 32000), "service_tier": ("default", "flex", "priority"), "instructions": ("Be brief.",), "text": ({"format": {"type": "text"}},)},
}

for _ in range(int(sys.argv[2])):
    path = pick((CHAT, MESSAGES, RESPONSES))
    family, model = pick(MODELS[path])
    many = range(pick((1, 1, 2, 4)))
    body = {"model": model}
    if path == RESPONSES:
        body["input"] = words() if chance(.1) else [item() for _ in many]
    else:
        body["messages"] = [{"role": pick(("user", "assistant")), "content": words() if chance(.4) else [chat_part() if path == CHAT else block() for _ in range(pick((1, 1, 2, 3)))]} for _ in many]
        if path == CHAT and chance(.03):
            body["messages"].append({"role": "assistant", "audio": {"id": "audio_1"}, "content": None})
    if chance(.3):
        body["tools"] = [pick(TOOLS[path]) for _ in range(pick((1, 1, 2)))]
    for name, values in OPTIONS[path].items():
        if chance(.12 if name[:3] != "max" else .6):
            body[name] = pick(values)
    text = json.dumps(body, ensure_ascii=chance(.3), separators=pick(((",", ":"), (", ", ": "))))
    BODY_LENGTH.set(len(text.encode()))
    try:
        call = Call.from_request(path, "alias", family, False, body)
    except Exception:
        continue
    bound = call.prompt_bound
    images = media_sizing.billed_image_tokens(family, model, bound.images, 0, bound.image_dims) if bound.images else 0
    print(json.dumps({
        "path": path, "family": family, "model": model, "body": text, "input": call.input_ceiling, "images": None if images == float("inf") else images,
        "count": bound.images, "choices": call.choices, "requested": call.requested_output_tokens, "most": [call.most_input, call.most_output],
        "refused": bool(bound.unbounded or bound.pdf_pages or bound.audio_seconds or bound.audio_tokens or bound.audio_out),
    }))
