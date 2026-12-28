"""Read Server-Sent Events or AWS event streams across network chunks.

Pass each chunk to ``feed`` and call ``finish`` once at the end of the body.
Adapters that forward raw bytes can use ``transport.open_stream`` directly.
"""

from __future__ import annotations

from collections.abc import AsyncIterator, Callable, Iterable
from contextlib import suppress
from typing import NamedTuple, Optional, TypeVar

import anyio
import httpx

from ..gateway_core.errors import GatewayError, UnusableReply
from ..sse_frame import JsonDecoder, SseFrame, split_events
from .errors import mask, stream_error

T = TypeVar("T")

# Limit buffering until a complete event arrives.
_MAX_PENDING = 16 * 1024 * 1024


class NativeUsageEvidence:
    """Opt in only for translators that verify raw counts and terminal framing."""

    @property
    def usage_final(self) -> bool:
        return False

    @property
    def private_usage(self) -> dict | None:
        """Verified normalized counts withheld from the public stream."""
        return None


_DRAIN_SECONDS = 1.0
_DRAIN_BYTES = 64 * 1024


async def drain_usage_tail(chunks: AsyncIterator[bytes]) -> None:
    """Give the usage observer a bounded chance to settle a rejected conversion.

    A final tool fragment can be invalid just before the provider reports usage.
    Never forward the remainder or wait through a second generation. The caller
    still owns the stream and closes it on exhaustion, timeout or disconnect.
    """
    remaining = _DRAIN_BYTES
    # A failed read for usage must not replace the refusal that ended the reply.
    with anyio.move_on_after(_DRAIN_SECONDS), suppress(GatewayError, httpx.HTTPError, TimeoutError):
        # Never count reads. How many there are depends on the network.
        while remaining > 0 and (chunk := await anext(chunks, None)) is not None:
            remaining -= len(chunk)


def each_event(
    frames: Iterable[T], translate: Callable[[T], bytes], invalid: tuple[type[Exception], ...] = (), detail: str = "",
) -> bytes:
    """Translate the events of one read. A failure carries the output of the events before it as ``delivered``.

    How a network groups events into reads must not decide what a client gets or pays:
    what came before a broken event counts, as if it had arrived alone.
    """
    out = []
    try:
        for frame in frames:
            out.append(translate(frame))
    except Exception as exc:
        error = UnusableReply(detail) if isinstance(exc, invalid) else exc
        error.delivered = b"".join(out)
        raise error from None
    return b"".join(out)


class SseEvents:
    """Split events without losing bytes, including delimiters and the final partial event."""

    __slots__ = ("_pending", "_decode")

    def __init__(self, decode: JsonDecoder | None = None) -> None:
        self._decode = decode
        self._pending = bytearray()

    def feed(self, chunk: bytes) -> list[SseFrame]:
        frames = split_events(self._pending, chunk, self._decode)
        if len(self._pending) > _MAX_PENDING:
            raise UnusableReply("provider SSE event exceeds the buffer limit")
        return frames

    def whole(self, chunk: bytes) -> bool:
        """Whether ``chunk`` is exactly one LF-framed event, so ``feed`` would return it unchanged."""
        return not self._pending and chunk.find(b"\n\n") == len(chunk) - 2 >= 0 and chunk.find(b"\r") < 0

    def small(self, chunk: bytes, limit: int) -> bool:
        """Whether ``chunk`` is only complete LF-framed events of at most ``limit`` bytes each."""
        if self._pending or chunk.find(b"\r") >= 0:
            return False
        start, size = 0, len(chunk)
        while start < size:
            end = chunk.find(b"\n\n", start) + 2
            if end < 2 or end - start > limit:
                return False
            start = end
        return True

    def finish(self) -> Optional[SseFrame]:
        """The bytes after the last blank line, if any: a final event the provider did not terminate."""
        tail = bytes(self._pending)
        self._pending.clear()
        return SseFrame(tail, self._decode) if tail else None


class Event(NamedTuple):
    type: str  # ``:event-type``, e.g. "chunk" (Invoke) or "contentBlockDelta" (Converse)
    payload: bytes


# The status of each Bedrock stream exception, from botocore's bedrock-runtime model (the ``httpStatusCode`` of the
# ResponseStream and ConverseStreamOutput members). botocore itself reports every one as 400, the fallback here.
_EXCEPTION_STATUS = {
    "validationException": 400,
    "modelTimeoutException": 408,
    "modelStreamErrorException": 424,
    "throttlingException": 429,
    "internalServerException": 500,
    "serviceUnavailableException": 503,
}


class EventStreamDecoder:
    """Decode AWS event-stream bytes with botocore's parser. :meth:`feed` returns the events and raises a
    ``GatewayError`` (provider status, ``upstream=True``) for an exception or error message, or for bytes that do
    not decode, dropping the events before it in the same chunk; :meth:`finish` raises when the body ended inside a
    message or held no message at all."""

    __slots__ = ("_buffer", "_parser_error", "_received", "_decoded")

    def __init__(self) -> None:
        from botocore.eventstream import EventStreamBuffer, ParserError

        self._parser_error = ParserError
        self._buffer = EventStreamBuffer()
        self._received = 0
        self._decoded = 0

    def feed(self, chunk: bytes) -> list[Event]:
        self._received += len(chunk)
        self._buffer.add_data(chunk)
        events = []
        try:
            for message in self._buffer:
                self._decoded += message.prelude.total_length
                headers = message.headers
                kind = headers.get(":message-type")
                if kind == "event":
                    events.append(Event(headers.get(":event-type", ""), message.payload))
                elif kind == "exception":
                    name = headers.get(":exception-type", "")
                    detail = message.payload.decode("utf-8", errors="replace")
                    raise stream_error(_EXCEPTION_STATUS.get(name, 400), f"{name}: {detail}" if name else detail)
                elif kind == "error":
                    raise stream_error(400, f"{headers.get(':error-code', '')}: {headers.get(':error-message', '')}")
        except self._parser_error as exc:
            raise UnusableReply(mask(f"provider event stream does not decode: {exc}")) from exc
        return events

    def finish(self) -> None:
        if not self._decoded:
            raise UnusableReply(f"provider event stream held no message ({self._received} bytes)")
        if self._received != self._decoded:
            left = self._received - self._decoded
            raise UnusableReply(f"provider event stream ended inside a message ({left} bytes left)")
