"""Keep the client grants of ForgeBench gateways current. Standard library only, Python 3.11 or later.

    publisher = Publisher([Gateway("unix:/run/fb/grants.sock")], read=read_all, lease_seconds=30)
    publisher.sync()                                    # everyone gets a full snapshot
    publisher.send(Change(base=41, revision=42, revoke=[digest]))
    report = publisher.wait(42, timeout=60)             # report.done: no gateway accepts the key

Rules for the caller:

- One counter in the database numbers everything. The transaction that changes a grant adds 1 to it,
  and so does each renewal. `read()` returns every grant and the counter from one transaction.
- `Change.base` is the counter before that addition, never a number that this process remembers.
  A second publisher then costs snapshots, but can neither undo nor hide a revocation.
- Send a `Change` for each number in order, or call `sync()`. An empty `Change` renews the lease.
  Do one of them at least every third of `lease_seconds`.
- Calls block for up to `patience`. In an async service use `asyncio.to_thread`.
"""

from __future__ import annotations

import http.client
import json
import socket
import ssl
import threading
import time
from collections.abc import Callable, Iterable, Sequence
from concurrent.futures import ThreadPoolExecutor, wait as _wait_for
from dataclasses import dataclass, field
from hashlib import sha256
from typing import Any
from urllib.parse import urlsplit

__all__ = [
    "Change", "FeedError", "Gateway", "Grant", "Publisher", "Report", "Snapshot", "Status", "digest_of",
]


_PIECE = 256 << 10


class FeedError(Exception):
    """A gateway did not take a message. `code` is its reason, or "unreachable"."""

    def __init__(self, code: str, message: str, *, snapshot_needed: bool = False) -> None:
        super().__init__(f"{code}: {message}")
        self.code = code
        self.snapshot_needed = snapshot_needed


def digest_of(key: str) -> str:
    """The digest that stands for a client key. The key itself never leaves this process."""
    if not key or not all("!" <= char <= "~" for char in key):
        raise ValueError("Expected a printable ASCII key without spaces")
    return sha256(key.encode()).hexdigest()


@dataclass(frozen=True, slots=True)
class Grant:
    digest: str
    client_id: str
    models: Sequence[str]
    operations: Sequence[str]
    expires_at: int | None = None

    def as_json(self) -> dict[str, Any]:
        for names in (self.models, self.operations):
            if isinstance(names, str):
                raise ValueError("Expected a list of names, not one string")
        return {
            "digest": self.digest, "client_id": self.client_id, "models": list(self.models),
            "operations": list(self.operations), "expires_at": self.expires_at,
        }


@dataclass(frozen=True, slots=True)
class Snapshot:
    """Every grant, as one database transaction saw them. The publisher adds the time."""

    revision: int
    grants: Iterable[Grant]


@dataclass(frozen=True, slots=True)
class Change:
    """What differs between two revisions. `issued_at` is when the database was read."""

    base: int
    revision: int
    add: Sequence[Grant] = ()
    change: Sequence[Grant] = ()
    revoke: Sequence[str] = ()
    issued_at: int = field(default_factory=lambda: int(time.time()))

    def encode(self) -> bytes:
        body: dict[str, Any] = {"base": self.base, "revision": self.revision, "issued_at": self.issued_at}
        for name, grants in (("add", self.add), ("change", self.change)):
            if grants:
                body[name] = [grant.as_json() for grant in grants]
        if self.revoke:
            body["revoke"] = list(self.revoke)
        return json.dumps(body).encode()


@dataclass(frozen=True, slots=True)
class Status:
    """What a gateway says about itself."""

    state: str
    revision: int | None
    fresh: bool
    count: int
    age_seconds: float | None
    lease_seconds: int


@dataclass(frozen=True, slots=True)
class Report:
    """Where a revision has arrived. Names are the addresses of the gateways."""

    revision: int
    confirmed: tuple[str, ...]
    """Answered that every later request sees this revision."""
    lapsed: tuple[str, ...]
    """Not confirmed, but every lease from before this revision has ended. They refuse everything."""
    waiting: dict[str, str]
    """May still accept what this revision revokes, and why it is not known."""

    @property
    def done(self) -> bool:
        return not self.waiting


class _UnixConnection(http.client.HTTPConnection):
    def __init__(self, path: str, timeout: float) -> None:
        super().__init__("localhost", timeout=timeout)
        self._path = path

    def connect(self) -> None:
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self._path)


class Gateway:
    """The feed of one gateway: `unix:/path`, `https://host:port` or `http://127.0.0.1:port`.

    Plain HTTP sends the token to whoever has the port. While the gateway is down, that can be any
    local user, and the token lets its owner grant every model. So it needs `plain_loopback=True`,
    for hosts and containers where no other user runs anything.
    """

    def __init__(
        self, address: str, *, token: str | None = None, tls: ssl.SSLContext | None = None, timeout: float = 5.0,
        plain_loopback: bool = False,
    ) -> None:
        self.address = address
        self._token = token
        self._tls = tls
        self._timeout = timeout
        parts = urlsplit(address)
        self._unix = address.removeprefix("unix:") if address.startswith("unix:/") else None
        if self._unix is None:
            if parts.scheme not in ("http", "https") or not parts.hostname or not parts.port:
                raise ValueError("Expected unix:/path, http://127.0.0.1:port or https://host:port")
            if parts.scheme == "http" and parts.hostname not in ("127.0.0.1", "::1"):
                raise ValueError("Use https outside loopback")
            if parts.scheme == "http" and not plain_loopback:
                raise ValueError("Use unix: or https, or set plain_loopback if no other user is on this host")
            if not token:
                raise ValueError("A gateway on an address needs its token")
        self._host, self._port, self._scheme = parts.hostname or "", parts.port or 0, parts.scheme

    def __repr__(self) -> str:
        return f"Gateway({self.address!r})"

    def _connection(self) -> http.client.HTTPConnection:
        if self._unix is not None:
            return _UnixConnection(self._unix, self._timeout)
        if self._scheme == "https":
            context = self._tls or ssl.create_default_context()
            return http.client.HTTPSConnection(self._host, self._port, timeout=self._timeout, context=context)
        return http.client.HTTPConnection(self._host, self._port, timeout=self._timeout)

    def ask(self, method: str, state: str | None = None, body: bytes | None = None) -> dict[str, Any]:
        """One request. A `FeedError` with "unreachable" leaves open whether it was applied."""
        headers = {"content-type": "application/json"}
        if self._token:
            headers["authorization"] = f"Bearer {self._token}"
        if state is not None:
            headers["if-match"] = f'"{state}"'
        connection = self._connection()
        try:
            try:
                if body is None:
                    connection.request(method, "/v1/grants", headers=headers)
                else:
                    # In pieces, because a socket's timeout covers a whole `sendall`.
                    headers["content-length"] = str(len(body))
                    view = memoryview(body)
                    pieces = (view[at : at + _PIECE] for at in range(0, len(view), _PIECE))
                    connection.request(method, "/v1/grants", body=pieces, headers=headers)
            except (BrokenPipeError, ConnectionResetError):
                pass  # It may have refused before the end of the body. Read what it said.
            response = connection.getresponse()
            status, answer = response.status, json.loads(response.read())
        except (OSError, http.client.HTTPException, ValueError) as error:
            raise FeedError("unreachable", type(error).__name__) from error
        finally:
            connection.close()
        if not isinstance(answer, dict):
            raise FeedError("unreachable", "unexpected answer")
        if status != 200:
            needed = answer.get("snapshot_needed") is True
            raise FeedError(str(answer.get("error")), str(answer.get("message", status)), snapshot_needed=needed)
        return answer

    def status(self) -> Status:
        return _status(self.ask("GET"))


def _status(answer: dict[str, Any]) -> Status:
    try:
        return Status(**{name: answer[name] for name in Status.__slots__})
    except KeyError as error:
        raise FeedError("unreachable", "unexpected answer") from error


class _Peer:
    """One gateway and what this publisher knows about it."""

    def __init__(self, gateway: Gateway, now: float) -> None:
        self.gateway = gateway
        self.lock = threading.Lock()
        self.status: Status | None = None
        self.error = "nothing sent yet"
        # The longest lease it has ever named. It counts even if this publisher expected a shorter one.
        self.lease = 0
        # When messages went out, by revision. An earlier publisher may have sent anything until now.
        self.sent: list[tuple[int, float]] = [(-1, now)]

    def leased_until(self, revision: int, lease: float) -> float:
        """The latest end of a lease on grants from before `revision`."""
        return max((at for sent, at in self.sent if sent < revision), default=float("-inf")) + lease


@dataclass(slots=True)
class _Text:
    """A snapshot as it is sent, and when its read began."""

    begun: float
    revision: int
    body: bytes


class Publisher:
    """Sends the same grants to every gateway and knows which of them have a revision.

    `margin` covers clocks that differ. Keep it above the largest difference between hosts.
    `patience` is how long one call waits for slow gateways. It goes on without them, so one that
    hangs can't let the leases of the others end.
    """

    def __init__(
        self, gateways: Sequence[Gateway], read: Callable[[], Snapshot], *, lease_seconds: int,
        margin: float = 2.0, patience: float = 3.0,
    ) -> None:
        if len({gateway.address for gateway in gateways}) != len(gateways):
            raise ValueError("Each gateway needs its own address")
        now = time.monotonic()
        self._peers = [_Peer(gateway, now) for gateway in gateways]
        self._read = read
        self._lease = lease_seconds
        self._margin = margin
        self._patience = patience
        self._newest = -1
        self._newest_lock = threading.Lock()
        self._text: _Text | None = None
        self._text_lock = threading.Lock()
        # One thread that works for each gateway, and one that finds it at work.
        self._pool = ThreadPoolExecutor(2 * len(self._peers) + 1, thread_name_prefix="grant-feed")

    def close(self) -> None:
        self._pool.shutdown(wait=False, cancel_futures=True)

    def __enter__(self) -> Publisher:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def send(self, change: Change) -> Report:
        """Send a change to all. Whoever is not exactly at its base gets a snapshot instead."""
        self._note(change.revision)
        self._all(self._peers, change, change.revision, self._patience)
        return self.report(change.revision)

    def sync(self) -> Report:
        """Bring all to what the database holds now."""
        self._all(self._peers, None, self._newest, self._patience)
        return self.report(self._newest)

    def wait(self, revision: int, timeout: float) -> Report:
        """Try until every gateway has `revision` or certainly no lease from before it.

        `report.done` is the confirmation of a revocation. If it is false after `timeout`, the
        gateways in `report.waiting` may still accept the key.
        """
        self._note(revision)
        end = time.monotonic() + timeout
        pause = 0.05
        while True:
            report = self.report(revision)
            left = end - time.monotonic()
            if report.done or left <= 0:
                return report
            late = [peer for peer in self._peers if peer.gateway.address in report.waiting]
            self._all(late, None, revision, min(self._patience, left))
            if not self.report(revision).done:
                time.sleep(max(0.0, min(pause, end - time.monotonic())))
                pause = min(pause * 2, 1.0)

    def report(self, revision: int) -> Report:
        """What is known now, without asking anyone."""
        confirmed, lapsed, waiting = [], [], {}
        for peer in self._peers:
            address, status = peer.gateway.address, peer.status
            if status is not None and status.revision is not None and status.revision >= revision:
                confirmed.append(address)
            elif time.monotonic() >= peer.leased_until(revision, max(self._lease, peer.lease) + self._margin):
                lapsed.append(address)
            else:
                waiting[address] = peer.error or "behind"
        return Report(revision, tuple(confirmed), tuple(lapsed), waiting)

    def _note(self, revision: int) -> None:
        with self._newest_lock:
            self._newest = max(self._newest, revision)

    def _all(self, peers: Sequence[_Peer], change: Change | None, target: int, patience: float) -> None:
        _wait_for([self._pool.submit(self._deliver, peer, change, target) for peer in peers], patience)
        with self._text_lock:
            self._text = None

    def _deliver(self, peer: _Peer, change: Change | None, target: int) -> None:
        if not peer.lock.acquire(blocking=False):
            peer.error = "still busy with an earlier message"
            return
        try:
            self._try(peer, change, target)
            peer.error = ""
        except FeedError as error:
            peer.error = str(error)
        except Exception as error:  # `read` failed. Its text could hold anything.
            peer.error = f"read failed: {type(error).__name__}"
        finally:
            peer.lock.release()

    def _try(self, peer: _Peer, change: Change | None, target: int) -> None:
        if change is not None and peer.status is not None and peer.status.revision == change.base:
            body = change.encode()
            for _ in range(2):  # The gateway knows an exact repeat, so a lost answer does no harm.
                try:
                    return self._put(peer, "PATCH", change.revision, body)
                except FeedError as error:
                    if error.code not in ("unreachable", "busy"):
                        break
        for attempt in range(4):
            # In this order: the state from before the read shows that nothing was applied meanwhile.
            status = peer.status = self._checked(peer, peer.gateway.status())
            text = self._snapshot(time.monotonic())
            if text.revision < max(target, status.revision or 0):
                raise FeedError("stale_read", "The database read is older than what is known already")
            if text.revision == status.revision:
                return  # It has exactly this. A new lease needs a new revision.
            try:
                return self._put(peer, "PUT", text.revision, text.body)
            except FeedError as error:
                again = error.snapshot_needed or error.code in ("busy", "future")
                # Without an answer it may have been applied. The next status tells.
                if attempt == 3 or not (again or error.code == "unreachable" and attempt == 0):
                    raise
                if error.code in ("busy", "future"):
                    time.sleep(0.4)  # This clock is slightly ahead, or two uploads are running.

    def _snapshot(self, after: float) -> _Text:
        """A snapshot whose read began later than `after`. Gateways share one where they can."""
        with self._text_lock:
            if self._text is None or self._text.begun <= after:
                begun, issued_at = time.monotonic(), int(time.time())
                snapshot = self._read()
                head = json.dumps({"revision": snapshot.revision, "issued_at": issued_at})[:-1]
                grants = b",".join(json.dumps(grant.as_json()).encode() for grant in snapshot.grants)
                self._text = _Text(begun, snapshot.revision, head.encode() + b', "grants": [' + grants + b"]}")
            return self._text

    def _put(self, peer: _Peer, method: str, revision: int, body: bytes) -> None:
        # Noted before it goes out, because it can start a lease even if no answer comes. Under the
        # lock, so that nothing older leaves once a report has counted what left before.
        with self._newest_lock:
            if revision < self._newest:
                raise FeedError("stale_read", "A newer revision is known", snapshot_needed=True)
            self._newest = revision
            now = time.monotonic()
            oldest = now - max(self._lease, peer.lease) - self._margin
            peer.sent = [entry for entry in peer.sent if entry[1] > oldest] + [(revision, now)]
        assert peer.status is not None
        peer.status = self._checked(peer, _status(peer.gateway.ask(method, peer.status.state, body)))

    def _checked(self, peer: _Peer, status: Status) -> Status:
        peer.lease = max(peer.lease, status.lease_seconds)
        if status.lease_seconds > self._lease:
            raise FeedError("lease", f"The gateway uses a lease of {status.lease_seconds} seconds")
        return status
