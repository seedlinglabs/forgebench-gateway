"""Standalone idempotency for one process and one event loop.

Methods never yield. Restarts forget all keys. Callers check duplicate headers,
supply the caller scope and fingerprint, and settle each claim once.
"""

from __future__ import annotations

import time
from collections import OrderedDict, deque
from dataclasses import dataclass
from hashlib import sha256
from typing import Callable, Optional

_MARKER_TTL = 24 * 3600
_REPLAY_TTL = 3600
_MAX_BODY = 256 * 1024
_Key = tuple[bytes, bytes]


class Conflict(Exception):
    def __init__(self, status: int, code: str, message: str) -> None:
        super().__init__(message)
        self.status = status
        self.code = code
        self.message = message


@dataclass(frozen=True)
class Replay:
    status: int
    body: bytes
    media_type: str


@dataclass
class _Marker:
    fingerprint: bytes
    owner: Optional[object]
    completed: bool = False


@dataclass(frozen=True)
class Claim:
    _store: LocalIdempotencyStore
    _key: _Key
    _token: object

    def release(self) -> None:
        """Allow retry when no work could have been billed."""
        self._store._settle(self, release=True)

    def complete(self, status: int, body: bytes, media_type: str) -> None:
        self._store._settle(self, response=Replay(status, body, media_type))

    def complete_stream(self) -> None:
        self._store._settle(self, streamed=True)

    def uncertain(self) -> None:
        """Keep an in-flight refusal for another day if dispatch is uncertain."""
        self._store._settle(self)


def _identity(scope: str, key: str, fingerprint: str) -> tuple[_Key, bytes]:
    key = key.strip(" \t")
    if not key or len(key) > 128 or not (key.isascii() and key.isprintable()):
        raise Conflict(
            400, "invalid_idempotency_key",
            "Idempotency-Key must be one header of 1 to 128 printable ASCII characters.",
        )
    identity = (sha256(scope.encode()).digest(), sha256(key.encode()).digest())
    digest = sha256(fingerprint.encode()).digest()
    return identity, digest


def _check_existing(same: bool, completed: bool, replay: Replay | None) -> Replay:
    if not same:
        raise Conflict(409, "idempotency_key_reused", "This Idempotency-Key was used with a different request body.")
    if not completed:
        raise Conflict(409, "idempotency_key_in_flight", "A request with this Idempotency-Key is still in progress.")
    if replay is None:
        raise Conflict(409, "idempotency_key_completed",
                       "A request with this Idempotency-Key already completed and its response is no longer available.")
    return replay


class LocalIdempotencyStore:
    def __init__(
        self, *, max_entries: int = 10_000, max_replay_bytes: int = 32 * 1024 * 1024,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        if max_entries < 1 or max_replay_bytes < 0:
            raise ValueError("Expected positive marker capacity and nonnegative byte capacity")
        self._clock = clock
        self._max_entries = max_entries
        self._max_replay_bytes = max_replay_bytes
        self._replay_bytes = 0
        self._markers: dict[_Key, _Marker] = {}
        self._expiry: deque[tuple[float, _Key]] = deque()
        self._responses: OrderedDict[_Key, tuple[float, Replay]] = OrderedDict()

    def _expire(self, now: float) -> None:
        # Fixed lifetimes keep both queues ordered by deadline. Responses
        # always expire before their markers. Releases leave no stale timers.
        while self._responses and next(iter(self._responses.values()))[0] <= now:
            _, (_, response) = self._responses.popitem(last=False)
            self._replay_bytes -= len(response.body)
        while self._expiry and self._expiry[0][0] <= now:
            _, key = self._expiry.popleft()
            del self._markers[key]

    def claim(self, scope: str, key: str, fingerprint: str) -> Claim | Replay:
        identity, digest = _identity(scope, key, fingerprint)
        now = self._clock()
        self._expire(now)
        marker = self._markers.get(identity)
        if marker is not None:
            stored = self._responses.get(identity)
            return _check_existing(marker.fingerprint == digest, marker.completed, stored[1] if stored else None)
        if len(self._markers) >= self._max_entries:
            raise Conflict(503, "idempotency_unavailable", "Idempotency key store is full. Nothing was sent.")
        token = object()
        self._markers[identity] = _Marker(digest, token)
        return Claim(self, identity, token)

    def _settle(self, claim: Claim, *, release: bool = False, streamed: bool = False, response: Optional[Replay] = None) -> None:
        now = self._clock()
        self._expire(now)
        key = claim._key
        marker = self._markers.get(key)
        if marker is None or marker.owner is not claim._token:
            return
        if release:
            del self._markers[key]
            return
        marker.owner = None
        # Only settled claims expire. An active owner must never race a duplicate.
        self._expiry.append((now + _MARKER_TTL, key))
        marker.completed = streamed or response is not None
        if response is None:
            return
        size = len(response.body)
        # Keep the marker even if the answer cannot fit. Bound metadata too.
        if (size <= _MAX_BODY and self._replay_bytes + size <= self._max_replay_bytes
                and len(response.media_type) <= 1024):
            self._responses[key] = (now + _REPLAY_TTL, response)
            self._replay_bytes += size
