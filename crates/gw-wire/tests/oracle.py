"""Write what the Python gateway does with generated and recorded inputs, one JSON case per line.

    python oracle.py OUT SEED STREAMS OTHERS [CORPUS]

tests/python.rs runs this and compares. Every stream is fed to Python whole, byte by byte, cut at
every single position and at 20 random sets of positions. Needs the gateway on PYTHONPATH and, for AWS
streams, botocore (GW_WIRE_BOTOCORE names a directory that holds it). Recorded streams are always cut
in 22 ways, and at every position if they are in the shard GW_WIRE_SHARD=i/n, by default 0/20.
"""

import asyncio
import json
import logging
import os
import random
import struct
import sys
from binascii import crc32
from pathlib import Path

sys.path.append(os.environ.get("GW_WIRE_BOTOCORE", "/nonexistent"))

from fastapi import HTTPException  # noqa: E402
from forgebench_gateway import harness_wire, response_contract  # noqa: E402
from forgebench_gateway.gateway_core import contracts  # noqa: E402
from forgebench_gateway.gateway_core.errors import GatewayError, UnusableReply  # noqa: E402
from forgebench_gateway.gateway_core.results import GatewayCompletion, PassthroughResult  # noqa: E402
from forgebench_gateway.providers import execution, openai_chat, responses, uploads, usage  # noqa: E402
from forgebench_gateway.providers.streams import EventStreamDecoder, SseEvents  # noqa: E402

logging.disable(logging.CRITICAL)
EVERY_CUT = True
PATHS = {"chat": execution.CHAT, "messages": execution.PATH_MESSAGES, "responses": execution.PATH_RESPONSES,
         "compact": execution.PATH_RESPONSES_COMPACT, "count_tokens": execution.PATH_COUNT_TOKENS}
FAMILIES = {
    "chat": ["openai", "openai", "azure", "gemini", "vertex", "anthropic", "bedrock", "groq", "cohere"],
    "messages": ["anthropic", "anthropic", "anthropic_compatible", "minimax"],
    "responses": ["openai", "openai", "azure", "openai_compatible_responses", "xai"],
}


# ---- Running Python ----

class Chunks:
    def __init__(self, chunks, ending, evidence):
        self.chunks, self.ending, self.evidence = iter(chunks), ending, evidence
        self.usage_final, self.private_usage, self.read = False, None, 0

    def __aiter__(self):
        return self

    async def __anext__(self):
        for chunk in self.chunks:
            self.read += 1
            return chunk
        if self.ending in ("failed", "broken"):
            raise UnusableReply("cut")
        self.usage_final, self.private_usage = self.evidence
        raise StopAsyncIteration

    async def aclose(self):
        pass


def call(path, family):
    return execution.Call(PATHS[path], "m", family, "m", True, 1, 1, None, None)


async def observe(path, family, chunks, ending, evidence):
    seen = []

    async def finish(outcome):
        seen.append(outcome)

    if ending == "broken" and path == "chat" and family not in ("gemini", "vertex", "vertex_express", "anthropic", "bedrock", "cohere"):
        # openai_chat.py relays whole events and ends a broken stream with an error event. cohere.py doesn't use it.
        events = SseEvents()
        chunks = [b"".join(f.raw for f in events.feed(c)) for c in chunks] + [openai_chat._error_event("broke", 500)]
        ending, evidence = "clean", (False, None)
    stream = execution._ObservedStream(Chunks(chunks, ending, evidence), call(path, family), finish)
    try:
        if ending == "cancelled":
            for _ in chunks:
                await stream.__anext__()
            await stream.aclose()
        else:
            async for _ in stream:
                pass
    except UnusableReply:
        pass
    except Exception as exc:  # noqa: BLE001 - Python has no outcome, or one after an internal error
        return {"raised": type(exc).__name__}
    (o,) = seen
    return outcome(o)


def outcome(o):
    return {"state": o.state, "usage": o.usage, "final": o.usage_final, "unverified": o.usage_unverified,
            "cache": o.messages_evidence, "details": o.responses_evidence}


async def contract(tools, chunks, ending):
    records = []
    source = Chunks(chunks, ending, (False, None))
    out = b""
    result = {"rejected": False}
    try:
        stream = await contracts.contract_stream(
            source, {"model": "m", "tools": [1] if tools else []}, "enforce",
            record=lambda code, model, what: records.append([what, source.read]))
        result["held"] = source.read
        async for chunk in stream:
            out += chunk
    except contracts.UpstreamContractViolation as exc:
        result = {"rejected": True, "usage": exc.usage, "read": source.read, "message": exc.detail, "code": exc.code}
    except UnusableReply:
        result["cut"] = True
    except Exception as exc:  # noqa: BLE001
        return {"raised": type(exc).__name__}
    return {**result, "records": records, "sent": len(out)}


def frames(chunks):
    events, out, ends, seen = SseEvents(), [], [], 0
    for chunk in chunks:
        seen += len(chunk)
        for frame in events.feed(chunk):
            out.append([len(frame.raw), None if frame.data is None else frame.data.hex(), frame.done])
            ends.append(seen)
    tail = events.finish()
    return {"frames": out, "ends": ends, "tail": None if tail is None else tail.raw.hex()}


def cuts(raw, rng):
    size = len(raw)
    every = range(1, size) if EVERY_CUT else ()
    yield "whole", [raw]
    yield "bytes", [raw[i:i + 1] for i in range(size)]
    for i in every:
        yield i, [raw[:i], raw[i:]]
    for _ in range(20 if size > 2 else 0):
        at = [0, *sorted(rng.sample(range(1, size), min(size - 1, rng.randint(1, 6)))), size]
        yield at, [raw[a:b] for a, b in zip(at, at[1:])]


async def at_every_cut(raw, rng, run):
    """Distinct results, and which one each way to cut the stream gave."""
    results, names, used = [], {}, []
    for how, chunks in cuts(raw, rng):
        result = await run(chunks)
        text = json.dumps(result, sort_keys=True)
        if text not in names:
            names[text] = len(results)
            results.append(result)
        used.append([how, names[text]])
    return {"results": results, "cuts": used}


# ---- Generating streams ----

ODD = [None, -1, True, False, 1.0, 2.5, -3.5, "5", [], {}, 2**64, 2**70, 1e300, -0.0]


def number(rng, usual):
    return rng.choice(ODD) if rng.random() < 0.025 else usual


def members(rng, pairs):
    """An object without some members, now and then in another order or with one more."""
    pairs = [(k, v) for k, v in pairs if rng.random() > 0.04]
    if rng.random() < 0.1:
        rng.shuffle(pairs)
    if rng.random() < 0.05:
        pairs.append((rng.choice(["x", "", "service_tier"]), rng.choice([None, "std", {"a": [1, {}]}])))
    return dict(pairs)


def chat_usage(rng):
    p, c = rng.choice([0, 3, 9, 1200]), rng.choice([0, 1, 5, 800])
    total = p + c + (rng.random() < 0.05)
    pairs = [("prompt_tokens", number(rng, p)), ("completion_tokens", number(rng, c)), ("total_tokens", number(rng, total))]
    if rng.random() < 0.4:
        pairs.append(("prompt_tokens_details", members(rng, [("cached_tokens", number(rng, p // 2))])))
        pairs.append(("completion_tokens_details", members(rng, [("reasoning_tokens", number(rng, c // 2))])))
    return members(rng, pairs)


def message_input(rng):
    write = rng.choice([0, 0, 7, 30])
    pairs = [("input_tokens", number(rng, rng.choice([0, 4, 25]))), ("output_tokens", number(rng, 1))]
    if rng.random() < 0.7:
        pairs += [("cache_creation_input_tokens", number(rng, write)), ("cache_read_input_tokens", number(rng, rng.choice([0, 11])))]
    if rng.random() < 0.5:
        hour = rng.randint(0, write)
        mix = members(rng, [("ephemeral_5m_input_tokens", number(rng, write - hour)), ("ephemeral_1h_input_tokens", number(rng, hour))])
        pairs.append(("cache_creation", number(rng, mix)))
    return members(rng, pairs)


def message_output(rng, first):
    pairs = [("output_tokens", number(rng, rng.choice([0, 2, 60])))]
    for key in ("input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "cache_creation"):
        if rng.random() < 0.35 and key in first:
            same = first[key]
            if rng.random() < 0.4 and type(same) is int:
                same = rng.choice([same + 1, float(same)])
            pairs.append((key, same))
    if rng.random() < 0.3:
        pairs.append(("output_tokens_details", members(rng, [("thinking_tokens", number(rng, 3)), ("reasoning_tokens", number(rng, 2))])))
    return members(rng, pairs)


def responses_usage(rng):
    p, c = rng.choice([0, 3, 900]), rng.choice([0, 5, 70])
    pairs = [("input_tokens", number(rng, p)), ("output_tokens", number(rng, c)), ("total_tokens", number(rng, p + c + (rng.random() < 0.05)))]
    if rng.random() < 0.6:
        pairs.append(("input_tokens_details", number(rng, members(rng, [("cached_tokens", number(rng, rng.choice([0, p, p + 1])))]))))
        pairs.append(("output_tokens_details", number(rng, members(rng, [("reasoning_tokens", number(rng, rng.choice([0, c, c + 1])))]))))
    return members(rng, pairs)


WORDS = ["Hi", " there", "\n", "caf\u00e9 ", "\u4f60\u597d", "\U0001f600", 'say "usage": 1', "[DONE]", "\\u0041", "x" * 40, "x" * 600, ""]


def chat_stream(rng, kind):
    def chunk(delta, **more):
        return members(rng, [("id", "c1"), ("object", "chat.completion.chunk"),
                             ("choices", [{"index": 0, "delta": delta, "finish_reason": more.pop("finish", None)}]), *more.items()])

    null = {"usage": None} if rng.random() < 0.5 else {}
    events = [chunk({"role": "assistant", "content": ""}, **null)]
    for _ in range(rng.choice([0, 1, 1, 2, 3])):
        what = rng.random()
        if what < 0.55:
            events.append(chunk({"content": rng.choice(WORDS)}, **null))
        elif what < 0.65:
            events.append(chunk({rng.choice(["reasoning_content", "reasoning", "refusal"]): rng.choice(WORDS)}, **null))
        else:
            args = rng.choice([[{"index": 0, "function": {"name": "f", "arguments": "{}"}}]] * 3 + [[], None])
            events.append(chunk({rng.choice(["tool_calls", "tool_calls", "function_call"]): args}, **null))
    if rng.random() < 0.15:
        events = events[:1] * rng.randint(14, 18)
    events.append(chunk({}, finish=rng.choice(["stop", "stop", "tool_calls"]), **null))
    report = {"id": "c1", "choices": [] if rng.random() > 0.05 else [{"index": 0, "delta": {}}], "usage": chat_usage(rng)}
    where = {"missing": [], "repeated": [report, {**report, "usage": chat_usage(rng)}]}.get(kind, [report])
    if kind == "early":
        events[rng.randint(0, len(events)):0] = where
    else:
        events += where
    return [json_event(rng, e) for e in events] + [b"data: [DONE]"]


def messages_stream(rng, kind):
    first = message_input(rng)
    events = [{"type": "message_start", "message": members(rng, [("id", "m1"), ("role", "assistant"), ("usage", number(rng, first))])},
              {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}]
    if rng.random() < 0.3:
        events.append({"type": "ping"})
    for _ in range(rng.choice([0, 1, 2])):
        events.append({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": rng.choice(WORDS)}})
    events.append({"type": "content_block_stop", "index": 0})
    reports = {"missing": 0, "repeated": 2}.get(kind, 1)
    for _ in range(reports):
        delta = {"stop_reason": rng.choice(["end_turn"] * 8 + [None, "", " \u2003", "\x1c"]), "stop_sequence": None}
        report = members(rng, [("type", "message_delta"), ("delta", delta), ("usage", number(rng, message_output(rng, first)))])
        events.insert(rng.randint(1, len(events)) if kind == "early" else len(events), report)
    if kind == "repeated" and rng.random() < 0.5:
        events.append(events[0])
    if rng.random() < 0.05:
        events.append({"type": "content_block_delta", "usage": rng.choice([None, first])})
    events.append({"type": "message_stop"})
    return [json_event(rng, e, name=True) for e in events]


def responses_stream(rng, kind):
    def snapshot(status):
        error = {"code": "server_error", "message": "x"} if status == "failed" else None
        details = {"reason": "max_output_tokens"} if status == "incomplete" else None
        return members(rng, [("id", "r1"), ("status", status), ("error", number(rng, error)), ("incomplete_details", details),
                             ("output", [{"type": "message", "content": [{"type": "output_text", "text": rng.choice(WORDS)}]}]),
                             ("usage", number(rng, responses_usage(rng)))])

    opening = {"id": "r1", "status": "in_progress", "error": None, "usage": None}
    if kind == "early":
        opening["usage"] = responses_usage(rng)
    events = [{"type": rng.choice(["response.created", "response.in_progress"]), "response": opening}]
    for _ in range(rng.choice([1, 2, 3])):
        events.append({"type": "response.output_text.delta", "delta": rng.choice(WORDS)})
    status = rng.choice(["completed"] * 5 + ["failed", "incomplete"])
    last = {"type": f"response.{status if rng.random() > 0.05 else 'completed'}", "response": snapshot(status)}
    if rng.random() < 0.05:
        last["usage"] = responses_usage(rng)
    if kind != "missing":
        events.append(last)
    if kind == "repeated":
        events.append(rng.choice([last, events[1], {}]))
    out = [json_event(rng, e, name=True) for e in events]
    return out + ([b"data: [DONE]"] if rng.random() < 0.3 else [])


def json_event(rng, event, name=False):
    text = json.dumps(event, ensure_ascii=rng.random() < 0.6, separators=rng.choice([(",", ":"), (", ", ": ")]))
    if rng.random() < 0.02:
        text = text.replace("usage", "us\\u0061ge").replace('"error"', '"\\u0065rror"')
    if rng.random() < 0.02:  # A repeated member. The last one wins.
        text = text[:-1] + rng.choice([', "usage": null}', ', "choices": []}', ', "type": "x"}', ', "error": null}'])
    if rng.random() < 0.03 and " " in text:  # Several data lines.
        at = text.index(" ")
        text = text[:at] + "\ndata:" + text[at:]
    head = f"event: {event.get('type')}\n" if name else ""
    return f"{head}data: {text}".encode("utf-8", "surrogatepass")


KINDS = ["clean", "clean", "clean", "cut", "error", "missing", "repeated", "early", "bad_json", "empty", "tail", "mutated", "mutated"]


def stream(rng, path):
    kind = rng.choice(KINDS)
    events = {"chat": chat_stream, "messages": messages_stream, "responses": responses_stream}[path](rng, kind)
    if kind == "empty":
        events = rng.choice([[], [], [b""], [b": ping"]])
    if kind == "cut":
        events = events[:rng.randint(0, len(events))]
    if kind == "error":
        error = rng.choice([{"error": {"message": "x"}}, {"type": "error", "error": {"type": "overloaded_error"}}, {"type": "error"}, {"error": None}])
        events[rng.randint(0, len(events)):len(events) if rng.random() < 0.5 else 0] = [json_event(rng, error)]
    if kind == "bad_json":
        events.insert(rng.randint(0, len(events)), rng.choice([
            b"data: {", b'data: {"usage":', b"data: nul", b"data: null", b"data: 5", b'data: {"a":01}', b"data: {}", b'data: "\xff"',
            b"data:", b"data: [1,]", b'data: {"usage":NaN}', b'data: {"error":Infinity}', b'data: {"a":"\\ud800","usage":{"prompt_tokens":1}}',
            b"data: \xef\xbb\xbf{}", b'data: {"a":"\x01"}', b"data: {'usage':1}", b'data: {"usage":{"n":' + b"1" * 4301 + b"}}"]))
    if rng.random() < 0.1:
        events.insert(rng.randint(0, len(events)), rng.choice([b": keep-alive", b"id: 7\nretry: 5", b"\n", b"event: x"]))
    end = rng.choice([b"\n\n"] * 6 + [b"\r\n\r\n", b"\n\r\n", b"\r\n\n", b"\n\n\n"])
    raw = b"".join(e.replace(b"\n", b"\r\n") + end if end == b"\r\n\r\n" else e + end for e in events)
    if kind == "tail" or rng.random() < 0.03:
        raw = raw[:-rng.randint(1, 4)]
    if kind == "mutated" and raw:
        raw = bytearray(raw)
        for _ in range(rng.randint(1, 3)):
            at = rng.randrange(len(raw))
            what = rng.random()
            if what < 0.4:
                raw[at] = rng.choice(b'\n\r"{}[]:,\\ 0159ue\xff\x00')
            elif what < 0.7:
                del raw[at:at + rng.randint(1, 9)]
            else:
                raw[at:at] = raw[at:at + rng.randint(1, 60)]
        raw = bytes(raw)
    ending = "broken" if kind == "cut" else rng.choice(["clean"] * 6 + ["broken", "failed", "cancelled"])
    return raw, ending


async def stream_case(rng, path, family, raw, ending, name="generated"):
    evidence = (rng.random() < 0.7, rng.choice([None, {"prompt_tokens": 2, "completion_tokens": 3, "total_tokens": 5}]))
    case = {"kind": "stream", "name": name, "op": path, "family": family, "raw": raw.hex(), "ending": ending, "evidence": evidence}
    case["observed"] = await at_every_cut(raw, rng, lambda c: observe(path, family, c, ending, evidence))

    async def framed(chunks):
        found = frames(chunks)
        del found["ends"]
        return found
    case["framed"] = await at_every_cut(raw, rng, framed)
    case["ends"] = frames([raw[i:i + 1] for i in range(len(raw))])["ends"]
    if path == "chat":
        case["tools"] = rng.random() < 0.3
        case["contract"] = await at_every_cut(raw, rng, lambda c: contract(case["tools"], c, ending))
    return case


# ---- AWS ----

def aws_header(rng, name, value):
    name = name.encode()
    head = bytes([len(name)]) + name
    if isinstance(value, str):
        value = value.encode()
        return head + b"\x07" + struct.pack("!H", len(value)) + value
    return head + value


def aws_message(rng, headers, payload):
    block = b"".join(aws_header(rng, k, v) for k, v in headers)
    head = struct.pack("!II", 16 + len(block) + len(payload), len(block))
    head += struct.pack("!I", crc32(head))
    body = head + block + payload
    return body + struct.pack("!I", crc32(body))


def aws_stream(rng):
    out = []
    for _ in range(rng.choice([0, 1, 2, 3])):
        payload = json.dumps({"delta": {"text": rng.choice(WORDS)}}).encode()
        headers = [(":message-type", "event"), (":event-type", rng.choice(["chunk", "contentBlockDelta", "metadata"])), (":content-type", "application/json")]
        extra = [("b", bytes([rng.choice([0, 1])])), ("n", b"\x02\x07"), ("s", b"\x03\x00\x07"), ("i", b"\x04" + b"\x01" * 4), ("l", b"\x05" + b"\x01" * 8),
                 ("y", b"\x06\x00\x02hi"), ("t", b"\x08" + b"\x01" * 8), ("u", b"\x09" + b"\x01" * 16), (":message-type", "event")]
        headers += rng.sample(extra, rng.choice([0, 0, 1, 3]))
        if rng.random() < 0.1:
            headers = headers[1:] if rng.random() < 0.5 else [(":message-type", "other"), *headers[1:]]
        out.append(aws_message(rng, headers, payload))
    what = rng.random()
    if what < 0.25:
        name = rng.choice(["throttlingException", "modelStreamErrorException", "internalServerException", "validationException",
                           "modelTimeoutException", "serviceUnavailableException", "newException", ""])
        out.insert(rng.randint(0, len(out)), aws_message(rng, [(":message-type", "exception"), (":exception-type", name)], b'{"message":"slow \xff"}'))
    elif what < 0.35:
        out.insert(rng.randint(0, len(out)), aws_message(rng, [(":message-type", "error"), (":error-code", "X"), (":error-message", "bad")], b""))
    raw = bytearray(b"".join(out))
    if raw and rng.random() < 0.25:
        raw[rng.randrange(len(raw))] ^= rng.choice([1, 128, 255])
    if raw and rng.random() < 0.15:
        del raw[rng.randrange(len(raw)):]
    return bytes(raw)


async def aws(chunks):
    decoder, events = EventStreamDecoder(), []
    try:
        for chunk in chunks:
            events += [[e.type, e.payload.hex()] for e in decoder.feed(chunk)]
        decoder.finish()
    except GatewayError as exc:
        return {"events": events, "status": exc.status_code, "detail": exc.detail}
    except Exception as exc:  # noqa: BLE001 - struct.error, KeyError or UnicodeDecodeError on malformed messages
        return {"events": events, "raised": type(exc).__name__}
    return {"events": events}


# ---- Multipart ----

def multipart_case(rng):
    boundary = rng.choice(["B", "----WebKitFormBoundaryAbC123", "a b", "x" * 70, "x" * 256, "x" * 257] if rng.random() < 0.3 else ["B"])
    quoted = f'"{boundary}"' if " " in boundary or rng.random() < 0.3 else boundary
    header = rng.choice([f"multipart/form-data; boundary={quoted}"] * 20 + [
        f"Multipart/Form-Data ;charset=utf-8; Boundary = {quoted}", f"multipart/form-data; boundary={quoted}; charset=latin-1",
        f"multipart/form-data; boundary={quoted}; charset=us-ascii", "multipart/form-data", "application/json", f"multipart/form-data; boundary*={quoted}"])
    end, parts = rng.choice(["\r\n"] * 30 + ["\n"]), []
    for _ in range(rng.choice([0, 1, 2, 3, 4])):
        name = rng.choice(["model", "file", "n\u00e9", 'q\\"x', "a;b", "a\\\\b", ""])
        disposition = rng.choice(["form-data", "form-data", "attachment"]) + rng.choice(["; ", ";", " ;  "]) + rng.choice([f'name="{name}"', f"name={name}", f'NAME = "{name}"'])
        if rng.random() < 0.5:
            disposition += "; filename=" + rng.choice(['"a.wav"', "a.wav", '""', '"C:\\dir\\a.wav"', '"\\\\srv\\a.wav"', '"x;y=\\"z.wav"', '"caf\u00e9.wav"', '"a', "a=b", '"a";"'])
        if rng.random() < 0.05:
            disposition = rng.choice(["form-data", "", "form-data; name*=x", "form-data; name=a; name=b", ";;name=x"])
        lines = [rng.choice(["Content-Disposition", "content-disposition"]) + ":" + rng.choice([" ", "", "   "]) + disposition]
        if rng.random() < 0.6:
            lines.append("Content-Type: " + rng.choice(["audio/wav", "image/png; a=b", "", " x "]))
        if rng.random() < 0.05:
            lines += rng.choice([["X-A: 1"] * 7, ["X-A: " + "v" * 4300], ["Bad Name: 1"], [": 1"], ["Content-Type: two"], ["X" * 4300 + ": 1"], ["X: " + "v" * 4221]])
        rng.shuffle(lines)
        data = rng.choice(["whisper-1", "", "\r\n", "a\r\n--" + boundary[:-1], "\r\n--" + boundary + "x", "\r\n--" + boundary + "\r", "caf\u00e9", "\r" * 5, "--" + boundary, "\r\n--" + boundary + "-"])
        parts.append(f"--{boundary}{end}" + "".join(line + end for line in lines) + end + data + end)
    text = rng.choice([""] * 12 + ["\r\n", "\n\n", "junk\r\n", "\r\njunk "]) + "".join(parts) + f"--{boundary}--" + rng.choice(["", "\r\n", "\r\nepilogue"])
    raw = bytearray(text.encode(rng.choice(["utf-8", "utf-8", "latin-1"])))
    if rng.random() < 0.3 and raw:
        at = rng.randrange(len(raw))
        rng.choice([lambda: raw.__setitem__(at, rng.choice(b"\r\n-:;\" x\xff")), lambda: raw.__delitem__(slice(at, None)), lambda: raw.__delitem__(slice(at, at + 3))])()
    if rng.random() < 0.01:
        raw = raw.replace(b"whisper-1", b"w" * (1024 * 1024 + rng.choice([0, 1])))
    return header, bytes(raw), rng.choice([0, 1, 4, 4, 4]), rng.choice([0, 1, 4, 4, 4])


async def multipart(header, raw, files, fields, size):
    class Request:
        headers = {"content-type": header, "Content-Type": header}

        async def stream(self):
            for at in range(0, len(raw), size):
                yield raw[at:at + size]
    try:
        form = await uploads.parse(Request(), limit=1 << 30, max_files=files, max_fields=fields)
    except HTTPException as exc:
        return {"status": exc.status_code, "detail": exc.detail}
    except Exception as exc:  # noqa: BLE001
        return {"raised": type(exc).__name__}
    out = {"fields": [], "files": []}
    for name, value in form.multi_items():
        if isinstance(value, str):
            out["fields"].append([name, value])
        else:
            out["files"].append([name, value.filename, value.content_type, (await value.read()).hex()])
    return out


# ---- Requests and buffered replies ----

def content(rng, depth=0):
    kinds = ["text", "input_text", "output_text", "image", "thinking", "refusal", None, "", 5]
    what = rng.random()
    if what < 0.3 or depth > 1:
        return rng.choice([*WORDS, None, 5])
    if what < 0.35:
        return rng.choice([None, {}, {"text": "x"}, True])
    out = []
    for _ in range(rng.randint(0, 3)):
        block = members(rng, [("type", rng.choice(kinds)), ("text", rng.choice([*WORDS, None, 5]))])
        if rng.random() < 0.3:
            block = members(rng, [("type", "tool_result"), ("content", content(rng, depth + 1))])
        out.append(rng.choice([block] * 9 + ["plain", "", None, 7]))
    return out


def request_case(rng):
    role = lambda: rng.choice(["user", "user", "assistant", "system", "developer", "tool", None, 5])  # noqa: E731
    turns = [rng.choice([members(rng, [("role", role()), ("content", content(rng))])] * 9 + [None, "x"]) for _ in range(rng.randint(0, 4))]
    body = members(rng, [("model", "m"), ("system", content(rng)), ("messages", number(rng, turns))])
    items = []
    for _ in range(rng.randint(0, 4)):
        items.append(rng.choice([
            members(rng, [("role", role()), ("content", content(rng))]), members(rng, [("type", "message"), ("role", role()), ("content", content(rng))]),
            members(rng, [("type", "function_call"), ("call_id", rng.choice(["c1", "", 5])), ("name", "f"), ("arguments", rng.choice(["{}", None]))]),
            members(rng, [("type", "function_call_output"), ("call_id", "c1"), ("output", content(rng))]),
            members(rng, [("type", rng.choice(["reasoning", "", None, 0, []])), ("role", "user"), ("content", content(rng))]), "x", None]))
    ask = members(rng, [("model", "m"), ("instructions", content(rng)), ("input", rng.choice([items, items, items, "hello", "", None, 5]))])
    return {
        "kind": "views", "anthropic": body, "responses": ask, "anthropic_view": harness_wire.anthropic_view(body)[2],
        "responses_view": harness_wire.responses_view(ask)[2], "slots": harness_wire.responses_slots(ask)[2],
        "replay": harness_wire.responses_slots(ask, replay=True)[2],
    }


async def reply_case(rng):
    op = rng.choice(["chat", "messages", "responses", "responses", "compact", "count_tokens"])
    family = rng.choice(FAMILIES.get(op, ["openai"]))
    report = {"chat": chat_usage, "messages": lambda r: {**message_input(r), **message_output(r, {})}}.get(op, responses_usage)(rng)
    status = rng.choice(["completed", "completed", "failed", "incomplete", "queued", 5, None])
    pairs = [("id", "x"), ("usage", number(rng, report))]
    if op in ("responses", "compact"):
        pairs += [("status", status), ("error", number(rng, {"message": "x"} if status == "failed" else None)), ("incomplete_details", number(rng, None))]
        if op == "compact" and rng.random() < 0.7:
            pairs = pairs[:2]
        if rng.random() < 0.05:
            pairs.append(rng.choice([("type", "response.completed"), ("type", "x"), ("response", {"usage": report})]))
    if op == "chat":
        message = members(rng, [("content", "x"), ("tool_calls", rng.choice([None, [], [{"id": "1"}]])), ("function_call", rng.choice([None, None, {}, {"name": "f"}]))])
        pairs.append(("choices", rng.choice([[{"message": message}], [None, {"message": message}], [], None, [{"message": None}]])))
    body, seen = members(rng, pairs), []

    async def admit(_):
        async def finish(outcome):
            seen.append(outcome)
        return finish

    async def send():
        return GatewayCompletion(body, "m", 0, 0) if op == "chat" else PassthroughResult(200, {}, json_body=body)
    case = {"kind": "reply", "op": op, "family": family, "body": body}
    try:
        await execution.execute(call(op, family), admit, send)
        case["outcome"] = outcome(seen[0])
    except (OverflowError, ValueError) as exc:
        case["outcome"] = {"raised": type(exc).__name__}
    if op == "chat":
        found = response_contract.completion_violation({}, body)
        case["violation"] = found is not None
        case["with_tools"] = response_contract.completion_violation({"tools": [1]}, body) is not None
    return case


def gemini_case(rng):
    p, o, t, tools = (rng.choice([0, 0, 3, 9]) for _ in range(4))
    details = lambda: rng.choice([None, [], [{"modality": "AUDIO", "tokenCount": number(rng, 4)}, {"modality": "TEXT", "tokenCount": 5}, None]])  # noqa: E731
    pairs = [("promptTokenCount", number(rng, p)), ("candidatesTokenCount", number(rng, o)), ("totalTokenCount", number(rng, rng.choice([p + o, p + o + t, p + o + tools, p + o + t + tools])))]
    pairs += rng.sample([("thoughtsTokenCount", number(rng, t)), ("toolUsePromptTokenCount", number(rng, tools)), ("cachedContentTokenCount", number(rng, rng.choice([0, p, p + 1]))),
                         ("cacheTokensDetails", details()), ("promptTokensDetails", details()), ("candidatesTokensDetails", details())], rng.randint(0, 6))
    grounding = rng.choice([None, {}, {"webSearchQueries": ["q"]}, {"webSearchQueries": []}, {"groundingChunks": [{"maps": {}}]}, {"groundingChunks": [{"web": {}}, None]}])
    body = members(rng, [("usageMetadata", number(rng, members(rng, pairs))), ("candidates", rng.choice([None, [], [{"groundingMetadata": grounding}, None]]))])
    return {"kind": "gemini", "body": body, "usage": usage.gemini_usage(body), "valid": usage.valid_gemini_text_usage(body.get("usageMetadata"))}


def usage_case(rng):
    kind = rng.choice(["response.completed", "response.failed", "response.incomplete", "x"])
    body = members(rng, [("status", rng.choice(["completed", "failed", "incomplete", 5])), ("error", rng.choice([None, {"a": 1}, "x"])), ("incomplete_details", rng.choice([None, {}])), ("usage", responses_usage(rng))])
    event = {"type": kind, "response": body}
    report = {**message_input(rng), **message_output(rng, {})}
    return {"kind": "usage", "body": body, "event": event, "event_type": kind, "verified": harness_wire.verified_response_usage(body, kind),
            "responses": responses.responses_usage(event), "raw": report, "anthropic": usage.anthropic_usage({"usage": report})}


# ---- Recorded streams ----

def corpus_streams(root):
    """Every 2xx event stream a provider sent, with the client route and the recorded outcome."""
    root = Path(root)

    def raw(chunk):
        import base64
        if isinstance(chunk, str):
            return chunk.encode()
        return base64.b64decode(chunk["base64"]) if "base64" in chunk else (root / chunk["file"]).read_bytes()

    for path in sorted(root.rglob("*.json")):
        try:
            case = json.loads(path.read_text())
        except (FileNotFoundError, ValueError):  # Someone is recording. Better point this at a copy.
            print("skipped", path, file=sys.stderr)
            continue
        if not isinstance(case, dict) or "request" not in case:
            continue
        for number_, send in enumerate(case.get("provider") or []):
            reply = send.get("reply") or {}
            kind = next((v for k, v in reply.get("headers") or [] if k.lower() == "content-type"), "")
            if "event" in kind and 200 <= reply.get("status", 0) < 300:
                name = f"{path.relative_to(root)}#{number_}"
                yield name, kind, b"".join(raw(c) for c in reply["chunks"]), reply.get("end", "clean"), case


def unique_streams(root):
    """Many cases differ only in their request. Keep one of each stream with all its outcomes."""
    found = {}
    for name, kind, raw, end, case in corpus_streams(root):
        family, op = name.split("/")[:2]
        # Other formats are translated before the observer. Reading them as Chat still tests framing.
        op = "aws" if "amazon" in kind else op if op in FAMILIES else "chat"
        _, outcomes = found.setdefault((op, family, raw, end), (name, []))
        # A second send belongs to another attempt than the outcome at the top.
        # Without a 200 an earlier stage refused the stream, and the observer never ran. If only the
        # gateway's side was cut, a stage refused an event, and the observer never saw the rest.
        refused = end == "clean" and case["response"].get("end") == "cut"
        if not refused and (outcome := case.get("outcome")) and outcome["status"] == 200 and len(case["provider"]) == 1 and case["request"]["path"] in PATHS[op if op in PATHS else "chat"]:
            short = {"state": outcome["state"], "proof": outcome["proof"]}
            if short not in outcomes:
                outcomes.append(short)
    return found.items()


async def main():
    global EVERY_CUT
    out, seed, streams, others = sys.argv[1], *map(int, sys.argv[2:5])
    corpus = sys.argv[5] if len(sys.argv) > 5 else ""
    rng = random.Random(seed)
    with open(out, "w") as file:
        def write(case):
            file.write(json.dumps(case) + "\n")

        if corpus:
            shard, shards = map(int, os.environ.get("GW_WIRE_SHARD", "0/20").split("/"))
            for i, ((op, family, raw, end), (name, outcomes)) in enumerate(unique_streams(corpus)):
                EVERY_CUT = i % shards == shard
                if op == "aws":
                    write({"kind": "aws", "name": name, "raw": raw.hex(), **await at_every_cut(raw, rng, aws)})
                    continue
                found = await stream_case(rng, op, family, raw, "clean" if end == "clean" else "broken", name)
                write({**found, "recorded": outcomes})
            EVERY_CUT = True
        for _ in range(streams):
            path = rng.choice(["chat", "messages", "responses"])
            write(await stream_case(rng, path, rng.choice(FAMILIES[path]), *stream(rng, path)))
        for _ in range(streams // 3):
            raw = aws_stream(rng)
            write({"kind": "aws", "name": "generated", "raw": raw.hex(), **await at_every_cut(raw, rng, aws)})
        for _ in range(others):
            header, raw, files, fields = multipart_case(rng)
            results = [await multipart(header, raw, files, fields, size) for size in ((1 << 30, 7, 1) if len(raw) < 9999 else (1 << 30, 65536))]
            write({"kind": "multipart", "header": header.encode("latin-1").hex(), "raw": raw.hex(), "files": files, "fields": fields, "results": results})
            write(request_case(rng))
            write(await reply_case(rng))
            write(gemini_case(rng))
            write(usage_case(rng))


asyncio.run(main())
