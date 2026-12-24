"""Single-host, durable virtual keys. Pass this registry to standalone.create_app.

Registration and management are synchronous operator actions. Request lookups
run off the serving loop and never cache an authorization across requests.
Use a dedicated database under a private local directory shared by workers.
"""

import asyncio
import json
import os
import sqlite3
import stat
from contextlib import closing, contextmanager
from dataclasses import dataclass
from hashlib import sha256
from pathlib import Path
from uuid import uuid4

from .client_keys import ClientAccess, registration_digest


@dataclass(frozen=True, slots=True)
class KeyInfo:
    key_id: str
    access: ClientAccess
    blocked: bool


def _grants(access: ClientAccess) -> tuple[str, str | None, int | None]:
    models = json.dumps(sorted(access.models))
    operations = None if access.operations is None else json.dumps(sorted(access.operations))
    return models, operations, access.expires_at


def _access(row: sqlite3.Row) -> ClientAccess:
    def values(raw: str) -> frozenset[str]:
        items = json.loads(raw)
        if not isinstance(items, list):
            raise ValueError("Invalid client grant")
        return frozenset(items)

    return ClientAccess(
        row["client"], values(row["models"]),
        None if row["operations"] is None else values(row["operations"]),
        row["expires"],
    )


class SQLiteClientKeys:
    def __init__(self, path: str | Path, *, create: bool = True):
        path = Path(path)
        if not path.is_absolute():
            raise ValueError("Expected an absolute client key database path")
        info = path.parent.stat()
        if info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise ValueError("Use a private client key directory (0700)")
        if create:
            try:
                fd = os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
            except FileExistsError:
                pass
            else:
                os.close(fd)
        info = path.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
            raise ValueError("Use a private regular client key file (0600)")
        self._uri = path.as_uri()
        with self._write() as db:
            if create and db.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone() is None:
                db.execute("""CREATE TABLE client_keys (
                    key_id TEXT PRIMARY KEY, digest BLOB NOT NULL UNIQUE,
                    client TEXT NOT NULL, models TEXT NOT NULL, operations TEXT,
                    expires INTEGER, blocked INTEGER NOT NULL CHECK(blocked IN (0,1))
                )""")
                db.execute("CREATE TABLE retired_keys (digest BLOB PRIMARY KEY)")
            db.execute("SELECT key_id, digest, client, models, operations, expires, blocked FROM client_keys LIMIT 0")
            db.execute("SELECT digest FROM retired_keys LIMIT 0")

    def _connect(self, mode: str) -> sqlite3.Connection:
        db = sqlite3.connect(self._uri + "?mode=" + mode, uri=True, timeout=2)
        db.row_factory = sqlite3.Row
        return db

    @contextmanager
    def _write(self):
        with closing(self._connect("rw")) as db, db:
            db.execute("BEGIN IMMEDIATE")
            yield db

    async def lookup(self, digest: bytes) -> ClientAccess | None:
        return await asyncio.to_thread(self._lookup, digest)

    def _lookup(self, digest: bytes) -> ClientAccess | None:
        with closing(self._connect("ro")) as db:
            row = db.execute(
                "SELECT client, models, operations, expires FROM client_keys WHERE digest=? AND blocked=0",
                (digest,),
            ).fetchone()
        return None if row is None else _access(row)

    async def lookup_active(self, digest: bytes) -> KeyInfo | None:
        """Read the ID and current grants for an unblocked, unexpired digest."""
        return await asyncio.to_thread(self._lookup_active, digest)

    def _lookup_active(self, digest: bytes) -> KeyInfo | None:
        with closing(self._connect("ro")) as db:
            row = db.execute(
                """SELECT key_id, client, models, operations, expires
                   FROM client_keys
                   WHERE digest=? AND blocked=0
                     AND (expires IS NULL OR expires > CAST(strftime('%s', 'now') AS INTEGER))""",
                (digest,),
            ).fetchone()
        return None if row is None else KeyInfo(row["key_id"], _access(row), blocked=False)

    @staticmethod
    def _fresh(db, digest):
        if db.execute(
            "SELECT 1 FROM client_keys WHERE digest=? UNION ALL SELECT 1 FROM retired_keys WHERE digest=?",
            (digest, digest),
        ).fetchone():
            raise ValueError("Client key already registered or retired")

    def register(self, key: str, access: ClientAccess) -> str:
        digest = registration_digest(key)
        key_id = uuid4().hex
        with self._write() as db:
            self._fresh(db, digest)
            db.execute(
                "INSERT INTO client_keys VALUES (?, ?, ?, ?, ?, ?, 0)",
                (key_id, digest, access.client_id, *_grants(access)),
            )
        return key_id

    def update(self, key_id: str, access: ClientAccess) -> bool:
        """Replace grants without reassigning identities or clearing suspension."""
        with self._write() as db:
            row = db.execute("SELECT client FROM client_keys WHERE key_id=?", (key_id,)).fetchone()
            if row is None:
                return False
            if row["client"] != access.client_id:
                raise ValueError("Cannot reassign client identity")
            db.execute(
                "UPDATE client_keys SET models=?, operations=?, expires=? WHERE key_id=?",
                (*_grants(access), key_id),
            )
            return True

    def _retire(self, *, digest=None, key_id=None, replacement=None) -> bool:
        with self._write() as db:
            if key_id is not None:
                row = db.execute("SELECT digest FROM client_keys WHERE key_id=?", (key_id,)).fetchone()
                if row is None:
                    return False
                digest = row["digest"]
            elif not db.execute("SELECT 1 FROM client_keys WHERE digest=?", (digest,)).fetchone():
                return False
            if replacement is not None:
                self._fresh(db, replacement)
                db.execute("UPDATE client_keys SET digest=? WHERE digest=?", (replacement, digest))
            else:
                db.execute("DELETE FROM client_keys WHERE digest=?", (digest,))
            db.execute("INSERT INTO retired_keys VALUES (?)", (digest,))
            return True

    def rotate(self, old_key: str, new_key: str) -> bool:
        return self._retire(digest=sha256(old_key.encode()).digest(), replacement=registration_digest(new_key))

    def rotate_id(self, key_id: str, new_key: str) -> bool:
        return self._retire(key_id=key_id, replacement=registration_digest(new_key))

    def revoke(self, key: str) -> None:
        self._retire(digest=sha256(key.encode()).digest())

    def revoke_id(self, key_id: str) -> bool:
        return self._retire(key_id=key_id)

    def set_blocked(self, key_id: str, blocked: bool) -> bool:
        with self._write() as db:
            return db.execute("UPDATE client_keys SET blocked=? WHERE key_id=?", (blocked, key_id)).rowcount == 1

    def _block_key(self, key: str, blocked: bool) -> bool:
        with self._write() as db:
            return db.execute(
                "UPDATE client_keys SET blocked=? WHERE digest=?", (blocked, sha256(key.encode()).digest())
            ).rowcount == 1

    def block(self, key: str) -> bool:
        return self._block_key(key, True)

    def unblock(self, key: str) -> bool:
        return self._block_key(key, False)

    def describe(self, key_id: str) -> KeyInfo | None:
        with closing(self._connect("ro")) as db:
            row = db.execute("SELECT * FROM client_keys WHERE key_id=?", (key_id,)).fetchone()
            return None if row is None else KeyInfo(key_id, _access(row), bool(row["blocked"]))

    def keys(self) -> list[KeyInfo]:
        with closing(self._connect("ro")) as db:
            return [
                KeyInfo(row["key_id"], _access(row), bool(row["blocked"]))
                for row in db.execute("SELECT * FROM client_keys ORDER BY client, key_id")
            ]
