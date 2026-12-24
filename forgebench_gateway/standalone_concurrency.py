"""Reserve client and team capacity together for the lifetime of a request."""

import logging
from collections.abc import Awaitable, Callable, Mapping
from functools import partial
from pathlib import Path
from threading import BoundedSemaphore

import anyio

from .gateway_core.client_keys import ClientAccess
from .gateway_core.errors import GatewayError, LimitExceeded
from .gateway_core.file_slots import FileSlots, bind_slot_policy
from .gateway_core.valkey_slots import ValkeySlots

logger = logging.getLogger(f"{__package__}.standalone")


def _acquire_slot(limit: BoundedSemaphore | FileSlots | None) -> Callable[[], None]:
    if limit is None:
        raise GatewayError(403, "Gateway concurrency limit unavailable")
    if isinstance(limit, FileSlots):
        try:
            release = limit.try_acquire()
        except OSError:
            raise GatewayError(503, "Gateway concurrency unavailable") from None
        if release is not None:
            return release
    elif limit.acquire(blocking=False):
        return limit.release
    raise LimitExceeded("Gateway concurrency limit exceeded")


def _release_both(team: Callable[[], None], client: Callable[[], None]) -> None:
    try:
        team()
    finally:
        client()


class ConcurrencyLimits:
    """The client and team caps of one gateway.

    A missing cap leaves that dimension unrestricted. An empty mapping denies
    every client.
    """

    def __init__(
        self,
        *,
        clients: Mapping[str, int] | None,
        teams: Mapping[str, int] | None,
        membership: dict[str, str],
        directory: str | Path | None,
        store: ValkeySlots | None,
    ):
        self._directory = directory
        self._store = store
        self._membership = membership
        self._clients = self._slots(clients) if clients is not None else None
        self._teams = None
        self._member_teams = None
        if teams is not None:
            self._teams = self._slots(teams, team=True)
            self._member_teams = {}
            for client_id, team in membership.items():
                if team not in self._teams:
                    raise ValueError("Unknown concurrency team")
                self._member_teams[client_id] = self._teams[team]

    def _slots(self, caps: Mapping[str, int], *, team: bool = False) -> dict:
        """Map each ID to its local slots, or to the (ID, cap) pair a shared store expects."""
        result = {}
        for name, count in caps.items():
            if not isinstance(name, str) or not name.strip():
                raise ValueError("Expected a nonempty concurrency identifier")
            if type(count) is not int or count <= 0:
                raise ValueError("Concurrency must be a positive integer")
            if self._store is not None:
                if count >= 2**32:
                    raise ValueError("Concurrency limit out of range")
                result[name] = (name, count)
            elif self._directory is None:
                result[name] = BoundedSemaphore(count)
            else:
                result[name] = FileSlots(Path(self._directory), name, count, team=team)
        return result

    def bind_policy(self) -> None:
        """Pin the caps and membership that every worker or replica must share.

        Separate from construction because a directory keeps the policy. Call it
        only once the rest of the gateway configuration has been accepted.
        """
        if self._directory is not None:
            bind_slot_policy(Path(self._directory), self._clients, self._teams, self._membership)
        if self._store is not None:
            self._store = self._store.for_policy(self._clients, self._teams, self._membership)

    async def acquire(self, access: ClientAccess | None) -> Callable[[], Awaitable[None]] | None:
        """Return one release callback for all configured caps, or None if uncapped."""
        if self._clients is None and self._member_teams is None:
            return None
        if access is None:
            raise GatewayError(403, "Gateway concurrency limit unavailable")
        if self._store is not None:
            return await self._acquire_shared(access, self._store)
        release = self._acquire_local(access)

        async def release_local():
            release()

        return release_local

    def _acquire_local(self, access: ClientAccess) -> Callable[[], None]:
        release = None
        if self._clients is not None:
            release = _acquire_slot(self._clients.get(access.client_id))
        if self._member_teams is None:
            assert release is not None
            return release
        try:
            team = _acquire_slot(self._member_teams.get(access.client_id))
        except BaseException:
            if release is not None:
                release()
            raise
        return team if release is None else partial(_release_both, team, release)

    async def _acquire_shared(self, access: ClientAccess, store: ValkeySlots) -> Callable[[], Awaitable[None]]:
        client = self._clients.get(access.client_id) if self._clients is not None else None
        team = self._member_teams.get(access.client_id) if self._member_teams is not None else None
        if (self._clients is not None and client is None) or (self._member_teams is not None and team is None):
            raise GatewayError(403, "Gateway concurrency limit unavailable")
        ticket = await store.acquire(client=client, team=team)
        if ticket is None:
            raise LimitExceeded("Gateway concurrency limit exceeded")

        async def release_shared():
            # Do not replace a completed response or mask a disconnect if a
            # lost release reply leaves this ticket for offline reconciliation.
            with anyio.CancelScope(shield=True):
                try:
                    await store.release(ticket)
                except GatewayError:
                    logger.error("Concurrency release failed. Reconcile pending tickets.")

        return release_shared
