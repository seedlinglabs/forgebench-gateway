"""Reject tool calls when a request declares no tools.

Empty content, unusual finish reasons and refusals alone are valid. For a
buffered response, check the completed message. For a stream, wait for a
meaningful delta because the first event may only identify the speaker and
a network read may contain part of an event or several events.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from typing import Any, Mapping, Optional

from .sse_frame import split_lines

UNREQUESTED_TOOL_CALLS = "unrequested_tool_calls"

# A stream is held back only until its first meaningful delta. A model that sends nothing
# but empty deltas for this long is released unjudged rather than stalled indefinitely.
PEEK_MAX_EVENTS = 16
PEEK_MAX_BYTES = 32 * 1024
# After a violation is found, how much more of the stream is read to learn what the rejected
# reply cost (the usage block is the last event of a stream).
DRAIN_MAX_EVENTS = 64
# The most of one unfinished line the reader keeps. SSE lines are short; an upstream that streams
# bytes without ever sending a newline must not make this buffer grow for the whole stream.
MAX_PENDING_BYTES = 256 * 1024
# Once released, an event is only parsed if it can matter: a tool call, or the usage block.
_AFTER_RELEASE_MARKERS = (b"tool_calls", b"function_call", b'"usage"')


@dataclass(frozen=True)
class Violation:
    code: str
    detail: str
    usage: Optional[dict[str, Any]] = None


def declares_tools(payload: Mapping[str, Any]) -> bool:
    """True when the request offered the model any tool, or a legacy function."""
    # A prepared request knows this without parsing its body.
    if (declared := getattr(payload, "declares_tools", None)) is not None:
        return declared
    return bool(payload.get("tools")) or bool(payload.get("functions"))


def _violation(usage: Any) -> Violation:
    # This reaches logs and clients. A provider can echo sensitive input in a tool name.
    return Violation(
        UNREQUESTED_TOOL_CALLS,
        "the reply calls a tool but the request declared no tools",
        dict(usage) if isinstance(usage, Mapping) else None,
    )


def completion_violation(payload: Mapping[str, Any], body: Any) -> Optional[Violation]:
    """The violation in a buffered reply, or None. Never raises."""
    try:
        if declares_tools(payload) or not isinstance(body, Mapping):
            return None
        for choice in body.get("choices") or []:
            message = choice.get("message") if isinstance(choice, Mapping) else None
            if not isinstance(message, Mapping):
                continue
            if message.get("tool_calls") or message.get("function_call"):
                return _violation(body.get("usage"))
    except Exception:  # noqa: BLE001 -- a check must never fail a good reply
        return None
    return None


def _non_empty(value: Any) -> bool:
    return bool(value) if not isinstance(value, str) else value != ""


class StreamPeek:
    """Reads a stream's SSE bytes as they arrive and says when to stop holding them back.

    ``feed`` parses complete ``data:`` lines (a partial line waits for its remainder, so events
    split across network chunks are read whole) and returns a Violation the first time a tool
    call appears in a request that declared none. ``released`` becomes true at the first
    meaningful delta (content, reasoning, a tool call, a legacy function call or a finish
    reason), at ``[DONE]``, or at the PEEK_* bounds: from then on the stream can start flowing.
    ``usage`` is the last usage block seen. A tool call found after release cannot be unsent:
    ``feed`` still reports it, once, for the caller to count."""

    def __init__(self, payload: Mapping[str, Any]) -> None:
        self._tools = declares_tools(payload)
        self._buf = bytearray()
        self._events = 0
        self._bytes = 0
        self._reported = False
        self.released = False
        self.late = False  # The violation came after the release, even if in the same read.
        self.usage: Optional[dict[str, Any]] = None

    def feed(self, chunk: bytes) -> Optional[Violation]:
        if (
            self.released and not self._buf and chunk.endswith(b"\n")
            and chunk.find(b"tool_calls") < 0 and chunk.find(b"function_call") < 0 and chunk.find(b'"usage"') < 0
        ):
            return None  # Whole lines of plain content. The event count only matters before release.
        self._bytes += len(chunk)
        lines = split_lines(self._buf, chunk)
        if len(self._buf) > MAX_PENDING_BYTES:
            self._buf.clear()
        found: Optional[Violation] = None
        for raw in lines:
            line = raw.strip()
            if not line.startswith(b"data:"):
                continue
            data = line[len(b"data:"):].strip()
            if not data:
                continue
            self._events += 1
            if data == b"[DONE]":
                self.released = True
                continue
            if self.released and not any(m in data for m in _AFTER_RELEASE_MARKERS):
                continue  # plain content after release: nothing here can be a violation
            try:
                obj = json.loads(data)
            except (json.JSONDecodeError, ValueError):
                continue
            if not isinstance(obj, Mapping):
                continue
            if isinstance(obj.get("usage"), Mapping):
                self.usage = dict(obj["usage"])
            choices = obj.get("choices")
            for choice in choices if isinstance(choices, list) else ():
                if not isinstance(choice, Mapping):
                    continue
                delta = choice.get("delta") or {}
                if not isinstance(delta, Mapping):
                    continue
                calls, legacy = delta.get("tool_calls"), delta.get("function_call")
                if (calls or legacy) and not self._tools and not self._reported and found is None:
                    found = _violation(self.usage)
                    self.late = self.released
                if (
                    _non_empty(delta.get("content")) or _non_empty(delta.get("reasoning_content"))
                    or _non_empty(delta.get("reasoning")) or calls or legacy or choice.get("finish_reason")
                ):
                    self.released = True
        if not self.released and (self._events >= PEEK_MAX_EVENTS or self._bytes >= PEEK_MAX_BYTES):
            self.released = True
        if found is not None:
            self._reported = True
        return found

    def report_again(self) -> None:
        """Forget the violation, for a caller that will feed the same read again."""
        self._reported = False

    @property
    def events(self) -> int:
        return self._events
