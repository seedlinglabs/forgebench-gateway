"""Private single-host resources bound to a pinned ledger and an active key generation."""

import json
import sqlite3
from contextlib import closing, contextmanager
from hashlib import sha256
from pathlib import Path

from .client_keys import ClientAccess
from .sqlite_budget import _check_ledger
from .sqlite_client_keys import SQLiteClientKeys


class Unavailable(Exception):
    """An absent, inaccessible, expired or concurrently deleted handle."""


def fingerprint(*fields: str) -> str:
    return sha256(json.dumps(fields, separators=(",", ":")).encode()).hexdigest()


class ResourceAuthority:
    """Use the same identity for reads, admission, dispatch, and the final response."""

    def __init__(self, registry: SQLiteClientKeys, admit, membership, team_grants: bool, key: str):
        self._registry = registry
        self._admit = admit
        self._membership = dict(membership)
        self._grants = dict(membership) if team_grants else {}
        self.credential_digest = sha256(key.encode()).digest()

    def bind(self, registry, admit, membership, provider_keys):
        if registry is not self._registry or admit is not self._admit or membership != self._grants:
            raise ValueError("Resources require the original managed admission policy")
        if self.credential_digest in provider_keys:
            raise ValueError("Resources require a separate encryption key")

    async def owner(self, digest: bytes, access: ClientAccess) -> str:
        if digest == self.credential_digest:
            raise Unavailable
        info = await self._registry.lookup_active(digest)
        if not info or info.access != access:
            raise Unavailable
        return fingerprint(info.key_id, digest.hex(), access.client_id,
                           self._membership.get(access.client_id, ""))


class EncryptedLedger:
    """Resource-specific tables and key proofs share the spend database's identity."""

    _proof_sql: str
    _proof_error: str

    def __init__(self, path: Path, ledger_id: str, key: str):
        from cryptography.fernet import Fernet

        self._uri = path.as_uri() + "?mode=rw"
        self._ledger = ledger_id
        self._cipher = Fernet(key)

    def _verify(self, db):
        from cryptography.fernet import InvalidToken

        row = db.execute(self._proof_sql).fetchone()
        try:
            if row and self._cipher.decrypt(row[0]) == self._ledger.encode():
                return
        except InvalidToken:
            pass
        raise ValueError(self._proof_error)

    @contextmanager
    def _transaction(self, *, write=False, initialize=False):
        with closing(sqlite3.connect(self._uri, uri=True, timeout=2)) as db, db:
            db.execute("PRAGMA trusted_schema = OFF")
            db.execute("PRAGMA synchronous = FULL")
            db.execute("BEGIN IMMEDIATE" if write else "BEGIN")
            _check_ledger(db, self._ledger)
            if not initialize:
                self._verify(db)
            yield db
