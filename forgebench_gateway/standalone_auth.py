"""Client authentication for the standalone gateway.

Both the key registry and the shared token check access to the requested
operation. Model grants depend on the request body, so handlers check them.
"""

from __future__ import annotations

from collections.abc import Set
from dataclasses import dataclass
from hashlib import sha256
from inspect import isawaitable
from secrets import compare_digest
from time import time

from fastapi import HTTPException, Request

from .gateway_core.access_policy import AccessPolicy
from .gateway_core.client_keys import ClientAccess, ClientKeys
from .providers import cost_estimate, execution, token_counter
from .standalone_discovery import DETAIL_PATHS, MODELS_PATH


# These operations need the grant of the operation they describe.
_GRANT_PATHS = {
    **dict.fromkeys(DETAIL_PATHS, MODELS_PATH),
    token_counter.PATH: execution.CHAT,
    cost_estimate.PATH: execution.CHAT,
}


def _supplied_credential(request: Request) -> str:
    header = request.headers.get("authorization", "")
    if header[:7].lower() == "bearer ":
        return header[7:]
    return request.headers.get("x-api-key", "")


def _only_credential(request: Request) -> str:
    """Return the credential if exactly one header carries one. ASGI header names are lowercase."""
    found = [item for item in request.scope["headers"] if item[0] in (b"authorization", b"x-api-key")]
    if len(found) != 1:
        return ""
    name, raw = found[0]
    value = raw.decode("latin-1")
    if name == b"x-api-key":
        return value
    return value[7:] if value[:7].lower() == "bearer " else ""


@dataclass(frozen=True, slots=True, repr=False)
class ClientKeyAuth:
    """Authenticate each request against the live client key registry."""

    keys: ClientKeys
    policy: AccessPolicy
    # Managed resources and metrics register their reserved keys after construction.
    reserved: Set[bytes]
    # Granted operations whose handlers bind stored or cached data to the caller's key.
    # Only these requests carry its digest, as request.state.credential_digest.
    digest_paths: Set[str]

    async def authenticate(self, request: Request) -> ClientAccess:
        supplied = _only_credential(request)
        if (
            not supplied
            or not supplied.isascii()
            or not supplied.isprintable()
            or " " in supplied
        ):
            raise HTTPException(401, "Invalid gateway token")
        digest = sha256(supplied.encode()).digest()
        if digest in self.reserved:
            raise HTTPException(401, "Invalid gateway token")
        try:
            access = self.keys.lookup(digest)
            if isawaitable(access):
                access = await access
        except Exception:
            raise HTTPException(503, "Gateway authentication unavailable") from None
        if not isinstance(access, ClientAccess) or (
            access.expires_at is not None and time() >= access.expires_at
        ):
            raise HTTPException(401, "Invalid gateway token")
        path = request.scope["route"].path
        path = _GRANT_PATHS.get(path, path)
        if refusal := self.policy.operation_refusal(access, path):
            raise HTTPException(403, refusal)
        if path in self.digest_paths:
            request.state.credential_digest = digest
        request.state.client_id = access.client_id
        return access


@dataclass(frozen=True, slots=True, repr=False)
class SharedTokenAuth:
    """Authenticate the single configured token. Its caller has no client identity."""

    token: bytes
    policy: AccessPolicy

    async def authenticate(self, request: Request) -> None:
        if not compare_digest(_supplied_credential(request).encode(), self.token):
            raise HTTPException(401, "Invalid gateway token")
        if refusal := self.policy.operation_refusal(None, request.scope["route"].path):
            raise HTTPException(403, refusal)
