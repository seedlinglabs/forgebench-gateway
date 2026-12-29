"""Synthetic provider replies, one class per wire format.

``buffered`` returns a complete 2xx body. ``stream`` returns the chunks of one
event stream, one event per chunk, and takes the name of an ending.
"""

import json
import struct
import zlib

SSE = [("content-type", "text/event-stream")]
JSON = [("content-type", "application/json")]
ENDINGS = (
    "clean", "cut", "idle", "error", "no-usage", "repeated-usage", "early-usage", "bad-json", "empty",
)
EXTRA_ENDINGS = ("no-terminal", "after-terminal", "tool")
PARTS = ("Hello", " wörld", " \U0001f30d\n\"quoted\" \\ done")
TEXT = "".join(PARTS)
ARGUMENTS = ('{"city":', '"Zürich"', "}")
TOOL = "get_weather"


def dumps(value):
    return json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode()


def sse(value, name=None):
    head = f"event: {name}\n".encode() if name else b""
    return head + b"data: " + (value if isinstance(value, bytes) else dumps(value)) + b"\n\n"


class Format:
    headers = SSE
    bad = sse(b'{"broken":')

    @classmethod
    def stream(cls, model, ending="clean"):
        """Return (chunks, end) for a named ending."""
        opening, usage, closing = cls.parts(model, tool=ending == "tool", counted=ending != "no-usage")
        if ending in ("clean", "tool", "no-usage"):
            return [*opening, *usage, *closing], "clean"
        if ending in ("cut", "idle"):
            return opening[:3], ending
        if ending == "error":
            return [*opening[:3], *cls.error()], "clean"
        if ending == "repeated-usage":
            return [*opening, *usage, *usage, *closing], "clean"
        if ending == "early-usage":
            return [*opening[:2], *cls.early(model, usage), *opening[2:], *cls.uncounted(model), *closing], "clean"
        if ending == "bad-json":
            return [*opening[:2], cls.bad, *opening[2:], *usage, *closing], "clean"
        if ending == "empty":
            return [], "clean"
        if ending == "no-terminal":
            return [*opening, *usage], "clean"
        if ending == "after-terminal":
            return [*opening, *usage, *closing, opening[1]], "clean"
        raise ValueError(ending)

    @classmethod
    def early(cls, model, usage):
        return usage

    @classmethod
    def uncounted(cls, model):
        """The events that end the reply when its usage was sent earlier."""
        return []


class OpenAIChat(Format):
    USAGE = {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18,
             "prompt_tokens_details": {"cached_tokens": 2}, "completion_tokens_details": {"reasoning_tokens": 3}}

    @classmethod
    def buffered(cls, model, *, tool=False, usage=USAGE, finish=None, **message):
        reply = {"role": "assistant", "content": TEXT}
        if tool:
            reply = {"role": "assistant", "content": None, "tool_calls": [
                {"id": "call_up1", "type": "function", "function": {"name": TOOL, "arguments": "".join(ARGUMENTS)}}]}
        body = {"id": "chatcmpl-up1", "object": "chat.completion", "created": 1700000000, "model": model, "choices": [
            {"index": 0, "message": {**reply, **message}, "finish_reason": finish or ("tool_calls" if tool else "stop")}]}
        if usage is not None:
            body["usage"] = usage
        return body

    @classmethod
    def chunk(cls, model, delta=None, finish=None, **extra):
        choices = [] if delta is None else [{"index": 0, "delta": delta, "finish_reason": finish}]
        return sse({"id": "chatcmpl-up1", "object": "chat.completion.chunk", "created": 1700000000, "model": model,
                    "choices": choices, **extra})

    @classmethod
    def parts(cls, model, *, tool, counted):
        out = [cls.chunk(model, {"role": "assistant", "content": None if tool else ""})]
        if tool:
            out.append(cls.chunk(model, {"tool_calls": [
                {"index": 0, "id": "call_up1", "type": "function", "function": {"name": TOOL, "arguments": ""}}]}))
            out += [cls.chunk(model, {"tool_calls": [{"index": 0, "function": {"arguments": a}}]}) for a in ARGUMENTS]
        else:
            out += [cls.chunk(model, {"content": part}) for part in PARTS]
        out.append(cls.chunk(model, {}, "tool_calls" if tool else "stop"))
        return out, [cls.chunk(model, usage=cls.USAGE)] if counted else [], [b"data: [DONE]\n\n"]

    @classmethod
    def error(cls):
        return [sse({"error": {"message": "The server had an error", "type": "server_error", "code": None}})]


class Anthropic(Format):
    USAGE = {"input_tokens": 11, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 2, "output_tokens": 7}
    bad = sse(b'{"type":"content_block_delta",', "content_block_delta")

    @classmethod
    def buffered(cls, model, *, tool=False, usage=USAGE, stop=None, content=None):
        blocks = [{"type": "text", "text": TEXT}]
        if tool:
            blocks.append({"type": "tool_use", "id": "toolu_up1", "name": TOOL, "input": {"city": "Zürich"}})
        body = {"id": "msg_up1", "type": "message", "role": "assistant", "model": model, "content": content or blocks,
                "stop_reason": stop or ("tool_use" if tool else "end_turn"), "stop_sequence": None}
        if usage is not None:
            body["usage"] = usage
        return body

    @staticmethod
    def event(kind, **fields):
        return sse({"type": kind, **fields}, kind)

    @classmethod
    def delta(cls, reason, usage):
        extra = {} if usage is None else {"usage": usage}
        return cls.event("message_delta", delta={"stop_reason": reason, "stop_sequence": None}, **extra)

    @classmethod
    def parts(cls, model, *, tool, counted):
        message = {"id": "msg_up1", "type": "message", "role": "assistant", "model": model, "content": [],
                   "stop_reason": None, "stop_sequence": None}
        if counted:
            message["usage"] = {**cls.USAGE, "output_tokens": 1}
        out = [cls.event("message_start", message=message),
               cls.event("content_block_start", index=0, content_block={"type": "text", "text": ""}),
               cls.event("ping")]
        out += [cls.event("content_block_delta", index=0, delta={"type": "text_delta", "text": p}) for p in PARTS]
        out.append(cls.event("content_block_stop", index=0))
        if tool:
            out.append(cls.event("content_block_start", index=1, content_block={
                "type": "tool_use", "id": "toolu_up1", "name": TOOL, "input": {}}))
            out += [cls.event("content_block_delta", index=1, delta={"type": "input_json_delta", "partial_json": a})
                    for a in ARGUMENTS]
            out.append(cls.event("content_block_stop", index=1))
        final = cls.delta("tool_use" if tool else "end_turn", {"output_tokens": 7} if counted else None)
        return out, [final], [cls.event("message_stop")]

    @classmethod
    def early(cls, model, usage):
        return [cls.event("message_delta", delta={}, usage={"output_tokens": 7})]

    @classmethod
    def uncounted(cls, model):
        return [cls.delta("end_turn", None)]

    @classmethod
    def error(cls):
        return [cls.event("error", error={"type": "overloaded_error", "message": "Overloaded"})]


class Gemini(Format):
    USAGE = {"promptTokenCount": 11, "candidatesTokenCount": 4, "thoughtsTokenCount": 3, "totalTokenCount": 18,
             "cachedContentTokenCount": 2}

    @classmethod
    def body(cls, model, parts, finish=None, usage=None, **extra):
        candidate = {"content": {"role": "model", "parts": parts}, "index": 0}
        if finish:
            candidate["finishReason"] = finish
        body = {"candidates": [candidate], "modelVersion": model, "responseId": "resp-up1", **extra}
        if usage is not None:
            body["usageMetadata"] = usage
        return body

    @classmethod
    def buffered(cls, model, *, tool=False, usage=USAGE, finish="STOP", parts=None):
        call = {"functionCall": {"name": TOOL, "args": {"city": "Zürich"}}}
        return cls.body(model, parts or ([call] if tool else [{"text": TEXT}]), finish, usage)

    @classmethod
    def parts(cls, model, *, tool, counted):
        out = [sse(cls.body(model, [{"text": p}])) for p in PARTS]
        last = [{"functionCall": {"name": TOOL, "args": {"city": "Zürich"}}}] if tool else [{"text": ""}]
        return out, [sse(cls.body(model, last, "STOP", cls.USAGE if counted else None))], []

    @classmethod
    def early(cls, model, usage):
        return [sse(cls.body(model, [{"text": " "}], None, cls.USAGE))]

    @classmethod
    def uncounted(cls, model):
        return [sse(cls.body(model, [{"text": ""}], "STOP"))]

    @classmethod
    def error(cls):
        return [sse({"error": {"code": 503, "message": "The model is overloaded.", "status": "UNAVAILABLE"}})]


class Cohere(Format):
    USAGE = {"billed_units": {"input_tokens": 9, "output_tokens": 7}, "tokens": {"input_tokens": 11, "output_tokens": 7}}

    @classmethod
    def buffered(cls, model, *, usage=USAGE, finish="COMPLETE", tool=False):
        body = {"id": "co-up1", "finish_reason": finish,
                "message": {"role": "assistant", "content": [{"type": "text", "text": TEXT}]}}
        if usage is not None:
            body["usage"] = usage
        return body

    @classmethod
    def parts(cls, model, *, tool, counted):
        def event(kind, **fields):
            return sse({"type": kind, **fields}, kind)

        out = [event("message-start", id="co-up1", delta={"message": {
            "role": "assistant", "content": [], "tool_plan": "", "tool_calls": [], "citations": []}}),
            event("content-start", index=0, delta={"message": {"content": {"type": "text", "text": ""}}})]
        out += [event("content-delta", index=0, delta={"message": {"content": {"text": p}}}) for p in PARTS]
        out.append(event("content-end", index=0))
        end = {"finish_reason": "COMPLETE", **({"usage": cls.USAGE} if counted else {})}
        return out, [event("message-end", delta=end)], []

    @classmethod
    def error(cls):
        return [sse({"type": "message-end", "delta": {"error": "internal", "finish_reason": "ERROR"}}, "message-end")]


def aws_event(name, payload, kind="event"):
    """One frame of application/vnd.amazon.eventstream."""
    label = ":exception-type" if kind == "exception" else ":event-type"
    pairs = [(label, name), (":content-type", "application/json"), (":message-type", kind)]
    head = b"".join(bytes([len(n)]) + n.encode() + b"\x07" + struct.pack(">H", len(v)) + v.encode() for n, v in pairs)
    data = payload if isinstance(payload, bytes) else dumps(payload)
    start = struct.pack(">II", 16 + len(head) + len(data), len(head))
    frame = start + struct.pack(">I", zlib.crc32(start)) + head + data
    return frame + struct.pack(">I", zlib.crc32(frame))


class Bedrock(Format):
    headers = [("content-type", "application/vnd.amazon.eventstream")]
    USAGE = {"inputTokens": 9, "outputTokens": 7, "totalTokens": 18, "cacheReadInputTokens": 2, "cacheWriteInputTokens": 0}
    bad = aws_event("contentBlockDelta", b'{"contentBlockIndex":0,')

    @classmethod
    def buffered(cls, model, *, tool=False, usage=USAGE, stop=None):
        content = [{"text": TEXT}]
        if tool:
            content.append({"toolUse": {"toolUseId": "tooluse_up1", "name": TOOL, "input": {"city": "Zürich"}}})
        body = {"output": {"message": {"role": "assistant", "content": content}},
                "stopReason": stop or ("tool_use" if tool else "end_turn"), "metrics": {"latencyMs": 5}}
        if usage is not None:
            body["usage"] = usage
        return body

    @classmethod
    def parts(cls, model, *, tool, counted):
        out = [aws_event("messageStart", {"role": "assistant"})]
        out += [aws_event("contentBlockDelta", {"contentBlockIndex": 0, "delta": {"text": p}}) for p in PARTS]
        out.append(aws_event("contentBlockStop", {"contentBlockIndex": 0}))
        if tool:
            out.append(aws_event("contentBlockStart", {"contentBlockIndex": 1, "start": {
                "toolUse": {"toolUseId": "tooluse_up1", "name": TOOL}}}))
            out += [aws_event("contentBlockDelta", {"contentBlockIndex": 1, "delta": {"toolUse": {"input": a}}})
                    for a in ARGUMENTS]
            out.append(aws_event("contentBlockStop", {"contentBlockIndex": 1}))
        out.append(aws_event("messageStop", {"stopReason": "tool_use" if tool else "end_turn"}))
        usage = [aws_event("metadata", {"usage": cls.USAGE, "metrics": {"latencyMs": 5}})] if counted else []
        return out, usage, []

    @classmethod
    def error(cls):
        return [aws_event("throttlingException", {"message": "Too many tokens"}, "exception")]


class Responses(Format):
    USAGE = {"input_tokens": 11, "input_tokens_details": {"cached_tokens": 2}, "output_tokens": 7,
             "output_tokens_details": {"reasoning_tokens": 3}, "total_tokens": 18}
    bad = sse(b'{"type":"response.output_text.delta",', "response.output_text.delta")

    @classmethod
    def message(cls, text=TEXT):
        return {"type": "message", "id": "msg_up1", "status": "completed", "role": "assistant",
                "content": [{"type": "output_text", "text": text, "annotations": []}]}

    @classmethod
    def buffered(cls, model, *, tool=False, usage=USAGE, status="completed", **extra):
        output = [cls.message()]
        if tool:
            output = [{"type": "function_call", "id": "fc_up1", "call_id": "call_up1", "status": "completed",
                       "name": TOOL, "arguments": "".join(ARGUMENTS)}]
        return {"id": "resp_up1", "object": "response", "created_at": 1700000000, "status": status, "error": None,
                "incomplete_details": None, "model": model, "output": output, "store": False, "usage": usage, **extra}

    @classmethod
    def parts(cls, model, *, tool, counted):
        number = iter(range(100))

        def event(kind, **fields):
            return sse({"type": kind, "sequence_number": next(number), **fields}, kind)

        base = {**cls.buffered(model, usage=None, status="in_progress"), "output": []}
        out = [event("response.created", response=base), event("response.in_progress", response=base)]
        if tool:
            item = {"type": "function_call", "id": "fc_up1", "call_id": "call_up1", "name": TOOL}
            out.append(event("response.output_item.added", output_index=0,
                             item={**item, "status": "in_progress", "arguments": ""}))
            out += [event("response.function_call_arguments.delta", item_id="fc_up1", output_index=0, delta=a)
                    for a in ARGUMENTS]
            text = "".join(ARGUMENTS)
            out.append(event("response.function_call_arguments.done", item_id="fc_up1", output_index=0, arguments=text))
            out.append(event("response.output_item.done", output_index=0,
                             item={**item, "status": "completed", "arguments": text}))
        else:
            at = {"item_id": "msg_up1", "output_index": 0, "content_index": 0}
            empty = {"type": "output_text", "text": "", "annotations": []}
            out.append(event("response.output_item.added", output_index=0,
                             item={**cls.message(), "status": "in_progress", "content": []}))
            out.append(event("response.content_part.added", **at, part=empty))
            out += [event("response.output_text.delta", **at, delta=p) for p in PARTS]
            out.append(event("response.output_text.done", **at, text=TEXT))
            out.append(event("response.content_part.done", **at, part={**empty, "text": TEXT}))
            out.append(event("response.output_item.done", output_index=0, item=cls.message()))
        final = cls.buffered(model, tool=tool, usage=cls.USAGE if counted else None)
        return out, [event("response.completed", response=final)], []

    @classmethod
    def early(cls, model, usage):
        kind = "response.in_progress"
        return [sse({"type": kind, "sequence_number": 90, "response": cls.buffered(model, status="in_progress")}, kind)]

    @classmethod
    def uncounted(cls, model):
        kind = "response.completed"
        return [sse({"type": kind, "sequence_number": 91, "response": cls.buffered(model, usage=None)}, kind)]

    @classmethod
    def error(cls):
        return [sse({"type": "error", "sequence_number": 80, "code": "server_error", "message": "Try again",
                     "param": None}, "error")]


class Interactions(Format):
    bad = sse(b'{"event_type":"step.delta",', "step.delta")

    @classmethod
    def buffered(cls, model, *, tool=False):
        return {"id": "int-up1", "object": "interaction", "status": "completed", "model": model,
                "steps": [{"type": "model_output", "content": [{"type": "text", "text": TEXT}]}],
                "usage": {"total_input_tokens": 11, "total_output_tokens": 7, "total_tokens": 18}}

    @classmethod
    def parts(cls, model, *, tool, counted):
        def event(kind, **fields):
            return sse({"event_type": kind, **fields}, kind)

        out = [event("interaction.created", interaction={"id": "int-up1", "status": "in_progress", "model": model}),
               event("step.start", index=0, step={"type": "model_output"})]
        out += [event("step.delta", index=0, delta={"type": "text", "text": p}) for p in PARTS]
        out.append(event("step.stop", index=0))
        final = {"id": "int-up1", "status": "completed", "model": model}
        if counted:
            final["usage"] = {"total_input_tokens": 11, "total_output_tokens": 7, "total_tokens": 18}
        return out, [event("interaction.completed", interaction=final)], [b"event: done\ndata: [DONE]\n\n"]

    @classmethod
    def early(cls, model, usage):
        return []

    @classmethod
    def uncounted(cls, model):
        return cls.parts(model, tool=False, counted=False)[1]

    @classmethod
    def error(cls):
        return [sse({"event_type": "error", "error": {"message": "Overloaded", "code": "unavailable"}}, "error")]
