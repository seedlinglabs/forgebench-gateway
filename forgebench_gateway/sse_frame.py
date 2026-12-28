"""Keep the original SSE bytes and decode the data payload once on demand.

Chat streams use one frame per line. Multi-line events join the values of
their data fields with newlines. Forwarding and usage accounting share the
same decoded frame.
"""

from __future__ import annotations

import json
import re
from typing import Any, Callable, Optional

JsonDecoder = Callable[[str], Any]

_UNSET: Any = object()
_EVENT_END = re.compile(rb"\r?\n\r?\n")


class SseFrame:
    """Raw SSE bytes plus their decoded ``data:`` JSON, parsed lazily and at most once."""

    __slots__ = ("raw", "_data", "_json", "_valid", "_decode")

    def __init__(self, raw: bytes, decode: JsonDecoder | None = None) -> None:
        self.raw = raw
        self._decode = decode
        self._data: Any = _UNSET
        self._json: Any = _UNSET
        self._valid = False

    @property
    def data(self) -> Optional[bytes]:
        """The ``data:`` payload (each line's value stripped, joined by ``\\n``), or None."""
        if self._data is _UNSET:
            first = self.raw.find(b"\n")
            if first < 0:
                line = self.raw.strip()
                self._data = line[5:].strip() if line.startswith(b"data:") else None
                return self._data
            # A single LF-terminated data field needs no list of lines or join.
            if self.raw.endswith(b"\n\n"):
                if first == len(self.raw) - 2 and self.raw.startswith(b"data:"):
                    self._data = self.raw[5:-2].strip()
                    return self._data
                if (self.raw.startswith(b"event:") and self.raw.startswith(b"data:", first + 1)
                        and self.raw.find(b"\n", first + 1, -2) < 0):
                    self._data = self.raw[first + 6:-2].strip()
                    return self._data
            parts = [line[5:].strip() for line in (raw.strip() for raw in self.raw.split(b"\n"))
                     if line.startswith(b"data:")]
            self._data = b"\n".join(parts) if parts else None
        return self._data

    @property
    def done(self) -> bool:
        """The ``data: [DONE]`` terminator."""
        return self.data == b"[DONE]"

    @property
    def json(self) -> Any:
        """The decoded payload; None when there is none, it is ``[DONE]`` or it is not JSON."""
        if self._json is _UNSET:
            self._json = None
            data = self.data
            if data and data != b"[DONE]":
                try:
                    # Decode text first so the fallback cannot autodetect UTF-16
                    # or strip a BOM that json.loads on text would reject.
                    self._json = (self._decode or json.loads)(data.decode("utf-8", errors="replace"))
                    self._valid = True
                except ValueError:
                    pass
        return self._json

    @property
    def valid(self) -> bool:
        """The payload decoded as JSON (``data: null`` is valid and decodes to None)."""
        self.json  # noqa: B018 - decode once
        return self._valid

    @property
    def event(self) -> Optional[dict[str, Any]]:
        """The payload when it is a JSON object, else None."""
        value = self.json
        return value if isinstance(value, dict) else None


def event_pieces(chunk: bytes) -> list[bytes]:
    """Cut one read of a stream after each event, so that every piece ends at most one."""
    if chunk[:1] not in (b"\n", b"\r"):  # Those can finish an event that the last read began.
        end = chunk.find(b"\n\n")
        if end + 2 == len(chunk) or end < 0 and chunk.find(b"\r") < 0:
            return [chunk]
        start = 0
    else:
        start = len(chunk) - len(chunk.lstrip(b"\r\n"))
    ends = [*(m.end() for m in _EVENT_END.finditer(chunk, start)), len(chunk)]
    return [chunk[i:j] for i, j in zip([0, start, *ends], [start, *ends]) if i < j]


def split_events(pending: bytearray, chunk: bytes, decode: JsonDecoder | None = None) -> list[SseFrame]:
    """Leave only the incomplete event in pending. Each frame owns immutable bytes."""
    scan = 0
    if pending:
        # A four-byte CRLF separator can start in the last three buffered bytes.
        scan = max(0, len(pending) - 3)
        pending.extend(chunk)
        if b"\n" not in chunk or not _EVENT_END.search(pending, scan):
            return []
        chunk = bytes(pending)
        pending.clear()
    frames = []
    start = 0
    if chunk.find(b"\r", scan) >= 0:
        for match in _EVENT_END.finditer(chunk, scan):
            frames.append(SseFrame(chunk[start:match.end()], decode))
            start = match.end()
    else:
        while (end := chunk.find(b"\n\n", scan)) >= 0:
            scan = end + 2
            frames.append(SseFrame(chunk[start:scan], decode))
            start = scan
            if scan == len(chunk):
                return frames
    if start < len(chunk):
        pending.extend(chunk[start:])
    return frames


def split_lines(pending: bytearray, chunk: bytes) -> list[bytes]:
    """Split only new bytes at LF. Preserve any CR and buffer the unfinished line."""
    lines = chunk.split(b"\n")
    tail = lines.pop()
    if pending and lines:
        pending.extend(lines[0])
        lines[0] = bytes(pending)
        pending.clear()
    if tail:
        pending.extend(tail)
    return lines


class SseLines:
    """Split a byte stream into complete SSE lines, one :class:`SseFrame` each.

    A trailing line without its ``\\n`` is held for the next chunk. The frames
    of the last :meth:`feed` are kept so a consumer that splits the same bytes
    itself can reuse a frame's decode through :meth:`frame` instead of parsing
    the line again."""

    def __init__(self, decode: JsonDecoder | None = None) -> None:
        self._decode = decode
        self._pending = bytearray()
        self._current: dict[bytes, SseFrame] = {}

    def feed(self, chunk: bytes) -> list[SseFrame]:
        lines = split_lines(self._pending, chunk)
        frames = [SseFrame(line, self._decode) for line in lines]
        self._current = {frame.raw: frame for frame in frames}
        return frames

    def frame(self, line: bytes) -> SseFrame:
        """The frame of ``line`` from the last feed, or a new one for a line it did not see."""
        return self._current.get(line) or SseFrame(line, self._decode)
