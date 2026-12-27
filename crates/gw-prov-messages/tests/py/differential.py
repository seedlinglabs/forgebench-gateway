"""Compare this crate with the Python gateway's own functions over random requests and replies.

    cargo build --release --example oracle
    PYTHONPATH=/p/wt-tool-holes python3 tests/py/differential.py /target/release/examples/oracle SEED COUNT

The members that a checked reply may keep are those of `reply_members.py`, which only that tree has.
With an older one, `checked_only` stands in for it.

Python runs each request through native.invoke with a mock provider, then checks and renders the
reply as standalone_dispatch does. Its chunks hold one event each. The oracle cuts the same bytes
in five ways. Streams are compared event by event, with the JSON read by value.
"""

import asyncio
import collections
import contextlib
import json
import random
import subprocess
import sys

import httpx
from fastapi import HTTPException
from starlette.requests import Request

from forgebench_gateway import standalone_request_checks as checks
from forgebench_gateway.gateway_core.errors import GatewayError, standalone_error
from forgebench_gateway.gateway_core.results import GatewayCompletion, OwnedStream
from forgebench_gateway.gateway_core.text_pricing import TextRates  # noqa: F401  # the module must load
from forgebench_gateway.gateway_core.tool_permissions import ToolPermissionError
from forgebench_gateway.providers import checked_chat_stream, checked_messages, execution, native, transport
from forgebench_gateway.providers.request_json import _client_json
from forgebench_gateway.standalone_dispatch import _check_tools
from forgebench_gateway.standalone_response import _json_reply

R = random.Random()
ALIAS, KEY, HOST = "my-älias", "sk-customer-key-123", "Claude.Example.test"
JUNK = [None, True, False, 0, 1, -1, 2.5, 1.0, "", "x", " ", [], {}, [1], {"type": "text"}, "é😀", 2**31, 10**30, [None]]
TEXTS = ["", "hi", "Hello wörld", "😀 emoji", 'q"uo\\te\n', "漢字かな" * 5, "a" * 700, "\u2028x", " ", KEY[:9], "/tmp/a", "\x7f\x01"]
NAMES = ["lookup", "send_mail", "delete", "a-b_9", "", "bad name", "x" * 65]


def pick(*items):
    return R.choice(items)


def chance(p):
    return R.random() < p


def some(low, high, make):
    return [make() for _ in range(R.randint(low, high))]


def text():
    return R.choice(TEXTS) if chance(0.6) else "".join(R.choice("ab é漢😀\\\"\n{}[]:,") for _ in range(R.randint(1, 40)))


def ordinary():
    return pick("hi", "Hello wörld", "What's up?\nTell me.", "😀 emoji", "a" * 700)


def paths(value, path=()):
    yield path
    if isinstance(value, dict):
        for key, item in value.items():
            yield from paths(item, (*path, key))
    elif isinstance(value, list):
        for index, item in enumerate(value):
            yield from paths(item, (*path, index))


def mutate(value):
    """Change one place at random: replace, drop, add, repeat or reorder."""
    path = R.choice(list(paths(value)))
    if not path:
        return value
    value = json.loads(json.dumps(value))
    node = value
    for step in path[:-1]:
        node = node[step]
    last = path[-1]
    kind = R.randrange(6)
    if kind < 2:
        node[last] = json.loads(json.dumps(R.choice(JUNK)))
    elif kind == 2:
        del node[last]
    elif kind == 3 and isinstance(node, dict):
        node[pick("extra", "caller", "error", "type", "toolset_name", "citations", "function_call", "delta", "diagnostics",
                  "input_transformations", "estimated_tokens", "replayed", "incomplete", "metadata", "moderation", "logprobs", "annotations")] = R.choice(JUNK)
    elif kind == 4 and isinstance(node, list):
        node.insert(R.randint(0, len(node)), node[last])
    elif isinstance(node[last], str):
        node[last] = pick(node[last].upper(), node[last] + "x", " " + node[last])
    else:
        node[last] = R.choice(JUNK)
    return value


def often(value, p=0.35):
    while chance(p):
        value = mutate(value)
    return value


def encode(value):
    """One of the ways in which a client or provider can write this value."""
    style = R.randrange(5)
    if style == 0:
        out = json.dumps(value)
    elif style == 1:
        out = json.dumps(value, ensure_ascii=False, indent=pick(1, "\t"))
    elif style == 2:
        out = " " + json.dumps(value, ensure_ascii=False, separators=(" , ", " : ")) + "\r\n"
    else:
        out = json.dumps(value, ensure_ascii=False, separators=(",", ":"))
    if chance(0.03):
        out = out.replace('"type"', '"\\u0074ype"', 1)
    if chance(0.03):
        out = out.replace('"output_config"', '"output\\u005fconfig"')
    return out.encode("utf-8", "surrogatepass")


# --- requests ---------------------------------------------------------------------------------

PDF = "JVBERi0xLjQKMSAwIG9iago8PC9UeXBlL1BhZ2VzL0NvdW50IDI+PmVuZG9iago="


def block(role):
    kind = R.randrange(12)
    if kind < 5:
        return {"type": "text", "text": text()} | ({"cache_control": {"type": "ephemeral"}} if chance(0.2) else {})
    if role == "assistant":
        return pick(
            {"type": "tool_use", "id": pick("t1", "t2", "t3", " "), "name": R.choice(NAMES[:4]), "input": {"q": text()}},
            {"type": "thinking", "thinking": text(), "signature": "c2ln"},
            {"type": "redacted_thinking", "data": "ZGF0YQ=="},
            {"type": "tool_use", "id": "t1", "name": "lookup", "input": {}, "caller": pick({"type": "direct"}, {"type": "code_execution"}, None)},
        )
    return pick(
        {"type": "tool_result", "tool_use_id": pick("t1", "t2", "t3"), "content": pick(text(), [{"type": "text", "text": text()}], None)},
        {"type": "tool_result", "tool_use_id": "t1", "content": [pick({"type": "tool_reference", "tool_name": "x"}, {"type": "image", "source": {"type": "url", "url": "https://x"}})]},
        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw0KGgo="}},
        {"type": "document", "title": text(), "source": pick(
            {"type": "base64", "media_type": "application/pdf", "data": PDF}, {"type": "text", "media_type": "text/plain", "data": text()},
            {"type": "url", "url": "https://x"}, {"type": "content", "content": pick(text(), [{"type": "text", "text": text()}])})},
        {"type": "search_result", "title": "t", "source": "s", "content": [{"type": "text", "text": text()}]},
        {"type": "text", "text": text()},
    )


def tool():
    kind = R.randrange(8)
    if kind == 0:
        return {"type": pick("advisor_20260301", "tool_search_tool_bm25_20251119", "tool_search_tool_regex_20251119", "web_search_20250305"), "name": "s"}
    out = {"name": R.choice(NAMES if chance(0.1) else NAMES[:3]), "description": text(), "input_schema": {"type": "object", "properties": {"q": {"type": "string"}}}}
    for key, values in (("type", ("custom", None)), ("allowed_callers", (["direct"], None, ["x"])), ("defer_loading", (False, True, 0, None)), ("strict", (True,)), ("cache_control", ({"type": "ephemeral"},))):
        if chance(0.12):
            out[key] = R.choice(values)
    return out


def request(simple):
    if simple:
        def content():
            return ordinary() if chance(0.5) else [{"type": "text", "text": ordinary()} for _ in range(R.randint(1, 3))]
        messages = [{"role": pick("user", "assistant"), "content": content()} for _ in range(R.randint(1, 4))]
    else:
        messages = []
        for _ in range(R.randint(1, 5)):
            role = pick("user", "assistant", "user", "assistant", "system" if chance(0.2) else "user")
            messages.append({"role": role, "content": text() if chance(0.4) else some(0, 4, lambda: block(role))})
        if chance(0.4):
            name = R.choice(NAMES[:3])
            messages += [{"role": "assistant", "content": [{"type": "tool_use", "id": "z1", "name": name, "input": {"a": 1}}]},
                         {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "z1", "content": text()}]}]
        if chance(0.05):
            messages[-1]["output_config"] = {"effort": "low"}
    body = {"model": ALIAS, "max_tokens": pick(1, 64, 4096, 200000), "messages": messages}
    if chance(0.5):
        body["stream"] = chance(0.8)
    options = {
        "system": lambda: pick(ordinary(), [{"type": "text", "text": ordinary()}]),
        "temperature": lambda: pick(0, 0.5, 1, 1.0, 1.5 if chance(0.2) else 0.25), "top_p": lambda: 0.9,
        "top_k": lambda: pick(1, 40), "stop_sequences": lambda: pick([], ["a", "é"]),
    }
    if not simple:
        options |= {
            "metadata": lambda: {"user_id": text()}, "thinking": lambda: {"type": "enabled", "budget_tokens": 1024},
            "tools": lambda: some(0, 4, tool), "tool_choice": lambda: pick({"type": "auto"}, {"type": "any"}, {"type": "none"}, {"type": "tool", "name": R.choice(NAMES[:3])}, {"type": "auto", "disable_parallel_tool_use": True}),
            "output_config": lambda: pick({"effort": "low"}, {"format": {"type": "json_schema", "schema": {"type": "object"}}}, {"format": None}, {"x": 1}),
            "output_format": lambda: pick(None, {"type": "json_schema", "schema": {}}),
            "context_management": lambda: {"edits": some(0, 3, lambda: pick({"type": "compact_20260112"}, {"type": "clear_tool_uses_20250919"}, 1))},
            "cache_control": lambda: {"type": "ephemeral"}, "service_tier": lambda: "auto",
            "mcp_servers": lambda: [], "container": lambda: "c", "n": lambda: 1, "max_output_tokens": lambda: 5,
        }
    for name, make in options.items():
        if chance(0.18):
            body[name] = make()
    return often(body, 0.15 if simple else 0.35)


# --- replies ----------------------------------------------------------------------------------


def usage():
    out = {"input_tokens": R.randint(0, 50), "output_tokens": R.randint(0, 40)}
    if chance(0.6):
        out |= {"cache_creation_input_tokens": pick(0, 7), "cache_read_input_tokens": R.randint(0, 5)}
    if chance(0.3):
        out["cache_creation"] = {"ephemeral_5m_input_tokens": pick(0, 7), "ephemeral_1h_input_tokens": 0}
    if chance(0.1):
        out["service_tier"] = pick("standard", "priority", None)
    return often(out, 0.12)


def reply_block(plain):
    kind = 0 if plain else R.randrange(6)
    if kind < 3:
        return {"type": "text", "text": text()} | ({"citations": pick(None, [], [1])} if chance(0.1) else {})
    if kind == 3:
        return {"type": "thinking", "thinking": text(), "signature": "s"}
    if kind == 4:
        return pick({"type": "redacted_thinking", "data": "x"}, {"type": "server_tool_use", "id": "s", "name": "web_search", "input": {}}, {"type": "text", "text": KEY})
    return {"type": "tool_use", "id": pick("c1", "c2", "c3", ""), "name": R.choice(NAMES[:3]), "input": {"q": text()}}


def reason(content):
    calls = any(part["type"] == "tool_use" for part in content)
    return "tool_use" if calls and chance(0.9) else pick("end_turn", "max_tokens", "stop_sequence", "refusal", "new", None if chance(0.3) else "end_turn")


def message(plain):
    content = some(0, 3, lambda: reply_block(plain))
    return {"id": "msg_1", "type": "message", "role": "assistant", "model": "claude-x", "content": content,
            "stop_reason": reason(content), "stop_sequence": pick(None, None, "a"), "usage": usage()}


def damage(raw):
    kind = R.randrange(14)
    at = R.randint(0, len(raw))
    if kind < 5:
        return raw
    if kind == 5:
        return raw[:at]
    if kind == 6:
        return raw[:at] + bytes([R.choice(b'"\\{}[],:x\xff\x00 1-.eu\n')]) + raw[at:]
    if kind == 7:
        return raw[:at] + bytes([R.randrange(256)]) + raw[at + 1:]
    if kind == 8:
        return pick(b"\xef\xbb\xbf" + raw, b"", b"[1,2]", b"null", b'"x"', b" 7 ")
    if kind == 9:
        with contextlib.suppress(UnicodeError):
            return raw.decode().encode(pick("utf-16", "utf-16-le", "utf-32", "utf-16-be", "utf-32-be"))[:pick(None, None, -1)]
        return raw
    if kind == 10:
        return raw.replace(b'"stop_sequence"', pick(b'"model":"dup","stop_sequence"', b'"usage":{"input_tokens":1,"output_tokens":2},"stop_sequence"', b'"id":NaN,"stop_sequence"'), 1)
    if kind == 11:
        return raw.replace(b'"text":', pick(b'"text":"\\ud800","y":', b'"text":1e999,"y":', b'"text":-Infinity,"y":'), 1)
    if kind == 12:
        return raw + pick(b"x", b"\n\n", b"{}")
    return raw


def events(plain):
    content = some(0, 3, lambda: reply_block(plain))
    first = {"input_tokens": R.randint(1, 50), "output_tokens": pick(0, 1)}
    if chance(0.6):
        first |= {"cache_creation_input_tokens": pick(0, 7), "cache_read_input_tokens": R.randint(0, 5)}
        if chance(0.4):
            first["cache_creation"] = {"ephemeral_5m_input_tokens": first["cache_creation_input_tokens"], "ephemeral_1h_input_tokens": 0}
    if chance(0.1):
        first = usage()
    last = {"output_tokens": R.randint(1, 60)} | (first if chance(0.2) else {}) | ({"input_tokens": 9} if chance(0.05) else {})
    if chance(0.1):
        last = usage()
    out = [{"type": "message_start", "message": message(plain) | {"content": [], "stop_reason": None, "stop_sequence": None, "usage": first}}]
    for index, part in enumerate(content):
        kind = part["type"]
        start = dict(part)
        deltas = []
        if kind == "text":
            start["text"] = ""
            whole = part["text"]
            cut = R.randint(0, len(whole))
            deltas = [{"type": "text_delta", "text": whole[:cut]}, {"type": "text_delta", "text": whole[cut:]}]
        elif kind == "thinking":
            start |= {"thinking": "", "signature": ""}
            deltas = [{"type": "thinking_delta", "thinking": part["thinking"]}, {"type": "signature_delta", "signature": "s"}]
        elif kind == "tool_use":
            start["input"] = {}
            deltas = [{"type": "input_json_delta", "partial_json": '{"q":'}, {"type": "input_json_delta", "partial_json": "1}"}]
        out.append({"type": "content_block_start", "index": index, "content_block": start})
        out += [{"type": "content_block_delta", "index": index, "delta": delta} for delta in deltas]
        out.append({"type": "content_block_stop", "index": index})
    out.append({"type": "message_delta", "delta": {"stop_reason": reason(content), "stop_sequence": None}, "usage": last})
    out.append({"type": "message_stop"})
    for _ in range(R.choice((0, 0, 1, 2))):
        out.insert(R.randint(0, len(out)), {"type": "ping"})
    while chance(0.3):
        at = R.randrange(len(out))
        kind = R.randrange(7)
        if kind == 0:
            del out[at]
        elif kind == 1:
            out.insert(at, R.choice(out))
        elif kind == 2:
            other = R.randrange(len(out))
            out[at], out[other] = out[other], out[at]
        elif kind == 3:
            out.insert(at, pick({"type": "error", "error": {"type": "overloaded_error", "message": KEY}}, {"type": "future_event", "x": 1}, {"error": "x"}, 1, [], None, {"type": 5}))
        else:
            out[at] = mutate(out[at]) if isinstance(out[at], (dict, list)) else out[at]
        if not out:
            out.append({"type": "ping"})
    return out


def frame(event, *, named):
    raw = json.dumps(event, ensure_ascii=chance(0.2), separators=(",", ":")).encode("utf-8", "surrogatepass")
    name = event.get("type") if isinstance(event, dict) else None
    head = f"event: {name}\n".encode() if named and isinstance(name, str) else b""
    odd = R.randrange(40)
    end = b"\n"
    if odd == 0:
        raw = raw.replace(b",", b",\ndata: ", 1)
    elif odd == 1:
        head = pick(b": note\n", b"id: 1\nretry: 5\n", b"event: other\n", b"event:message\n", b"event: a\nevent: b\n") + head
    elif odd == 2:
        head, end = head.replace(b"\n", b"\r\n"), b"\r\n"
    elif odd == 3:
        raw = damage(raw)
    elif odd == 4:
        return b": comment\n\n" + head + b"data:" + raw + b"\n\n"
    elif odd == 5:
        raw = raw.replace(b"message_start", b"message\\u005fstart")
    elif odd == 6:
        return head + b" data: " + raw + b"\n\n"
    elif odd == 7:
        raw = raw.replace(b":", b" : ", 2)
    return head + b"data: " + raw + end + end


def framed(items, *, named):
    """Chunks of one event each. The last one can be cut off."""
    chunks = [frame(item, named=named) for item in items]
    # Any blank line ends an event, also one that damage put in.
    whole = b"".join(chunks)
    if chance(0.08):
        whole = whole[:R.randint(0, len(whole))]
    return whole


def one_each(whole):
    from forgebench_gateway.sse_frame import split_events
    pending = bytearray()
    chunks = [event.raw for event in split_events(pending, whole)]
    return chunks + ([bytes(pending)] if pending else [])


# --- Python -----------------------------------------------------------------------------------


class Body(httpx.AsyncByteStream):
    def __init__(self, chunks, complete):
        self.chunks, self.complete = chunks, complete

    async def __aiter__(self):
        for chunk in self.chunks:
            yield chunk
        if not self.complete:
            raise httpx.ReadError("cut")


def rendered(response, outcome=None):
    return {"status": response.status_code, "body": response.body.decode("latin-1"),
            "retry": response.headers.get("x-should-retry") != "false", "outcome": outcome}


def refused(exc):
    body, headers = standalone_error(exc)
    return {"status": exc.status_code or 502, "body": json.dumps(body, ensure_ascii=False).encode("utf-8", "replace").decode("latin-1"),
            "retry": headers.get("x-should-retry") != "false"}


def detail(exc):
    body = {"type": "error", "error": {"message": exc.detail}}
    return {"status": exc.status_code, "body": json.dumps(body), "retry": True, "http": True}


def blocked(messages):
    error = {"code": "tool_response_blocked", "message": "Tool response not permitted"}
    body = {"type": "error", "error": {**error, "type": "api_error"}} if messages else {"error": error}
    return {"status": 502, "body": json.dumps(body), "retry": False}


async def read(chunks):
    out, clean = b"", True
    try:
        async for chunk in chunks:
            out += chunk
    except (GatewayError, httpx.HTTPError, TimeoutError):
        clean = False
    finally:
        await chunks.aclose()
    return {"status": 200, "stream": out.decode("latin-1"), "clean": clean}


def settled(outcome):
    usage = outcome.usage
    final = usage is not None and (outcome.usage_final if outcome.streamed else not outcome.usage_unverified)
    if final:
        counts = [usage.get(k) for k in ("prompt_tokens", "completion_tokens", "total_tokens")]
        final = all(type(n) is int and n >= 0 for n in counts) and counts[2] == counts[0] + counts[1]
    return [outcome.state, counts[:2] if final else None]


class Seen:
    def __init__(self, outcome, streamed):
        self.__dict__.update({k: getattr(outcome, k) for k in ("usage", "usage_final", "usage_unverified", "state")})
        self.streamed = streamed


async def python_call(case, state):
    try:
        body = _client_json(case["raw"])
    except (ValueError, RecursionError):
        return {"unparsed": True}
    family, count = case["family"], case["count"]
    path = "/v1/messages/count_tokens" if count else "/v1/messages"
    headers = httpx.Headers(case["headers"])

    async def receive():
        return {"type": "http.request", "body": case["raw"], "more_body": False}

    scope = {"type": "http", "method": "POST", "path": path, "query_string": b"",
             "headers": [(k.lower().encode(), v.encode("latin-1")) for k, v in case["headers"]]}
    request = Request(scope, receive)
    offered = None
    calls, outcomes, sent, upstreams = [], [], [], []

    async def admit(call):
        calls.append(call)

        async def finish(outcome):
            outcomes.append(Seen(outcome, call.stream and outcome.status == 200))
        return finish

    replies = iter(case["replies"])

    async def provider(req):
        sent.append(req.content.decode("latin-1"))
        upstreams.append(req)
        reply = next(replies)
        kind = "text/event-stream" if body.get("stream") is True else "application/json"
        return httpx.Response(reply["status"], headers={"content-type": kind}, stream=Body(reply["chunks"], reply["complete"]))

    state["provider"] = provider
    destination = (("host", case["host"]),) if family == "anthropic_compatible" else ()
    target = native.Target(family, case["model"], case["key"], destination, timeout=5.0)
    result = None
    try:
        if case["allowed"] is not None:
            await checks.require_plain_messages(request, body, "checked Messages")
            try:
                offered = checked_messages.request_tools(body, frozenset(case["allowed"]))
            except ToolPermissionError:
                raise HTTPException(403, "Messages request not permitted. This alias accepts only its listed custom tools "
                                         "and no server-side features") from None
        if family == "anthropic_compatible":
            await checks._require_customer_messages(request, path, body)
        result = await native.invoke(target, path, body, headers, admit)
        try:
            if offered is not None:
                _check_tools(result, offered, path, family, named=False)
        except ToolPermissionError:
            answer = blocked(True)
        else:
            if result.chunks is not None:
                answer = await read(result.chunks)
            else:
                answer = rendered(_json_reply(result.json_body, result.status_code))
    except HTTPException as exc:
        return detail(exc)
    except GatewayError as exc:
        answer = refused(exc)
    if not calls:
        return answer
    (call,), (outcome,) = calls, outcomes
    answer["outcome"] = settled(outcome)
    answer["sent"], answer["url"] = sent, str(upstreams[0].url)
    keep = ("anthropic-version", "content-type", "anthropic-beta")
    answer["headers"] = {k: v for k, v in upstreams[0].headers.items() if k in keep}
    assert all(r.headers["x-api-key"] == case["key"] for r in upstreams)
    bound = call.prompt_bound
    media = bool(bound.images or bound.pdf_pages or bound.audio_seconds or bound.audio_tokens or bound.audio_out)
    answer["call"] = [call.estimated_prompt_tokens, call.estimated_completion_tokens, bound.text, bound.unbounded, media,
                      bound.cache_writes, call.requested_output_tokens]
    answer["full"] = None
    if family == "anthropic" and not count and native._text_deployment_request(path, body):
        upstream = {**body, "model": case["model"]}
        with contextlib.suppress(TypeError, ValueError, AttributeError):
            answer["full"] = execution.full_input_tokens(call, upstream)
    return answer


async def python_chat(case):
    offered = frozenset(case["allowed"])
    family = case["family"]
    if case["stream"]:
        async def chunks():
            for chunk in one_each(case["raw"]):
                yield chunk
            if not case["complete"]:
                raise httpx.ReadError("cut")
        source = chunks()

        class Opened:
            async def aclose(self):
                await source.aclose()
        checked = checked_chat_stream.check_stream(OwnedStream(source, Opened()), offered, azure=family == "azure", named=case["named"])
        return await read(checked)
    try:
        body = json.loads(case["raw"])
        result = GatewayCompletion(body, "m", 0, 0)
        _check_tools(result, offered, execution.CHAT, family, named=case["named"])
        return rendered(_json_reply(result.body))
    except ToolPermissionError:
        return blocked(False)


# --- Chat replies -----------------------------------------------------------------------------


def chat_call(index=None):
    out = {"id": pick("c1", "c2", "c3", " "), "type": "function", "function": {"name": R.choice(NAMES[:3]), "arguments": pick("{}", '{"q":"é\\n"}', "{", "")}}
    return out if index is None else {"index": index, **out}


def chat_reply():
    calls = some(1, 3, chat_call) if chance(0.5) else None
    msg = {"role": "assistant", "content": pick(None, text())} | ({"tool_calls": calls} if calls or chance(0.2) else {})
    if chance(0.1):
        msg[pick("refusal", "function_call", "audio", "reasoning")] = pick(None, "x", {"name": "a"})
    finish = "tool_calls" if calls and chance(0.8) else pick("stop", "length", "content_filter")
    body = {"id": "x", "object": "chat.completion", "created": 5, "model": ALIAS, "choices": [{"index": 0, "message": msg, "finish_reason": finish}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3, "cost": 1.50}, "service_tier": pick("default", None, 1.5), "extra": pick({}, "x")}
    return often(body, 0.4)


def chat_chunks(azure):
    base = {"id": "x", "object": "chat.completion.chunk", "created": 5, "model": ALIAS}

    def chunk(delta, finish=None, **more):
        choice = {"index": 0, "delta": delta, "finish_reason": finish}
        if azure and chance(0.3):
            choice["content_filter_results"] = pick({}, {"hate": {"filtered": chance(0.1), "severity": "safe"}}, {"jailbreak": {"error": 1}} if chance(0.1) else {})
        return {**base, "choices": [choice], **more}
    out = [chunk({"role": "assistant", "content": pick("", None)})]
    if azure:
        out.insert(0, {**base, "choices": [], "prompt_filter_results": [{"prompt_index": 0, "content_filter_results": {"hate": {"filtered": False}}}]})
    out += [chunk({"content": text()}) for _ in range(R.randint(0, 3))]
    calls = R.choice((0, 0, 1, 1, 2, 3))
    for index in range(calls):
        whole = pick("{}", '{"q":"é\\n😀"}', '{"q":' if chance(0.2) else "{}")
        first = chat_call(index)
        first["id"] = f"c{index}" if chance(0.95) else "c0"
        first["function"] |= {"arguments": pick("", whole[:2])}
        out.append(chunk({"tool_calls": [first]}))
        rest = whole[len(first["function"]["arguments"]):]
        cut = R.randint(0, len(rest))
        out += [chunk({"tool_calls": [{"index": index, "function": {"arguments": part}}]}) for part in (rest[:cut], rest[cut:])]
    out.append(chunk({}, "tool_calls" if calls and chance(0.8) else pick("stop", "length", "content_filter")))
    if azure and chance(0.3):
        out.append({**base, "choices": [{"index": 0, "finish_reason": None, "content_filter_results": {}, "content_filter_offsets": {"check_offset": 1}}]})
    if chance(0.7):
        out.append({**base, "choices": [], "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}})
    while chance(0.35):
        at = R.randrange(len(out))
        kind = R.randrange(5)
        if kind == 0 and len(out) > 1:
            del out[at]
        elif kind == 1:
            out.insert(at, R.choice(out))
        elif kind == 2:
            other = R.randrange(len(out))
            out[at], out[other] = out[other], out[at]
        else:
            out[at] = mutate(out[at])
    whole = framed(out, named=False)
    return whole if chance(0.05) else whole + b"data: [DONE]\n\n" * pick(1, 1, 1, 1, 1, 1, 1, 2)


# --- comparing --------------------------------------------------------------------------------


def same(a, b):
    if type(a) in (int, float) and type(b) in (int, float):
        return a == b or a != a and b != b
    if type(a) is not type(b):
        return False
    if isinstance(a, dict):
        return a.keys() == b.keys() and all(same(a[k], b[k]) for k in a)
    if isinstance(a, list):
        return len(a) == len(b) and all(map(same, a, b))
    return a == b


def loads(raw):
    try:
        return json.loads(raw.encode("latin-1").decode())
    except (ValueError, UnicodeError, RecursionError):
        return raw


def sse(raw):
    out = []
    for event in one_each(raw.encode("latin-1")):
        lines = event.replace(b"\r\n", b"\n").split(b"\n")
        data = b"\n".join(line[5:].strip() for line in lines if line.startswith(b"data:"))
        out.append([[line.decode("latin-1") for line in lines if not line.startswith(b"data:")], loads(data.decode("latin-1"))])
    return out


def difference(ours, theirs):
    """The first part that differs, or None. `ours` is native, `theirs` Python."""
    if "split" in ours:
        return "split"
    if ours.get("unparsed") or theirs.get("unparsed"):
        return None if ours.get("unparsed") and theirs.get("unparsed") else "unparsed"
    if ours["status"] != theirs["status"]:
        return "status"
    if ("stream" in ours) != ("stream" in theirs):
        return "stream"
    if "stream" in ours:
        if ours["clean"] != theirs["clean"]:
            return "end"
        if not same(sse(ours["stream"]), sse(theirs["stream"])):
            return "events"
    elif theirs.get("http"):
        if loads(ours["body"])["error"]["message"] != loads(theirs["body"])["error"]["message"]:
            return "message"
    else:
        if ours["retry"] != theirs["retry"]:
            return "retry"
        if not same(loads(ours["body"]), loads(theirs["body"])):
            return "body"
    if ("sent" in ours) != ("sent" in theirs):
        return "sent"
    if "sent" not in ours:
        return None
    if len(ours["sent"]) != len(theirs["sent"]) or not all(same(loads(a), loads(b)) and list(loads(a)) == list(loads(b)) for a, b in zip(ours["sent"], theirs["sent"])):
        return "sent"
    if ours["url"] != theirs["url"] or dict(ours["headers"]) != theirs["headers"]:
        return "headers"
    if ours["call"] != theirs["call"]:
        return "call"
    if ours["outcome"] != theirs["outcome"]:
        return "outcome"
    if theirs["full"] is not None and ours["full"] != theirs["full"]:
        return "full"
    return None


SCALARS = {"index", "estimated_tokens", "replayed", "incomplete"}
STRINGS = {"toolset_name", "id", "type", "role", "model", "stop_reason", "stop_sequence", "text", "thinking", "signature", "data", "name", "partial_json"}
MEMBERS = {
    "message": {"id", "type", "role", "model", "content", "stop_reason", "stop_sequence", "stop_details", "usage", "container", "context_management", "diagnostics", "input_transformations"},
    "text": {"type", "text", "citations"}, "thinking": {"type", "thinking", "signature"}, "redacted_thinking": {"type", "data"},
    "tool_use": {"type", "id", "name", "input", "caller", "toolset_name"},
    "text_delta": {"type", "text"}, "citations_delta": {"type", "citation"}, "thinking_delta": {"type", "thinking", "estimated_tokens"},
    "signature_delta": {"type", "signature"}, "input_json_delta": {"type", "partial_json"},
    "message_delta.delta": {"stop_reason", "stop_sequence", "stop_details", "container"},
    "message_start": {"type", "message"}, "content_block_start": {"type", "index", "content_block"},
    "content_block_delta": {"type", "index", "delta", "replayed"}, "content_block_stop": {"type", "index", "incomplete"},
    "message_delta": {"type", "delta", "usage", "context_management", "input_transformations"}, "error": {"type", "error"},
}


def checked_only(value, kind):
    """What the check lets through of a Python reply. Raises where a text isn't a string."""
    out = {}
    for key, item in value.items():
        if key not in MEMBERS.get(kind, {"type"}):
            continue
        if key in STRINGS and item is not None and not isinstance(item, str):
            raise TypeError(key)
        if key in SCALARS and isinstance(item, (dict, list)):
            raise TypeError(key)
        if key == "message":
            item = checked_only(item, "message")
        elif key == "content":
            item = [checked_only(part, part["type"]) for part in item]
        elif key == "content_block":
            item = checked_only(item, item["type"])
        elif key == "delta":
            item = checked_only(item, "message_delta.delta" if kind == "message_delta" else item["type"])
        out[key] = item
    return out


def unknown_member(part, ours, theirs):
    if "stream" in theirs:
        try:
            cleaned = [[names, checked_only(data, data["type"])] for names, data in sse(theirs["stream"])]
        except TypeError:
            return "upstream_stream_failed" in ours.get("stream", ours.get("body", "")) or "tool_response_blocked" in ours.get("stream", "")
        return part == "events" and same(cleaned, sse(ours["stream"]))
    body = loads(theirs["body"])
    if "choices" in body:
        return part == "status" and ours["status"] == 502 and '"tool_response_blocked"' in ours["body"]
    try:
        cleaned = checked_only(body, "message")
    except TypeError:
        return part == "status" and ours["status"] == 502
    return part == "body" and same(cleaned, loads(ours["body"]))


CHAT = {
    "reply": {"id", "object", "created", "model", "service_tier", "system_fingerprint", "usage", "metadata", "moderation",
              "prompt_filter_results", "prompt_annotations", "choices"},
    "choice": {"index", "finish_reason", "logprobs", "content_filter_results", "content_filter_offsets", "message"},
    "message": {"role", "content", "refusal", "tool_calls", "function_call", "annotations", "audio", "reasoning_content", "reasoning"},
    "call": {"id", "type", "index", "function"}, "function": {"name", "arguments"},
}


def chat_only(value, kind="reply"):
    """The members of a buffered Chat reply that `reply_members.py` passes on."""
    inner = {"choices": "choice", "message": "message", "tool_calls": "call", "function": "function"}
    out = {k: v for k, v in value.items() if k in CHAT[kind]}
    for name, inside in inner.items():
        if name in out and name in CHAT[kind] and out[name] is not None:
            out[name] = [chat_only(v, inside) for v in out[name]] if isinstance(out[name], list) else chat_only(out[name], inside)
    return out


def shows_less(ours, theirs):
    """Python shows a key in an error inside a 2xx, and nothing else differs."""
    def hide(value, error=False):
        if isinstance(value, dict):
            error = error or value.get("type") == "error" or value.get("error") is not None
            return {k: hide(v, error) for k, v in value.items()}
        if isinstance(value, list):
            return [hide(v, error) for v in value]
        return value.replace(KEY, "***") if error and isinstance(value, str) else value
    if "stream" in theirs:
        # A line with a space before its name counts as a name in `sse`.
        plain = lambda n: [line.replace(KEY, "***") if "error" in line else line for line in n]  # noqa: E731
        return same([[plain(n), hide(v, any("error" in line for line in n))] for n, v in sse(theirs["stream"])], sse(ours["stream"]))
    return same(hide(loads(theirs["body"])), loads(ours["body"]))


def accepted(part, ours, theirs):
    """Differences that stay. README.md gives the reasons."""
    if part in ("events", "body") and shows_less(ours, theirs):
        return "key in an error inside a success, which only Python shows"
    if part == "events" and not ours["clean"] and theirs["stream"].startswith(ours["stream"]) and "\n" not in theirs["stream"][len(ours["stream"]):]:
        return "unfinished line at the end of a lost stream, which only Python sends"
    if part == "status" and "ReadError" in ours["body"] and "stream" in theirs and "\n" not in theirs["stream"]:
        return "stream lost within its first line: 502 instead of 200"
    if part == "events" and "upstream_stream_failed" in ours["stream"] and "upstream_stream_failed" in theirs["stream"] \
            and theirs["stream"].startswith(ours["stream"].rpartition("event: error")[0]):
        return "refused at an event that Python was still holding back: fewer events before the same error"
    if part == "body" and "choices" in loads(theirs["body"]) and same(chat_only(loads(ours["body"])), loads(theirs["body"])):
        return "unknown member of a checked Chat reply, which Python leaves out"
    if part == "outcome" and ours["outcome"][0] == theirs["outcome"][0] and ours["outcome"][1] is None and theirs["outcome"][1]:
        return "counter above 64 bits" if max(theirs["outcome"][1]) >= 2**64 else None
    if part == "status" and "ReadError" in ours["body"] and [
        e[1]["error"]["code"] for e in sse(theirs.get("stream", "")) if isinstance(e[1], dict)
    ] == ["upstream_stream_failed"]:
        return "cut before the first checked event: 502 instead of 200 with an error event"
    if part == "call" and all(a == b or a == 2**64 - 1 < b for a, b in zip(ours["call"], theirs["call"])):
        return "output limit above 64 bits"
    if part == "body" and "could not be encoded" in ours["body"] and "tool_response_blocked" in theirs["body"]:
        return "blocked reply that no JSON can carry: other message"
    if part in ("status", "body", "events", "end") and 200 <= theirs.get("status", 0) < 300 and unknown_member(part, ours, theirs):
        return "member of a checked reply that the check doesn't know"
    return None


THINKING = b'{"type":"error","error":{"type":"invalid_request_error","message":"messages.1: Invalid `signature` in `thinking` block"}}'


def reply(stream, plain):
    status = 200 if chance(0.97) else pick(201, 202)
    if stream:
        raw = framed(events(plain), named=chance(0.9)) if chance(0.98) else pick(b"", encode(message(plain)), b"data: x")
        complete = chance(0.9)
        return {"status": status, "raw": raw, "chunks": one_each(raw), "complete": complete}
    raw = damage(encode(often(message(plain), 0.25)))
    return {"status": status, "raw": raw, "chunks": [raw], "complete": True}


def make(kind):
    if kind == "chat":
        family = pick("openai", "azure", "openai_compatible")
        stream = chance(0.7)
        raw = chat_chunks(family == "azure") if stream else encode(chat_reply())
        return {"kind": "chat", "family": family, "stream": stream, "raw": raw, "allowed": pick(["lookup", "send_mail", "delete"], ["lookup"], []) if chance(0.5) else NAMES[:3],
                "named": chance(0.3), "complete": chance(0.93)}
    compatible = kind == "compatible"
    body = request(compatible)
    allowed = None
    if kind == "checked":
        allowed = NAMES[:3] if chance(0.8) else pick([], ["lookup"])
        if chance(0.7):
            for name in ("output_format", "context_management", "mcp_servers", "container", "n", "max_output_tokens"):
                body.pop(name, None)
            body["tools"] = [{"name": name, "input_schema": {}} for name in allowed]
            body["messages"] = [{"role": "user", "content": ordinary()}]
    body["model"] = ALIAS  # The gateway has found the alias before it gets here.
    count = kind == "native" and chance(0.15) or kind == "checked" and chance(0.1)
    headers = [["content-type", "application/json"]]
    if chance(0.25):
        headers.append(pick(["anthropic-version", "2023-06-01"], ["anthropic-version", "2024-01-01"], ["Anthropic-Beta", " b, a ,,a"],
                            ["anthropic-beta", "compact-2026-01-12"], ["anthropic-version", ""], ["idempotency-key", "k"], ["x-stainless-retry-count", pick("0", "1")]))
    stream = body.get("stream") is True
    # Most replies fit the family and the request, so that both run to the end.
    replies = [{"kind": 0} and reply(stream, compatible) for _ in range(2)]
    if count:
        replies[0]["raw"] = damage(encode(pick({"input_tokens": 5}, {"input_tokens": pick(True, -1, 1.0, "5", None, 10**25)}, {"input_tokens": 3, "content": [1]}, {"model": "x"})))
        replies[0]["chunks"], replies[0]["complete"] = [replies[0]["raw"]], True
    if chance(0.12):
        bad = pick(THINKING, THINKING, THINKING.replace(b"signature", b"text"), b'{"error":{"message":"must contain thinking"}}', b"oops")
        replies.insert(0, {"status": pick(400, 400, 400, 422), "raw": bad, "chunks": [bad], "complete": True})
    return {"kind": kind, "family": "anthropic_compatible" if compatible else "anthropic", "raw": encode(body), "headers": headers, "count": count,
            "allowed": allowed, "alias": ALIAS, "model": pick("claude-x", ALIAS) if chance(0.2) else "claude-sonnet-4-5", "key": KEY, "host": HOST, "replies": replies}


async def main():
    oracle, seed, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    R.seed(seed)
    state = {}

    async def provider(request):
        return await state["provider"](request)

    process = subprocess.Popen([oracle], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    tally, found, crashes = collections.Counter(), collections.defaultdict(list), collections.Counter()
    known = collections.Counter()
    pools = transport.ClientPools(mock_provider=provider)
    async with pools.lifespan():
        with pools.bind():
            for number in range(count):
                kind = R.choice(("native", "native", "compatible", "checked", "checked", "chat"))
                case = make(kind)
                wire = {k: v for k, v in case.items() if k not in ("raw", "replies")} | {"body": case["raw"].decode("latin-1"), "seed": R.randrange(1, 2**60)}
                if "replies" in case:
                    wire["replies"] = [{"status": r["status"], "complete": r["complete"], "body": r["raw"].decode("latin-1")} for r in case["replies"]]
                process.stdin.write(json.dumps(wire) + "\n")
                process.stdin.flush()
                ours = json.loads(process.stdout.readline())
                try:
                    theirs = await (python_chat(case) if kind == "chat" else python_call(case, state))
                except Exception as exc:  # noqa: BLE001 - Python would answer 500
                    crashes[f"{kind}: {type(exc).__name__}: {str(exc)[:70]} -> native {ours.get('status')}"] += 1
                    continue
                part = difference(ours, theirs)
                shape = "stream" if "stream" in theirs else "buffered" if theirs.get("status") == 200 else "refused"
                tally[f"{kind} {shape}"] += 1
                if part and (why := accepted(part, ours, theirs)):
                    known[why] += 1
                elif part:
                    found[f"{kind} {part}"].append((number, wire, ours, theirs))
    process.stdin.close()
    bad = sum(map(len, found.values()))
    print(f"seed {seed}: {sum(tally.values())} compared, {bad} differ, {sum(crashes.values())} where Python raised")
    print("  " + ", ".join(f"{k} {v}" for k, v in sorted(tally.items())))
    for why, n in known.items():
        print(f"  accepted {n}: {why}")
    for text_, n in crashes.most_common(12):
        print(f"  raised {n}: {text_}")
    for name, cases in found.items():
        print(f"\n== {name}: {len(cases)}")
        for number, wire, ours, theirs in cases[:2]:
            keys = {"split": ("split",), "body": ("body",), "retry": ("body",), "events": ("stream",), "end": ("stream",)}.get(name.split()[1], (name.split()[1],))
            side = {side: json.dumps({k: seen.get(k) for k in keys})[:1200] for side, seen in (("native", ours), ("python", theirs))}
            print(f"  #{number}\n   case   {json.dumps(wire)[:1600] if '-v' in sys.argv else ''}\n   native {side['native']}\n   python {side['python']}")
    sys.exit(bool(bad))


asyncio.run(main())
