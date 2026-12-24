"""Bounded response storage and cold miss coordination for direct Chat and embeddings."""

from __future__ import annotations

import asyncio
import base64
import math
import struct
from collections import OrderedDict
from collections.abc import Callable, Mapping
from dataclasses import dataclass, field
from hashlib import sha256
from threading import Lock
from time import monotonic
from typing import Generic, TypeVar

_Replay = TypeVar("_Replay")
_MAX_FLIGHTS = 256
_MAX_WAITERS = 128
_MAX_WAIT_SECONDS = 5.0


def _positive(name: str, value: int) -> None:
    if type(value) is not int or value <= 0:
        raise ValueError(f"Expected a positive integer for {name}")


def cache_mode(directives: list[str]) -> str:
    """Bypass unrecognized directives instead of ignoring a retention constraint."""
    refresh = False
    for line in directives:
        for part in line.lower().split(","):
            directive = part.strip()
            if directive in ("no-cache", "max-age=0"):
                refresh = True
            else:
                return "bypass"
    return "refresh" if refresh else "use"


_REUSE_BLOCKING_HEADERS = {
    "cache-control", "cdn-cache-control", "surrogate-control", "pragma", "expires",
    "cookie", "set-cookie", "set-cookie2", "vary", "clear-site-data", "content-range", "trailer",
}
_REQUEST_HEADERS = {
    "accept", "accept-encoding", "cache-control", "connection", "content-length",
    "content-type", "host", "user-agent",
    "x-stainless-arch", "x-stainless-async", "x-stainless-lang", "x-stainless-os",
    "x-stainless-package-version", "x-stainless-read-timeout", "x-stainless-retry-count",
    "x-stainless-raw-response",
    "x-stainless-runtime", "x-stainless-runtime-version",
}


def request_mode(headers) -> str:
    """Allow ordinary HTTP and SDK metadata, bypassing any other header."""
    if any(name not in _REQUEST_HEADERS for name in headers):
        return "bypass"
    # The buffered SDK wrapper uses this marker only for client-side response handling.
    raw_response = headers.getlist("x-stainless-raw-response")
    if raw_response and raw_response != ["true"]:
        return "bypass"
    return cache_mode(headers.getlist("cache-control"))


def reusable_headers(headers: Mapping[str, str]) -> bool:
    return all(
        type(name) is str and type(value) is str
        and name.strip().lower() not in _REUSE_BLOCKING_HEADERS
        for name, value in headers.items()
    )


def _dimension(vector, encoded: bool) -> int:
    if encoded:
        if type(vector) is not str:
            return 0
        try:
            raw = base64.b64decode(vector, validate=True)
        except ValueError:
            return 0
        if len(raw) % 4 or not all(math.isfinite(x) for x, in struct.iter_unpack("<f", raw)):
            return 0
        return len(raw) // 4
    if type(vector) is not list or not all(
        type(x) in (float, int) and -3.4028235e38 <= x <= 3.4028235e38 for x in vector
    ):
        return 0
    return len(vector)


def reusable(body: dict, answer: dict, headers: Mapping[str, str]) -> bool:
    """Only store complete vectors and verified input usage, without provider extras."""
    if any(k.lower() in ("cache-control", "pragma", "expires", "set-cookie", "vary") for k in headers):
        return False
    if answer.keys() != {"object", "model", "data", "usage"} or answer["object"] != "list":
        return False
    if answer["model"] != body["model"]:
        return False
    usage = answer["usage"]
    if type(usage) is not dict or usage.keys() != {"prompt_tokens", "total_tokens"}:
        return False
    n = usage["prompt_tokens"]
    if type(n) is not int or n < 0 or type(usage["total_tokens"]) is not int or usage["total_tokens"] != n:
        return False
    inputs = body["input"]
    count = len(inputs) if type(inputs) is list and inputs and type(inputs[0]) is not int else 1
    rows = answer["data"]
    if type(rows) is not list or len(rows) != count:
        return False
    dims = body.get("dimensions")
    for i, row in enumerate(rows):
        if (
            type(row) is not dict or row.keys() != {"index", "embedding", "object"}
            or row["object"] != "embedding" or type(row["index"]) is not int or row["index"] != i
        ):
            return False
        length = _dimension(row["embedding"], body.get("encoding_format") == "base64")
        if length == 0 or (dims is not None and length != dims):
            return False
        dims = length
    return True


@dataclass(slots=True)
class _Flight:
    """An owner token and a notification only. No response or exception is shared."""

    loop: asyncio.AbstractEventLoop
    refresh: bool
    done: asyncio.Event = field(default_factory=asyncio.Event)
    waiters: int = 0

    def wake(self) -> None:
        if self.loop is asyncio.get_running_loop():
            self.done.set()
        elif not self.loop.is_closed():
            # A cache can be shared by servers on separate event loops.
            try:
                self.loop.call_soon_threadsafe(self.done.set)
            except RuntimeError:
                pass  # The other loop closed during invalidation.


@dataclass(frozen=True, slots=True)
class _Entry:
    expires: float
    payload: bytes
    tokens: int


class BoundedResponseCache(Generic[_Replay]):
    """Bound retained response bytes and entry count independently, with a fixed TTL."""

    _kind = "Response"

    def __init__(
        self, *, max_entries: int = 256, max_bytes: int = 8_388_608, ttl_seconds: int,
        clock: Callable[[], float] = monotonic, coalesce: bool = False,
    ):
        if type(coalesce) is not bool:
            raise ValueError(f"Expected a boolean for {self._kind.lower()}_cache.coalesce")
        _positive("max_entries", max_entries)
        _positive("max_bytes", max_bytes)
        _positive("ttl_seconds", ttl_seconds)
        if ttl_seconds > 86400:
            raise ValueError(f"{self._kind} cache TTL exceeds one day")
        self._clock = clock
        self._ttl = ttl_seconds
        self._capacity = max_entries
        self._max_bytes = max_bytes
        self._items: OrderedDict[bytes, _Entry] = OrderedDict()
        self._size = 0
        self._lock = Lock()
        self.coalesce = coalesce
        self._flights: dict[bytes, _Flight] = {}
        self._flight_lock = Lock()

    @staticmethod
    def key(scope: bytes, credential: bytes, client: str, raw: bytes) -> bytes:
        # Hash variable-width fields independently to keep their boundaries exact.
        h = sha256(scope)
        h.update(credential)
        h.update(sha256(client.encode()).digest())
        h.update(raw)
        return h.digest()

    def get(self, key: bytes) -> bytes | None:
        entry = self._get_entry(key)
        return entry.payload if entry is not None else None

    def _get_entry(self, key: bytes) -> _Entry | None:
        with self._lock:
            item = self._items.get(key)
            if item is None:
                return None
            if self._clock() >= item.expires:
                self._size -= len(item.payload)
                del self._items[key]
                return None
            self._items.move_to_end(key)
            return item

    def _put(self, key: bytes, payload: bytes | None, tokens: int = 0) -> None:
        with self._lock:
            previous = self._items.pop(key, None)
            if previous is not None:
                self._size -= len(previous.payload)
            if payload is None or len(payload) > self._max_bytes:
                return
            while len(self._items) >= self._capacity or self._size + len(payload) > self._max_bytes:
                _, evicted = self._items.popitem(last=False)
                self._size -= len(evicted.payload)
            self._items[key] = _Entry(self._clock() + self._ttl, payload, tokens)
            self._size += len(payload)

    def discard(self, key: bytes) -> None:
        self._put(key, None)

    def replay(self, key: bytes) -> _Replay | None:
        raise NotImplementedError

    async def acquire(self, key: bytes, mode: str, timeout: float) -> tuple[_Replay | None, _Flight | None, float]:
        """Return a replay or permission to fill, and the remaining provider timeout.

        Wait at most once. On saturation or overlap with a refresh, send
        independently without permission to write a potentially stale value.
        """
        if mode not in ("use", "refresh"):
            return None, None, timeout
        refresh = mode == "refresh"
        if not self.coalesce:
            if refresh:
                self.discard(key)
                return None, None, timeout
            return self.replay(key), None, timeout

        loop = asyncio.get_running_loop()
        started = None
        while True:
            with self._flight_lock:
                if refresh:
                    self.discard(key)
                    previous = self._flights.pop(key, None)
                    if previous is not None:
                        previous.wake()
                elif (hit := self.replay(key)) is not None:
                    return hit, None, timeout

                flight = self._flights.get(key)
                if flight is None:
                    if len(self._flights) >= min(self._capacity, _MAX_FLIGHTS):
                        return None, None, timeout
                    owner = _Flight(loop, refresh)
                    self._flights[key] = owner
                    return None, owner, timeout
                if (
                    started is not None or flight.refresh or flight.loop is not loop
                    or flight.waiters >= _MAX_WAITERS
                ):
                    return None, None, timeout
                flight.waiters += 1
            started = monotonic()
            try:
                # Leave time for an independent send if the leader stalls.
                async with asyncio.timeout(min(_MAX_WAIT_SECONDS, timeout / 2)):
                    await flight.done.wait()
            except TimeoutError:
                pass
            finally:
                with self._flight_lock:
                    flight.waiters -= 1
            timeout -= monotonic() - started
            if timeout <= 0:
                return None, None, 0

    def _finish(self, key: bytes, owner: _Flight, publish: Callable[[], None] | None) -> None:
        """Publish only a settled, verified response from the current owner."""
        with self._flight_lock:
            if self._flights.get(key) is not owner:
                return  # A refresh already revoked this owner and woke its waiters.
            try:
                if publish is not None:
                    publish()
            finally:
                del self._flights[key]
                owner.wake()


class EmbeddingCache(BoundedResponseCache[_Entry]):
    """Process-local embedding vectors partitioned by application and client."""

    _kind = "Embedding"

    def replay(self, key: bytes) -> _Entry | None:
        return self._get_entry(key)

    def put(self, key: bytes, payload: bytes, body: dict, answer: dict, headers: Mapping[str, str]) -> None:
        allowed = len(payload) <= self._max_bytes and reusable(body, answer, headers)
        if allowed and (not self.coalesce or reusable_headers(headers)):
            self._put(key, payload, answer["usage"]["total_tokens"])
        else:
            self.discard(key)


@dataclass(slots=True)
class EmbeddingReuse:
    """One admitted request can publish only while it owns the current fill."""

    cache: EmbeddingCache
    key: bytes
    mode: str
    owner: _Flight | None = None

    async def acquire(self, timeout: float) -> tuple[_Entry | None, float]:
        hit, self.owner, remaining = await self.cache.acquire(self.key, self.mode, timeout)
        return hit, remaining

    def finish(self, publish: Callable[[], None] | None = None) -> None:
        if self.owner is not None:
            owner, self.owner = self.owner, None
            self.cache._finish(self.key, owner, publish)
