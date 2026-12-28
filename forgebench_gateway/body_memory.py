"""Bound the memory that all request bodies in this process may take together.

A body counts from before its first byte is read until its request has ended, because a
stream keeps a copy until then. Nobody waits for room. A request that does not fit is
refused at once, before it is read, reserved or charged, so two half-read bodies cannot
block each other. Only a body made of very small values can still be refused once it is
there, because its objects need more memory than its text.
"""

from __future__ import annotations

import os
import re
from asyncio import get_running_loop, timeout_at
from collections.abc import Mapping
from dataclasses import dataclass, field
from threading import Lock

from fastapi import HTTPException, Request
from starlette.types import Message, Receive

from .request_limits import BODY_LENGTH
from .standalone_config import ConfigurationError, positive_integer

_LONGEST = 64 << 20
# What one parsed JSON value can take, with its name and its place in a list.
_VALUE = 96
# Requests up to this size may also use the last eighth of the total, so that a few
# clients with huge bodies cannot keep out everyone else.
_SMALL = 1 << 20
# A body may take this many seconds, and one more for each _RATE bytes that arrived.
_PATIENCE, _RATE = 30.0, 16 << 10
# The same for every JSON decoder. All of them handle this depth on a stack of
# 256 KiB. Without a limit they stop at different depths.
MAX_DEPTH = 512
_UNMARKED = bytes(set(range(256)) - set(b",[{]}"))
# Never fails inside a string, so the time stays linear.
_BRACKET = re.compile(rb'"[^"\\]*+(?:\\.[^"\\]*+)*+"?|[][{}]', re.DOTALL)


class BodyRefused(HTTPException):
    def __init__(self, status: int, message: str, *, code: str | None = None) -> None:
        super().__init__(status, message, headers={"Retry-After": "1"} if status in (429, 503) else None)
        self.code = code


def _available() -> int:
    """Memory of this machine or container, whichever is less."""
    amount = os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE")
    for path in ("/sys/fs/cgroup/memory.max", "/sys/fs/cgroup/memory/memory.limit_in_bytes"):
        try:
            with open(path) as file:
                return min(amount, int(file.read()))
        except (OSError, ValueError):  # Not this version of cgroups, or "max".
            continue
    return amount


class Room:
    """What one request takes. The outermost ASGI wrapper gives it back."""

    __slots__ = ("bytes", "client", "memory", "share", "slow")

    def __init__(self) -> None:
        self.memory: BodyMemory | None = None
        self.client: str | None = None
        self.share = self.bytes = 0
        self.slow = False  # The upload took long enough for the client's grant to change.

    def hold(self, length: int, values: int = 0) -> None:
        """Have room for ``length`` bytes, or for the objects of a body with ``values`` JSON values."""
        memory = self.memory
        size = max(length, values * _VALUE)
        with memory.lock:
            more = size - self.bytes
            if more <= 0:
                return
            own = memory.clients.get(self.client, 0) + more
            if own > self.share:
                raise BodyRefused(
                    429, "Too many request bytes in progress for this client", code="rate_limit_exceeded",
                )
            kept = memory.total // 8 if size > _SMALL and not values else 0
            # Alone, even the longest body fits.
            if memory.used + more > memory.total - kept and memory.used > self.bytes:
                raise BodyRefused(503, "Gateway memory for request bodies is in use")
            memory.used += more
            memory.clients[self.client] = own
            self.bytes = size

    def release(self) -> None:
        memory = self.memory
        if memory is None or not self.bytes:
            return
        with memory.lock:
            memory.used -= self.bytes
            left = memory.clients[self.client] - self.bytes
            if left:
                memory.clients[self.client] = left
            else:
                del memory.clients[self.client]
            self.bytes = 0


ROOM = "forgebench_gateway.body_room"


@dataclass(slots=True)
class BodyMemory:
    longest: int
    total: int
    share: int  # For one client.
    used: int = 0
    clients: dict[str | None, int] = field(default_factory=dict)
    lock: Lock = field(default_factory=Lock)

    @classmethod
    def configure(cls, environ: Mapping[str, str]) -> BodyMemory:
        """By default a quarter of this process's part of the memory, but enough for two of the
        longest bodies, and a quarter of that for each client, but enough for one."""
        longest = positive_integer(environ, "FORGEBENCH_GATEWAY_MAX_BODY_BYTES") or _LONGEST
        total = positive_integer(environ, "FORGEBENCH_GATEWAY_MAX_BODY_MEMORY")
        share = positive_integer(environ, "FORGEBENCH_GATEWAY_MAX_CLIENT_BODY_MEMORY")
        if total is None:
            # Set by forgebench_gateway.workers.
            workers = positive_integer(os.environ, "FORGEBENCH_GATEWAY_WORKERS") or 1
            total = max(_available() // workers // 4, 2 * longest, share or 0)
        if share is None:
            share = min(max(total // 4, longest), total)
        if share < longest or total < share:
            raise ConfigurationError(
                "FORGEBENCH_GATEWAY_MAX_BODY_MEMORY must hold one client's share, "
                "and FORGEBENCH_GATEWAY_MAX_CLIENT_BODY_MEMORY the longest body"
            )
        return cls(longest, total, share)

    def admit(self, request: Request, client: str | None, *, shared: bool = False) -> None:
        """Make room for the body of an authenticated request before anything reads it.

        Without a client registry there is one client, who may use everything.
        """
        room = request.scope.get(ROOM)
        if room is None or room.memory is not None:
            return  # Checked before. A long upload authenticates twice.
        room.memory, room.client = self, client
        room.share = self.total if shared else self.share
        declared = None
        unknown = False
        for name, value in request.scope["headers"]:
            if name == b"content-length":
                declared = value
            elif name == b"transfer-encoding":
                unknown = True
        if declared is None:
            if not unknown:
                return
        else:
            length = int(declared)  # The server has checked it.
            if length > self.longest:
                raise BodyRefused(413, "Request body too large")
            room.hold(length)
            BODY_LENGTH.set(length)
        request._receive = self._counted(request._receive, room, unknown)

    def _counted(self, receive: Receive, room: Room, unknown: bool) -> Receive:
        length = 0
        loop = get_running_loop()
        began = loop.time()
        done = False

        async def counted() -> Message:
            nonlocal length, done
            if done:
                return await receive()
            try:
                async with timeout_at(began + _PATIENCE + length / _RATE):
                    message = await receive()
            except TimeoutError:
                raise BodyRefused(408, "Request body timed out") from None
            if message["type"] == "http.request":
                length += len(message.get("body", b""))
                if unknown and length:
                    if length > self.longest:
                        raise BodyRefused(413, "Request body too large")
                    if length > room.bytes:
                        # The server's buffer grows in steps too.
                        room.hold(min(2 * max(length, 32 << 10), self.longest))
                    BODY_LENGTH.set(length)
                if not message.get("more_body", False):
                    done = True
                    room.slow = loop.time() - began >= 1
            else:
                done = True
            return message

        return counted


def hold_values(request: Request, raw: bytes) -> None:
    """Count the objects that parsing ``raw`` can create, and refuse it if it nests too deep.

    Commas and brackets inside text count as well.
    """
    # Several times as fast as calls of count.
    marks = raw.translate(None, _UNMARKED)
    brackets = marks.replace(b",", b"")
    if len(brackets) > MAX_DEPTH and _too_deep(raw, brackets):
        raise ValueError("JSON nested too deep")
    room = request.scope.get(ROOM)
    if room is None or room.memory is None:
        return
    values = len(marks) - brackets.count(b"]") - brackets.count(b"}") + 1
    if values * _VALUE <= room.bytes:
        return
    if values * _VALUE > room.share:
        raise BodyRefused(413, "Request body too large")
    room.hold(len(raw), values)


def _too_deep(raw: bytes, brackets: bytes) -> bool:
    # Each round takes away the innermost level. Ordinary bodies need a few, and what
    # brackets inside text leave behind is short.
    for level in range(16):
        if len(brackets) + level <= MAX_DEPTH:
            return False
        brackets = brackets.replace(b"[]", b"").replace(b"{}", b"")
    depth = 0
    for match in _BRACKET.finditer(raw):
        mark = match[0]
        if mark in (b"[", b"{"):
            depth += 1
            if depth > MAX_DEPTH:
                return True
        elif mark in (b"]", b"}"):
            depth -= 1
    return False
