"""Opt-in replay for standalone workers sharing one private local database.

Use a dedicated absolute path under a directory owned by the service (0700).
Responses are plaintext. Do not share the database across deployments or use
network storage. Never replace or delete the file while workers are running.
A crash may leave an active claim indefinitely. Stop all workers and reconcile
the provider and billing records before removing any confirmed unsent claim.
"""

from __future__ import annotations

import asyncio
import logging
import os
import secrets
import sqlite3
import stat
import time
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path
from tempfile import NamedTemporaryFile
from typing import Callable

import anyio

from .idempotency import (
    _MARKER_TTL, _MAX_BODY, _REPLAY_TTL, _Key, _check_existing, _identity, Conflict, Replay,
)


class StorageError(Exception):
    """The durable outcome could not be confirmed."""


@dataclass(frozen=True, slots=True)
class SQLiteClaim:
    store: SQLiteIdempotencyStore
    key: _Key
    owner: bytes

    async def release(self):
        await self.store._run(self.store._finish, self, "release", None)

    async def complete_stream(self):
        await self.store._run(self.store._finish, self, "stream", None)

    async def uncertain(self):
        await self.store._run(self.store._finish, self, "uncertain", None)

    async def complete(self, status: int, body: bytes, media_type: str):
        await self.store._run(self.store._finish, self, "complete", Replay(status, body, media_type))


class SQLiteIdempotencyStore:
    def __init__(
        self, path: str | Path, *, max_entries: int = 10_000,
        max_replay_bytes: int = 32 * 1024 * 1024, clock: Callable[[], float] = time.time,
    ):
        self.path = Path(path)
        if not self.path.is_absolute():
            raise ValueError("Expected an absolute local database path")
        if not (1 <= max_entries < 2**63 and 0 <= max_replay_bytes < 2**63):
            raise ValueError("Invalid replay capacity")
        self.capacity = (max_entries, max_replay_bytes)
        self.clock = clock

    async def claim(self, scope: str, key: str, fingerprint: str) -> SQLiteClaim | Replay:
        identity, digest = _identity(scope, key, fingerprint)
        return await self._run(self._claim, identity, digest)

    async def _run(self, operation, *args):
        worker = asyncio.create_task(asyncio.to_thread(self._transaction, operation, args))
        try:
            return await asyncio.shield(worker)
        except asyncio.CancelledError:
            # A worker can commit even after its caller disconnects. Drain first,
            # releasing only a new claim that never reached its caller.
            with anyio.CancelScope(shield=True):
                while not worker.done():
                    try:
                        await asyncio.shield(worker)
                    except asyncio.CancelledError:
                        continue
                    except Exception:
                        break
                if not worker.cancelled():
                    try:
                        result = worker.result()
                        if isinstance(result, SQLiteClaim):
                            await result.release()
                    except Conflict:
                        pass  # No new owner to release.
                    except Exception:
                        logging.getLogger(__name__).error(
                            "Cancelled replay write failed. Reconcile the active claim."
                        )
            raise

    def _transaction(self, operation, args):
        try:
            directory = self.path.parent.stat()
            if directory.st_uid != os.geteuid() or directory.st_mode & 0o077:
                raise StorageError("Use a private database directory")
            # Never open/close a second descriptor to an existing SQLite
            # file here. Closing it can release another thread's POSIX locks.
            try:
                info = self.path.lstat()
            except FileNotFoundError:
                if operation != self._claim:
                    raise
                with NamedTemporaryFile(dir=self.path.parent, delete=False) as tmp:
                    pass
                try:
                    os.link(tmp.name, self.path)
                except FileExistsError:
                    pass  # Another worker published its closed file first.
                finally:
                    os.unlink(tmp.name)
                info = self.path.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_mode & 0o077 or info.st_uid != os.geteuid():
                raise StorageError("Use a private regular file")
            with closing(sqlite3.connect(self.path.as_uri() + "?mode=rw", uri=True, timeout=5)) as db, db:
                # FULL can undo a confirmed commit in a power failure. A lost
                # claim would let a retry reach the provider a second time.
                db.execute("PRAGMA synchronous = EXTRA")
                db.execute("BEGIN IMMEDIATE")
                if operation == self._claim and not db.execute("PRAGMA user_version").fetchone()[0]:
                    self._initialize(db)
                if db.execute("SELECT entries, bytes FROM replay_config WHERE id=1").fetchone() != self.capacity:
                    raise StorageError("Replay capacity differs from persisted configuration")
                now = self.clock()
                db.execute("DELETE FROM replay WHERE expires <= ?", (now,))
                db.execute("UPDATE replay SET body=NULL, replay_until=NULL WHERE replay_until <= ?", (now,))
                try:
                    return operation(db, now, *args)
                except Conflict:
                    # Expected claim refusals have made no changes other than
                    # expiry. Keep that cleanup even on a repeated conflict.
                    if operation == self._claim:
                        db.commit()
                    raise
        except (OSError, sqlite3.Error) as exc:
            raise StorageError("Replay storage unavailable") from exc

    def _initialize(self, db):
        db.execute("""CREATE TABLE replay_config(
            id INTEGER PRIMARY KEY, entries INTEGER, bytes INTEGER,
            occupied INTEGER DEFAULT 0, used INTEGER DEFAULT 0)""")
        db.execute("INSERT INTO replay_config(id,entries,bytes) VALUES (1, ?, ?)", self.capacity)
        db.execute("""CREATE TABLE IF NOT EXISTS replay(
            scope BLOB, key BLOB, fingerprint BLOB NOT NULL, owner BLOB,
            expires REAL, replay_until REAL, status INTEGER, media_type TEXT, body BLOB,
            PRIMARY KEY(scope, key))""")
        db.execute("CREATE INDEX IF NOT EXISTS marker_expiry ON replay(expires)")
        db.execute("CREATE INDEX IF NOT EXISTS body_expiry ON replay(replay_until)")

        # Keep capacity checks constant-time, including after expiry or an
        # offline reconciliation. All changes commit with their owning row.
        db.execute("""CREATE TRIGGER replay_insert AFTER INSERT ON replay BEGIN
            UPDATE replay_config SET occupied=occupied+1 WHERE id=1;
        END""")
        db.execute("""CREATE TRIGGER replay_delete AFTER DELETE ON replay BEGIN
            UPDATE replay_config SET occupied=occupied-1,
                used=used-coalesce(length(OLD.body),0) WHERE id=1;
        END""")
        db.execute("""CREATE TRIGGER replay_body AFTER UPDATE OF body ON replay BEGIN
            UPDATE replay_config SET used=used+coalesce(length(NEW.body),0)-coalesce(length(OLD.body),0)
                WHERE id=1;
        END""")
        db.execute("PRAGMA user_version=1")

    def _claim(self, db, now, key, digest):
        row = db.execute(
            "SELECT fingerprint, status, media_type, body FROM replay WHERE scope=? AND key=?", key,
        ).fetchone()
        if row:
            original, status, mime, body = row
            replay = Replay(status, body, mime) if body is not None else None
            return _check_existing(original == digest, status is not None, replay)
        if db.execute("SELECT occupied FROM replay_config WHERE id=1").fetchone()[0] >= self.capacity[0]:
            raise Conflict(503, "idempotency_unavailable", "Idempotency key store is full. Nothing was sent.")
        owner = secrets.token_bytes(32)
        db.execute("INSERT INTO replay(scope,key,fingerprint,owner) VALUES (?,?,?,?)", (*key, digest, owner))
        return SQLiteClaim(self, key, owner)

    def _finish(self, db, now, claim, state, response):
        identity = (*claim.key, claim.owner)
        where = " WHERE scope=? AND key=? AND owner=?"
        if state == "release":
            db.execute("DELETE FROM replay" + where, identity)
            return
        body = mime = until = None
        status = 200 if state == "stream" else None
        if response is not None:
            status = response.status
            if len(response.body) <= _MAX_BODY and len(response.media_type) <= 1024:
                used = db.execute("SELECT used FROM replay_config WHERE id=1").fetchone()[0]
                if used + len(response.body) <= self.capacity[1]:
                    body, mime, until = response.body, response.media_type, now + _REPLAY_TTL
        db.execute(
            "UPDATE replay SET owner=NULL, expires=?, replay_until=?, status=?, media_type=?, body=?" + where,
            (now + _MARKER_TTL, until, status, mime, body, *identity),
        )
