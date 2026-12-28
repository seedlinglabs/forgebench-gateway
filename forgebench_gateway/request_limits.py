"""Hard byte limits on request bodies, enforced while streaming.

A declared ``Content-Length`` over the limit is refused before anything is read, and
an undeclared or lying one is cut off at the first chunk past it, so an oversized body
is never buffered beyond ``limit``. Shared by the multipart audio upload and the
buffered JSON routes (OCR).
"""

from __future__ import annotations

from contextvars import ContextVar
from typing import AsyncIterator

from starlette.requests import Request

# Bytes in the body of the client's request, if body_memory counted them.
BODY_LENGTH: ContextVar[int | None] = ContextVar("request_body_length", default=None)


class BodyTooLarge(Exception):
    def __init__(self, limit: int) -> None:
        super().__init__(f"request body exceeds {limit} bytes")
        self.limit = limit


def check_declared(request: Request, limit: int) -> None:
    declared = request.headers.get("content-length")
    if declared and declared.isdigit() and int(declared) > limit:
        raise BodyTooLarge(limit)


async def limited_stream(request: Request, limit: int) -> AsyncIterator[bytes]:
    """The body's chunks; raises :class:`BodyTooLarge` at the first byte past ``limit``."""
    check_declared(request, limit)
    total = 0
    async for chunk in request.stream():
        total += len(chunk)
        if total > limit:
            raise BodyTooLarge(limit)
        yield chunk


async def read_limited(request: Request, limit: int) -> bytes:
    raw = bytearray()
    async for chunk in limited_stream(request, limit):
        raw += chunk
    return bytes(raw)
