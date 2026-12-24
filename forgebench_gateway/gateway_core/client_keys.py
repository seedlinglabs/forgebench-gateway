"""Standalone client authorization for high-entropy, randomly generated API keys."""

from collections.abc import Awaitable, Mapping
from dataclasses import dataclass
from hashlib import sha256
from threading import Lock
from time import monotonic, time
from typing import Protocol


@dataclass(frozen=True, slots=True)
class ClientAccess:
    client_id: str
    models: frozenset[str]  # Exact public aliases. An empty set grants no access.
    # Exact registered paths, including /v1/models. None preserves unrestricted
    # endpoint access. An empty set denies all operations, even model discovery.
    operations: frozenset[str] | None = None
    # Absolute Unix timestamp in whole seconds. None means no expiry.
    expires_at: int | None = None

    def __post_init__(self):
        if self.expires_at is not None and type(self.expires_at) is not int:
            raise ValueError("Expected expires_at as integer Unix seconds")
        if not isinstance(self.client_id, str) or not self.client_id.strip():
            raise ValueError("Expected a client identifier")
        if not isinstance(self.models, frozenset) or not all(
            isinstance(model, str) and model for model in self.models
        ):
            raise ValueError("Expected a frozenset of model aliases")
        if self.operations is not None and (
            not isinstance(self.operations, frozenset)
            or not all(
                isinstance(path, str) and path.startswith("/") and len(path) > 1
                for path in self.operations
            )
        ):
            raise ValueError("Expected a frozenset of gateway operation paths")


def registration_digest(key: str) -> bytes:
    if (
        not isinstance(key, str) or not key or not key.isascii()
        or not key.isprintable() or " " in key
    ):
        raise ValueError("Expected a printable ASCII key without spaces")
    return sha256(key.encode()).digest()


class ClientKeys(Protocol):
    def lookup(self, digest: bytes) -> ClientAccess | None | Awaitable[ClientAccess | None]:
        """Nonblocking lookup by SHA-256 digest. Return None for unknown/revoked keys."""
        ...


@dataclass(frozen=True, slots=True, repr=False)
class _Snapshot:
    revision: int
    expires_at: int
    deadline: float
    grants: dict[bytes, ClientAccess]


class LeasedClientKeys:
    """Serve a complete, short-lived set of grants from a trusted publisher.

    The embedding service authenticates each snapshot and binds it to this
    deployment. Publish on every worker, including a new revision to renew
    unchanged grants. Omitted keys lose access at the next lookup.
    Pass this registry directly to the gateway to recheck inference grants
    after an upload. A wrapper exposing only lookup skips that second check.
    """

    def __init__(self, *, max_age_seconds: int):
        if type(max_age_seconds) is not int or max_age_seconds <= 0:
            raise ValueError("Expected a positive lease duration in seconds")
        self._max_age = max_age_seconds
        self._snapshot: _Snapshot | None = None
        self._write_lock = Lock()

    def publish(self, grants: Mapping[bytes, ClientAccess], *, revision: int, issued_at: int) -> bool:
        """Replace grants by digest. The lease starts at the publisher's Unix timestamp in seconds."""
        if type(revision) is not int or revision < 0 or type(issued_at) is not int or issued_at < 0:
            raise ValueError("Expected a nonnegative revision and issue time in whole seconds")
        if not isinstance(grants, Mapping):
            raise ValueError("Expected a mapping of client grants")
        entries = dict(grants)
        if any(
            type(digest) is not bytes or len(digest) != 32 or not isinstance(access, ClientAccess)
            for digest, access in entries.items()
        ):
            raise ValueError("Expected SHA-256 digests and client access records")
        if any(access.operations is None for access in entries.values()):
            raise ValueError("Leased grants require explicit operations")
        with self._write_lock:
            if self._snapshot is not None and revision <= self._snapshot.revision:
                return False
            started = monotonic()
            now = time()
            if issued_at > now:
                raise ValueError("Grant issue time is in the future")
            expires_at = issued_at + self._max_age
            deadline = started + (expires_at - now)
            self._snapshot = _Snapshot(revision, expires_at, deadline, entries)
        return True

    def lookup(self, digest: bytes) -> ClientAccess | None:
        snapshot = self._snapshot
        if snapshot is None or monotonic() >= snapshot.deadline or time() >= snapshot.expires_at:
            raise RuntimeError("No current client grants")
        return snapshot.grants.get(digest)


@dataclass(frozen=True, slots=True)
class _Entry:
    access: ClientAccess
    blocked: bool = False


class MemoryClientKeys:
    """Process-local registry. Revocation affects subsequent requests in this worker."""

    def __init__(self):
        self._keys: dict[bytes, _Entry] = {}
        self._retired: set[bytes] = set()
        self._write_lock = Lock()

    def register(self, key: str, access: ClientAccess) -> None:
        digest = registration_digest(key)
        with self._write_lock:
            if digest in self._keys or digest in self._retired:
                raise ValueError("Client key already registered or retired")
            self._keys[digest] = _Entry(access)

    def revoke(self, key: str) -> None:
        digest = sha256(key.encode()).digest()
        with self._write_lock:
            if digest in self._keys:
                self._retired.add(digest)
                del self._keys[digest]

    def rotate(self, old_key: str, new_key: str) -> bool:
        """Move a registration to a fresh key. Return False for an absent source."""
        new_digest = registration_digest(new_key)
        old_digest = sha256(old_key.encode()).digest()
        with self._write_lock:
            entry = self._keys.get(old_digest)
            if entry is None:
                return False
            if new_digest in self._keys or new_digest in self._retired:
                raise ValueError("Replacement client key already used")

            # Publish the move at once so lock-free readers see one complete mapping.
            updated = self._keys.copy()
            updated[new_digest] = entry
            del updated[old_digest]
            self._retired.add(old_digest)
            self._keys = updated
            return True

    def lookup(self, digest: bytes) -> ClientAccess | None:
        entry = self._keys.get(digest)
        return None if entry is None or entry.blocked else entry.access

    def block(self, key: str) -> bool:
        """Suspend a registered key without changing its grants or expiry."""
        return self._set_blocked(key, True)

    def unblock(self, key: str) -> bool:
        """Restore a suspended key. Unknown or revoked keys return False."""
        return self._set_blocked(key, False)

    def _set_blocked(self, key: str, blocked: bool) -> bool:
        digest = sha256(key.encode()).digest()
        with self._write_lock:
            entry = self._keys.get(digest)
            if entry is None:
                return False
            self._keys[digest] = _Entry(entry.access, blocked)
            return True
