"""Apply an alias's tool allowlist to native Anthropic Messages.

Requests may use only custom tools that the client runs itself. A reply may hold
text, thinking and calls to the functions offered for that turn. Messages sends a
call's whole name before its arguments, so a stream releases a call only once its
name has passed, and never needs to hold arguments. A token count obeys the same
request rules, and its reply is reduced to the number. Only the members listed in
reply_members reach the client, since a call could hide in any other.
"""

from collections.abc import AsyncIterator, Iterator, Mapping
from typing import Any

import httpx

from ..gateway_core import tool_permissions
from ..gateway_core.errors import GatewayError
from ..gateway_core.results import OwnedStream, by_event
from ..gateway_core.tool_permissions import ToolPermissionError
from . import reply_members
from .request_json import encode_request, strict_json
from .streams import SseEvents, drain_usage_tail

# Refuse everything else. Fields such as mcp_servers, container and context_management
# start work on Anthropic's servers that no list of function names can describe.
_REQUEST = frozenset({
    "model", "messages", "max_tokens", "system", "stream", "temperature", "top_p", "top_k", "stop_sequences",
    "metadata", "service_tier", "inference_geo", "cache_control", "output_config", "thinking", "tools", "tool_choice",
})
_TOOL = frozenset({
    "type", "name", "description", "input_schema", "strict", "cache_control", "eager_input_streaming",
    "input_examples", "allowed_callers", "defer_loading",
})
_CHOICES = {"auto": "auto", "any": "required", "none": "none"}
_INPUTS = frozenset({"text", "image", "document", "search_result"})
# The content a reply may hold, and the deltas that can extend each kind.
_DELTAS = {
    "text": ("text_delta", "citations_delta"),
    "thinking": ("thinking_delta", "signature_delta"),
    "redacted_thinking": (),
    "tool_use": ("input_json_delta",),
}
_INVALID = (AttributeError, KeyError, TypeError, ValueError, RecursionError, OverflowError)


def _permit(valid: Any) -> None:
    if not valid:
        raise ToolPermissionError("Messages violate tool permissions")


def _require(valid: Any) -> None:
    if not valid:
        raise ValueError


def _kind(value: Any) -> str:
    _permit(isinstance(value, Mapping) and isinstance(value.get("type"), str))
    return value["type"]


def _direct(call: Mapping) -> bool:
    """Whether the client runs this call, not server-side code or a provider's toolset."""
    return call.get("caller") in (None, {"type": "direct"}) and call.get("toolset_name") is None


def _tool(tool: Any) -> dict:
    _permit(
        isinstance(tool, Mapping) and not tool.keys() - _TOOL and tool.get("type") in (None, "custom")
        and tool.get("allowed_callers") in (None, ["direct"]) and tool.get("defer_loading") in (None, False)
    )
    return {"type": "function", "function": {"name": tool.get("name")}}


def _choice(choice: Any) -> str | dict:
    kind = _kind(choice)
    _permit(not choice.keys() - {"type", "name", "disable_parallel_tool_use"})
    if kind == "tool":
        return {"type": "function", "function": {"name": choice.get("name")}}
    _permit(kind in _CHOICES)
    return _CHOICES[kind]


def _check_input(block: Any) -> None:
    """Look inside compound input blocks, where a tool reference could otherwise hide."""
    kind = _kind(block)
    _permit(kind in _INPUTS)
    if kind == "document":
        source = block.get("source")
        _permit(isinstance(source, Mapping))
        if "content" in source:
            content = source["content"]
            _permit(isinstance(content, str) or (
                isinstance(content, list) and all(_kind(part) in ("text", "image") for part in content)
            ))
    elif kind == "search_result":
        content = block.get("content")
        _permit(isinstance(content, list) and all(_kind(part) == "text" for part in content))


def _history(message: Any) -> Iterator[dict]:
    """The Chat messages that make or answer calls. Other content has no bearing on permissions."""
    _permit(isinstance(message, Mapping) and message.keys() == {"role", "content"})
    role, content = message["role"], message["content"]
    _permit(role in ("user", "assistant", "system") and isinstance(content, (str, list)))
    calls = []
    for block in () if isinstance(content, str) else content:
        kind = _kind(block)
        if kind == "tool_use":
            _permit(role == "assistant" and _direct(block) and isinstance(block.get("input"), Mapping))
            function = {"name": block.get("name"), "arguments": "{}"}
            calls.append({"type": "function", "id": block.get("id"), "function": function})
        elif kind == "tool_result":
            result = block.get("content")
            _permit(role == "user" and _direct(block) and (result is None or isinstance(result, (str, list))))
            # A tool_reference here could load a tool that the request does not declare.
            if isinstance(result, list):
                for part in result:
                    _check_input(part)
            yield {"role": "tool", "tool_call_id": block.get("tool_use_id")}
        elif kind not in _DELTAS:
            _check_input(block)
    if calls:
        yield {"role": "assistant", "tool_calls": calls}


def request_tools(body: Mapping[str, Any], allowed: frozenset[str]) -> frozenset[str]:
    """Check a Messages request by the same rules as Chat. Return the names its reply may call."""
    tools, messages = body.get("tools", []), body.get("messages")
    _permit(not body.keys() - _REQUEST and isinstance(tools, list) and isinstance(messages, list))
    system = body.get("system", "")
    _permit(isinstance(system, str) or (
        isinstance(system, list) and all(_kind(part) == "text" for part in system)
    ))
    output = body.get("output_config", {})
    _permit(isinstance(output, Mapping) and not output.keys() - {"effort", "format"})
    return tool_permissions.request_tools({
        "tools": [_tool(tool) for tool in tools],
        "messages": [part for message in messages for part in _history(message)],
        "tool_choice": _choice(body["tool_choice"]) if "tool_choice" in body else "auto",
    }, allowed)


def _check_block(block: Any, offered: frozenset[str], calls: set[str]) -> str:
    kind = _kind(block)
    _permit(kind in _DELTAS)
    if kind == "tool_use":
        call_id, name = block.get("id"), block.get("name")
        _permit(isinstance(name, str) and name in offered and _direct(block) and isinstance(block.get("input"), Mapping))
        _permit(isinstance(call_id, str) and 0 < len(call_id) <= 1024 and call_id.strip())
        _permit(len(calls) < 128 and call_id not in calls)
        calls.add(call_id)
    return kind


def check_reply(body: Any, offered: frozenset[str]) -> dict:
    """Reject a buffered reply that is malformed or has any call or content not offered.

    Return what the client may see, which is body itself if it has only known members.
    """
    _permit(isinstance(body, Mapping) and body.get("type") == "message" and body.get("role") == "assistant")
    _permit(isinstance(body.get("content"), list))
    calls: set[str] = set()
    for block in body["content"]:
        _check_block(block, offered, calls)
    _permit(calls or body.get("stop_reason") != "tool_use")
    try:
        return reply_members.message(body)
    except _INVALID as exc:
        raise ToolPermissionError("Unsupported Messages reply") from exc


def count_reply(body: Any) -> dict[str, int]:
    """Return a token count without any other field, so it cannot carry a call or other content."""
    count = body.get("input_tokens") if isinstance(body, Mapping) else None
    _permit(type(count) is int and count >= 0)
    return {"input_tokens": count}


class _Reply:
    def __init__(self, offered: frozenset[str]) -> None:
        self.offered = offered
        self.calls: set[str] = set()
        self.started = self.stopped = False
        self.index = 0
        self.open: str | None = None  # The kind of content block now streaming.
        self.stop_reason: str | None = None
        self.terminal: list[bytes] = []
        self.terminal_size = 0

    def feed(self, event: dict) -> dict | None:
        """Return the known members of an event the client can have now, or None if it is kept or unknown."""
        kind = event["type"]
        _require(kind != "error" and not self.stopped)
        if kind == "ping":
            return reply_members.message_event(event)
        if kind == "message_start":
            _require(not self.started and event["message"]["role"] == "assistant" and event["message"]["content"] == [])
            self.started = True
            return reply_members.message_event(event)
        _require(self.started)
        if kind in ("message_delta", "message_stop"):
            _require(self.open is None)
            if kind == "message_delta":
                self.stop_reason = event["delta"].get("stop_reason") or self.stop_reason
            else:
                _require(self.stop_reason and (self.calls or self.stop_reason != "tool_use"))
                self.stopped = True
            frame = _frame(reply_members.message_event(event))
            self.terminal_size += len(frame)
            _require(len(self.terminal) < 128 and self.terminal_size <= 4 * 1024 * 1024)
            self.terminal.append(frame)
            return None
        if kind not in ("content_block_start", "content_block_delta", "content_block_stop"):
            return None  # Anthropic can add events, and SDKs ignore those they do not know.
        _require(not self.terminal and type(event["index"]) is int and event["index"] == self.index)
        if kind == "content_block_start":
            _require(self.open is None)
            self.open = _check_block(event["content_block"], self.offered, self.calls)
        elif kind == "content_block_delta":
            _require(self.open is not None and event["delta"]["type"] in _DELTAS[self.open])
        else:
            _require(self.open is not None)
            self.open = None
            self.index += 1
        return reply_members.message_event(event)


def _frame(event: dict) -> bytes:
    # Name the event by its checked type, since SDKs dispatch on the SSE name.
    return b"event: " + event["type"].encode() + b"\ndata: " + encode_request(event) + b"\n\n"


async def _relay(chunks: AsyncIterator[bytes], offered: frozenset[str]) -> AsyncIterator[bytes]:
    frames, reply = SseEvents(), _Reply(offered)
    try:
        async for chunk in chunks:
            for frame in frames.feed(chunk):
                if frame.data is None:
                    continue
                try:
                    event = reply.feed(strict_json(frame.data))
                except _INVALID:
                    await drain_usage_tail(chunks)
                    raise
                if event is not None:
                    yield _frame(event)
        # Read to the end, so usage settles before the client sees success.
        _require(reply.stopped and frames.finish() is None)
        for data in reply.terminal:
            yield data
    except (GatewayError, httpx.HTTPError, TimeoutError, *_INVALID) as exc:
        # The status is already sent. Keep the reason generic, and never send message_stop.
        error = {"code": "upstream_stream_failed", "message": "Upstream stream failed"}
        if isinstance(exc, ToolPermissionError):
            error = {"code": "tool_response_blocked", "message": "Tool response not permitted"}
        yield _frame({"type": "error", "error": {**error, "type": "api_error"}})


def check_stream(chunks: AsyncIterator[bytes], offered: frozenset[str]) -> OwnedStream:
    """Wrap a native Messages stream while preserving its original close callback."""
    # OwnedStream also closes the source if the relay never starts.
    return OwnedStream(_relay(by_event(chunks), offered), chunks)
