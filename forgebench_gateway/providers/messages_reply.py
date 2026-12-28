"""Translate Chat replies into Messages after native Chat usage observation.

A conversion failure produces a buffered 502 or a terminal stream error.
"""

from collections.abc import AsyncIterator, Iterator
from io import StringIO
from typing import Any

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import GatewayCompletion, GatewayStream, OwnedStream, PassthroughResult, by_event
from ..harness_wire import error_body_anthropic, iter_sse_frames
from .anthropic_messages import _valid_tool_use_id
from .messages_bridge import _NAME
from .request_json import strict_json
from .streams import SseEvents, drain_usage_tail

# A stream holds only its tool arguments. These bound them across the whole reply.
_MAX_CALLS = 128
_MAX_ARGUMENTS = 4 * 1024 * 1024  # Characters.
_STOP_REASONS = {
    "stop": "end_turn", "tool_calls": "tool_use", "length": "max_tokens", "content_filter": "refusal",
}
_CUT_OFF = ("length", "content_filter")  # Tool calls may be unfinished.
_INVALID = (AttributeError, KeyError, TypeError, ValueError, RecursionError, OverflowError)


class InvalidChatReply(GatewayError):
    """The upstream has already answered. Never retry a conversion failure."""

    request_scoped = True
    reply_rejected = True

    def __init__(self) -> None:
        super().__init__(502, "Invalid OpenAI Chat reply")


def _require(valid: Any) -> None:
    if not valid:
        raise ValueError


def _text(value: Any) -> str:
    if value is None:
        return ""
    _require(isinstance(value, str))
    value.encode()  # Unpaired surrogates cannot be sent.
    return value


def _choice(choices: list, part: str) -> tuple[dict, str | None]:
    """The only choice's message or delta, and its finish reason."""
    _require(isinstance(choices, list) and len(choices) == 1 and _count(choices[0].get("index", 0)) == 0)
    content = choices[0][part]
    _require(content.get("role", "assistant") in ("assistant", None))
    # Messages has no equivalent for these, so do not drop them silently.
    _require(content.get("function_call") is None and content.get("audio") is None)
    _require(not content.get("annotations"))
    _require(content.get("tool_calls") is None or isinstance(content["tool_calls"], list))
    return content, choices[0].get("finish_reason")


def _tool_block(call: dict, seen: set[str]) -> dict:
    """An empty tool_use block. Its ID and name must be ones the client can send back."""
    call_id, name = call["id"], call["function"]["name"]
    _require(call["type"] == "function" and isinstance(call_id, str) and _valid_tool_use_id(call_id))
    _require(call_id not in seen and _NAME.fullmatch(name))
    seen.add(call_id)
    return {"type": "tool_use", "id": call_id, "name": name, "input": {}}


def _tool_input(arguments: str) -> dict | None:
    """The decoded arguments, or None unless they are one complete JSON object."""
    try:
        value = strict_json(arguments.encode())
    except (ValueError, RecursionError):
        return None
    return value if isinstance(value, dict) else None


def _stop_reason(finish: str, *, called: bool, refused: bool) -> str:
    reason = _STOP_REASONS[finish]
    _require(called or reason != "tool_use")
    if finish in _CUT_OFF:
        return reason
    if refused:
        return "refusal"
    # OpenAI finishes with "stop" when tool_choice named the function.
    return "tool_use" if called else reason


def _count(value: Any) -> int:
    _require(type(value) is int and value >= 0)
    return value


def _detail(raw: dict, group: str, key: str) -> int:
    details = raw.get(group)
    value = None if details is None else details.get(key)
    return 0 if value is None else _count(value)


def _usage(raw: dict) -> dict:
    """Chat counts cached tokens in the prompt. Messages counts them apart."""
    prompt, output = _count(raw["prompt_tokens"]), _count(raw["completion_tokens"])
    _require(_count(raw["total_tokens"]) == prompt + output)
    cached = _detail(raw, "prompt_tokens_details", "cached_tokens")
    reasoning = _detail(raw, "completion_tokens_details", "reasoning_tokens")
    _require(cached <= prompt and reasoning <= output)
    return {
        "input_tokens": prompt - cached, "cache_read_input_tokens": cached, "cache_creation_input_tokens": 0,
        "output_tokens": output, "output_tokens_details": {"thinking_tokens": reasoning},
    }


def _message(reply_id: Any, alias: str, content: list, stop_reason: str | None, usage: dict) -> dict:
    _require(_text(reply_id))
    return {
        "id": reply_id, "type": "message", "role": "assistant", "model": alias, "content": content,
        "stop_reason": stop_reason, "stop_sequence": None, "usage": usage,
    }


def _from_chat(body: dict, alias: str) -> dict:
    _require(body.get("error") is None)
    message, finish = _choice(body["choices"], "message")
    refusal = _text(message.get("refusal"))
    content = [{"type": "text", "text": text} for text in (_text(message.get("content")), refusal) if text]
    calls = message.get("tool_calls") or []
    _require(len(calls) <= _MAX_CALLS)
    seen = set()
    for call in calls:
        block = _tool_block(call, seen)
        block["input"] = _tool_input(call["function"]["arguments"])
        if block["input"] is not None:
            content.append(block)
        else:
            # Never offer half a call as something to run. The stop reason says it was cut off.
            _require(finish in _CUT_OFF)
    stop_reason = _stop_reason(finish, called=bool(calls), refused=bool(refusal))
    return _message(body["id"], alias, content, stop_reason, _usage(body["usage"]))


def chat_to_message(body: dict[str, Any], alias: str) -> dict[str, Any]:
    """Return the Messages body for a decoded Chat completion, or raise a 502."""
    try:
        return _from_chat(body, alias)
    except _INVALID:
        raise InvalidChatReply() from None


class _Call:
    """One streamed tool call. Its arguments are kept to check that they are complete."""

    __slots__ = ("block", "arguments")

    def __init__(self, part: dict, seen: set[str]) -> None:
        self.block = _tool_block(part, seen)
        self.arguments = StringIO()

    def complete(self) -> bool:
        return _tool_input(self.arguments.getvalue()) is not None


class _Events:
    """Turn Chat chunks into Messages events.

    Messages finishes one content block before it starts the next, while Chat may
    interleave tool calls. Text and the live call are passed on as they arrive. A later
    call waits until the live one is a complete JSON object, or until the reply finishes.
    """

    def __init__(self, alias: str, offered: frozenset[str] | None = None) -> None:
        self.alias = alias
        self.offered = offered  # Callable names on an alias with a tool allowlist.
        self.started = self.done = self.refused = False
        self.block = -1  # Index of the latest content block.
        self.open: str | _Call | None = None  # The text field or call it carries.
        self.calls: list[_Call] = []
        self.ids: set[str] = set()
        self.live = 0  # Position in calls. Earlier calls are closed.
        self.held = 0
        self.stop_reason: str | None = None
        self.usage: dict | None = None

    def feed(self, chunk: dict) -> Iterator[dict]:
        _require(not self.done)
        if not self.started:
            self.started = True
            # Chat reports usage last. The final message_delta replaces these zeros.
            message = _message(chunk["id"], self.alias, [], None, {"input_tokens": 0, "output_tokens": 0})
            yield {"type": "message_start", "message": message}
        if chunk.get("usage") is not None:
            _require(self.usage is None)
            self.usage = _usage(chunk["usage"])
        if chunk["choices"] == []:
            return
        delta, finish = _choice(chunk["choices"], "delta")
        _require(self.stop_reason is None)
        for field in ("content", "refusal"):
            if text := _text(delta.get(field)):
                # Chat puts text first, and messages_bridge cannot replay any other order.
                _require(not self.calls)
                self.refused |= field == "refusal"
                if self.open != field:
                    yield from self._start(field, {"type": "text", "text": ""})
                yield self._delta({"type": "text_delta", "text": text})
        for part in delta.get("tool_calls") or ():
            yield from self._tool(part)
        if finish is not None:
            yield from self._finish(finish)

    def end(self) -> Iterator[dict]:
        """The terminal events. Call this only once the provider's stream is exhausted."""
        _require(self.done and self.stop_reason and self.usage)
        yield {
            "type": "message_delta", "delta": {"stop_reason": self.stop_reason, "stop_sequence": None},
            "usage": self.usage,
        }
        yield {"type": "message_stop"}

    def _start(self, source: str | _Call, block: dict) -> Iterator[dict]:
        yield from self._stop()
        self.block += 1
        self.open = source
        yield {"type": "content_block_start", "index": self.block, "content_block": block}

    def _delta(self, delta: dict) -> dict:
        return {"type": "content_block_delta", "index": self.block, "delta": delta}

    def _stop(self) -> Iterator[dict]:
        if self.open is not None:
            self.open = None
            yield {"type": "content_block_stop", "index": self.block}

    def _tool(self, part: dict) -> Iterator[dict]:
        position, function = part["index"], part.get("function") or {}
        _require(type(position) is int and 0 <= position <= len(self.calls))
        if position == len(self.calls):
            if position >= _MAX_CALLS:
                raise InvalidChatReply()
            self.calls.append(_Call(part, self.ids))
            _require(self.offered is None or self.calls[-1].block["name"] in self.offered)
            if position == self.live + 1 and self.calls[self.live].complete():
                self.live = position
            if position == self.live:
                yield from self._start(self.calls[position], self.calls[position].block)
        call = self.calls[position]
        # Only the first fragment names the call. A repeat must agree with it.
        _require(part.get("id") in (None, call.block["id"]) and function.get("name") in (None, call.block["name"]))
        arguments = _text(function.get("arguments"))
        if not call.arguments.tell():
            # The Messages SDK parses each fragment. A whitespace-only prefix
            # is valid JSON framing but has no object for it to parse yet.
            arguments = arguments.lstrip(" \t\r\n")
        if arguments:
            self.held += len(arguments)
            _require(position >= self.live)
            if self.held > _MAX_ARGUMENTS:
                raise InvalidChatReply()
            call.arguments.write(arguments)
            if position == self.live:
                yield self._delta({"type": "input_json_delta", "partial_json": arguments})

    def _finish(self, finish: str) -> Iterator[dict]:
        self.stop_reason = _stop_reason(finish, called=bool(self.calls), refused=self.refused)
        for call in self.calls[self.live:]:
            if not call.complete():
                _require(finish in _CUT_OFF)
                if call is not self.open:
                    continue  # Unsent, so leave it out as the buffered reply does.
            if call is not self.open:
                yield from self._start(call, call.block)
                yield self._delta({"type": "input_json_delta", "partial_json": call.arguments.getvalue()})
        yield from self._stop()


async def relay(
    chunks: AsyncIterator[bytes], alias: str, offered: frozenset[str] | None = None,
) -> AsyncIterator[bytes]:
    """Translate Chat SSE bytes into Messages SSE bytes. The caller closes ``chunks``."""
    frames, events = SseEvents(), _Events(alias, offered)
    try:
        async for chunk in chunks:
            for frame in frames.feed(chunk):
                if frame.done:
                    _require(not events.done)
                    events.done = True
                elif frame.data is not None:
                    data = strict_json(frame.data)
                    _require(isinstance(data, dict) and "error" not in data)
                    try:
                        for event in iter_sse_frames(events.feed(data), "anthropic"):
                            yield event
                    except _INVALID:
                        await drain_usage_tail(chunks)
                        raise
        # Reading to the end lets the usage observer settle before success is published.
        _require(frames.finish() is None)
        for event in iter_sse_frames(events.end(), "anthropic"):
            yield event
    except (GatewayError, httpx.HTTPError, TimeoutError, *_INVALID):
        # The status is already sent. Provider diagnostics stay out of the client's stream.
        for event in iter_sse_frames([error_body_anthropic(502, None, "Upstream stream failed")], "anthropic"):
            yield event


def convert(
    result: GatewayCompletion | GatewayStream, alias: str, *, offered: frozenset[str] | None = None,
) -> PassthroughResult:
    """Return a native Chat result as the Messages result a client asked for as ``alias``.

    ``offered`` limits a stream's calls. The caller has already checked a completion.
    """
    if isinstance(result, GatewayCompletion):
        body = chat_to_message(result.body, alias)
        return PassthroughResult(200, {}, json_body=body, served_model=result.served_model)
    # OwnedStream also closes the source if the relay never starts.
    chunks = OwnedStream(relay(by_event(result.chunks), alias, offered), result.chunks)
    return PassthroughResult(200, {}, chunks=chunks, served_model=result.served_model)
