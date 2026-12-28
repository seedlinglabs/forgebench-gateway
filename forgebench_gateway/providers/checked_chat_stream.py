"""Stream a direct OpenAI, Azure OpenAI or customer Chat reply on an alias with a tool allowlist.

Text streams immediately. Reassemble calls and apply the buffered reply's
permission check before releasing any of them. Only emit recognized deltas.
check_reply holds a customer server's buffered reply to the same rules.
check_direct_reply checks a buffered reply from OpenAI or Azure OpenAI.
"""

import json
from collections.abc import AsyncIterator, Iterator
from dataclasses import dataclass, field
from io import StringIO
from typing import Any

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import OwnedStream, by_event
from ..gateway_core.tool_permissions import ToolPermissionError, check_response_tools
from . import reply_members
from .request_json import strict_json
from .streams import SseEvents, drain_usage_tail

# One reply's held calls, including their names and IDs.
_MAX_CALLS = 128
_MAX_HELD = 4 * 1024 * 1024  # UTF-8 bytes.
DIRECT_FAMILIES = ("openai", "azure")  # Their buffered replies reach the client as the provider wrote them.
CHAT_ENVELOPE = ("id", "object", "created", "model", "service_tier", "system_fingerprint", "obfuscation")
_ANNOTATIONS = ("content_filter_results", "content_filter_offsets")  # Azure only.
_INVALID = (AttributeError, KeyError, TypeError, ValueError, RecursionError, OverflowError)
_encode = json.JSONEncoder(separators=(",", ":"), ensure_ascii=False).encode


@dataclass(slots=True)
class _Call:
    id: str
    name: str
    arguments: StringIO = field(default_factory=StringIO)

    def as_dict(self) -> dict:
        function = {"name": self.name, "arguments": self.arguments.getvalue()}
        return {"id": self.id, "type": "function", "function": function}


def _require(valid: Any) -> None:
    if not valid:
        raise ValueError


def _only(value: dict, *known: str) -> None:
    """Refuse a populated field this module does not check, such as a new kind of call."""
    _require(not any(item for key, item in value.items() if key not in known))


def _check_finish(calls: list, reason: str, *, named: bool) -> None:
    if not calls or reason == "tool_calls":
        return
    # Some providers use "stop" for a forced function. Only accept a complete call.
    _require(named and reason == "stop" and len(calls) == 1)
    arguments = calls[0]["function"]["arguments"]
    _require(isinstance(strict_json(arguments.encode()), dict))


class _Reply:
    def __init__(self, offered: frozenset[str], *, azure: bool, named: bool) -> None:
        self.named = named
        self.offered = offered
        self.azure = azure
        self.filtered = False
        self.calls: list[_Call] = []
        self.held = 0
        self.finish: dict | None = None
        self.usage: dict | None = None
        self.done = False

    def feed(self, chunk: dict) -> dict | None:
        """Keep the calls and terminal fields. Return any part the client can have now."""
        _require(isinstance(chunk, dict) and "error" not in chunk and not self.done)
        envelope = {key: chunk[key] for key in CHAT_ENVELOPE if isinstance(chunk.get(key), (str, int))}
        if chunk.get("usage") is not None:
            _require(self.usage is None and isinstance(chunk["usage"], dict))
            self.usage = {**envelope, "choices": [], "usage": chunk["usage"]}
        if self.azure:
            for key in ("prompt_filter_results", "prompt_annotations"):
                if key in chunk:
                    _require(isinstance(chunk[key], list))
                    for prompt in chunk[key]:
                        self._annotated(prompt)
        if chunk["choices"] == []:
            return None
        (choice,) = chunk["choices"]
        annotated = self.azure and self._annotated(choice)
        delta = {} if annotated and choice.get("delta") is None else choice["delta"]
        finish = choice.get("finish_reason")
        _require(type(choice["index"]) is int and choice["index"] == 0)
        _only(choice, "index", "delta", "finish_reason", *(_ANNOTATIONS if annotated else ()))
        if annotated and finish is None and not any(delta.values()):
            return None  # Azure can filter asynchronously and annotate after the finish reason.
        _require(self.finish is None)
        _only(delta, "role", "content", "refusal", "tool_calls")
        _require(delta.get("role") in (None, "assistant"))
        text = {key: delta[key] for key in ("role", "content", "refusal") if key in delta}
        _require(all(value is None or isinstance(value, str) for value in text.values()))
        for part in delta.get("tool_calls") or ():
            self._hold(part)
        if finish is not None:
            _require(finish in ("stop", "tool_calls", "length", "content_filter"))
            self.finish = {**envelope, "choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}
        if not text:
            return None
        return {**envelope, "choices": [{"index": 0, "delta": text, "finish_reason": None}]}

    def _annotated(self, part: dict) -> bool:
        """Note Azure's filter results without releasing them, since they can quote a held call."""
        _require(isinstance(part, dict) and "error" not in part)
        results = part.get("content_filter_results", {})
        _require(isinstance(results, dict) and "error" not in results)
        _require(isinstance(part.get("content_filter_offsets", {}), dict))
        for result in results.values():
            _require(isinstance(result, dict) and "error" not in result)
            filtered = result.get("filtered", False)
            _require(isinstance(filtered, bool))
            self.filtered |= filtered
        return any(key in part for key in _ANNOTATIONS)

    def _hold(self, part: dict) -> None:
        position, function = part["index"], part.get("function") or {}
        _only(part, "index", "id", "type", "function")
        _only(function, "name", "arguments")
        _require(type(position) is int and 0 <= position <= len(self.calls) and position < _MAX_CALLS)
        arguments = function.get("arguments")
        if arguments is None:
            arguments = ""
        _require(isinstance(arguments, str))
        if position == len(self.calls):
            call_id, name = part["id"], function["name"]
            _require(part["type"] == "function" and isinstance(call_id, str) and isinstance(name, str))
            self.held += len(call_id.encode()) + len(name.encode())
            self.calls.append(_Call(call_id, name))
        else:
            # SDKs append a repeated name or ID, so "lookup" could become another function.
            _require(not part.get("id") and not function.get("name"))
            _require(part.get("type") in (None, "function"))
        self.held += len(arguments.encode())
        _require(self.held <= _MAX_HELD)
        self.calls[position].arguments.write(arguments)

    def end(self) -> Iterator[dict]:
        """The checked calls and terminal events. Call this only once the provider's stream is exhausted."""
        _require(self.done and self.finish)
        (choice,) = self.finish["choices"]
        # The client never sees the annotations, so it must learn about filtering from the finish reason.
        _require(not self.filtered or choice["finish_reason"] == "content_filter")
        calls = [call.as_dict() for call in self.calls]
        _check_finish(calls, choice["finish_reason"], named=self.named)
        message = {"role": "assistant", "tool_calls": calls or None}
        checked = {"index": 0, "message": message, "finish_reason": choice["finish_reason"]}
        check_response_tools({"choices": [checked]}, self.offered)
        if calls:
            delta = {"tool_calls": [{"index": index, **call} for index, call in enumerate(calls)]}
            yield {**self.finish, "choices": [{"index": 0, "delta": delta, "finish_reason": None}]}
        yield self.finish
        if self.usage is not None:
            yield self.usage


def check_reply(body: dict, offered: frozenset[str], *, named: bool) -> dict:
    """Check a buffered reply from a customer endpoint before returning or storing it."""
    check_response_tools(body, offered)
    try:
        (choice,) = body["choices"]
        _only(choice, "index", "message", "finish_reason")
        _require(type(choice["index"]) is int and choice["index"] == 0)
        message = choice["message"]
        _only(message, "role", "content", "refusal", "tool_calls")
        _require(all(message.get(key) is None or isinstance(message[key], str) for key in ("content", "refusal")))
        calls = message.get("tool_calls") or []
        _require(choice["finish_reason"] in ("stop", "tool_calls", "length", "content_filter"))
        _require(len(calls) <= _MAX_CALLS)
        size = 0
        for call in calls:
            _only(call, "id", "type", "function")
            function = call["function"]
            _only(function, "name", "arguments")
            size += sum(len(part.encode()) for part in (call["id"], function["name"], function["arguments"]))
            _require(size <= _MAX_HELD)
        _check_finish(calls, choice["finish_reason"], named=named)
    except _INVALID as exc:
        raise ToolPermissionError("Unsupported Chat reply") from exc
    envelope = {key: body[key] for key in CHAT_ENVELOPE if isinstance(body.get(key), (str, int))}
    return {**envelope, **{key: body[key] for key in ("choices", "usage") if key in body}}


def check_direct_reply(body: dict, offered: frozenset[str]) -> dict:
    """Check a buffered OpenAI or Azure OpenAI reply.

    Return what the client may see, which is body itself if it has only known members.
    """
    check_response_tools(body, offered)
    try:
        return reply_members.chat_completion(body)
    except _INVALID as exc:
        raise ToolPermissionError("Unsupported Chat reply") from exc


def _frame(event: dict) -> bytes:
    return b"data: " + _encode(event).encode() + b"\n\n"


async def _relay(chunks: AsyncIterator[bytes], reply: _Reply) -> AsyncIterator[bytes]:
    frames = SseEvents()
    try:
        async for chunk in chunks:
            for frame in frames.feed(chunk):
                if frame.done:
                    _require(not reply.done)
                    reply.done = True
                elif frame.data is not None:
                    try:
                        event = reply.feed(strict_json(frame.data))
                    except _INVALID:
                        await drain_usage_tail(chunks)
                        raise
                    if event is not None:
                        yield _frame(event)
        # Consume the final usage event before releasing calls or announcing success.
        _require(frames.finish() is None)
        for event in reply.end():
            yield _frame(event)
        yield b"data: [DONE]\n\n"
    except (GatewayError, httpx.HTTPError, TimeoutError, *_INVALID) as exc:
        # The status is already sent. Keep the reason generic, and never send [DONE].
        error = {"code": "upstream_stream_failed", "message": "Upstream stream failed"}
        if isinstance(exc, ToolPermissionError):
            error = {"code": "tool_response_blocked", "message": "Tool response not permitted"}
        yield _frame({"error": error})


def check_stream(
    chunks: AsyncIterator[bytes], offered: frozenset[str], *, azure: bool, named: bool,
) -> OwnedStream:
    """Wrap a direct Chat stream while preserving its original close callback.

    Pass azure=True to accept Azure's content filter annotations, which are checked and then dropped.
    """
    # OwnedStream also closes the source if the relay never starts.
    return OwnedStream(_relay(by_event(chunks), _Reply(offered, azure=azure, named=named)), chunks)
