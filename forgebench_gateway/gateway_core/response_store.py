"""Single-host encrypted response handles. Operation writes join the spend transaction."""

import asyncio
import json
import re
import secrets
from dataclasses import dataclass, field
from pathlib import Path

from .budget import Hold
from .resource_ledger import EncryptedLedger, Unavailable as Unavailable, fingerprint as fingerprint

_HANDLE = re.compile(r"resp_fb_[a-f0-9]{64}")
_TTL = 86400


@dataclass(frozen=True, slots=True)
class Pending:
    attempt: str
    handle: str = field(repr=False)
    owner: str = field(repr=False)
    binding: str = field(repr=False)

    @property
    def digest(self):
        return fingerprint(self.handle)


@dataclass(frozen=True, slots=True)
class Record:
    pending: Pending
    alias: str
    upstream_id: str = field(repr=False)
    projection: str | None = field(repr=False)
    history: str | None = field(default=None, repr=False)


class ResponseStore(EncryptedLedger):
    _proof_sql = "SELECT proof FROM response_key WHERE slot=1"
    _proof_error = "Invalid response ledger binding"

    def __init__(self, path: Path, ledger_id: str, key: str):
        super().__init__(path, ledger_id, key)
        # Pin the encryption key to this ledger. Never silently replace a
        # missing witness alongside existing objects on worker restart.
        with self._transaction(write=True, initialize=True) as db:
            tables = db.execute(
                "SELECT name FROM sqlite_master WHERE name IN ('response_key', 'response_objects')"
            ).fetchall()
            if not tables:
                db.execute("CREATE TABLE response_key (slot INTEGER PRIMARY KEY CHECK (slot=1), proof BLOB NOT NULL)")
                db.execute("INSERT INTO response_key VALUES (1, ?)", (self._cipher.encrypt(ledger_id.encode()),))
                db.execute("""CREATE TABLE response_objects (
                    attempt TEXT PRIMARY KEY, digest TEXT UNIQUE NOT NULL, owner TEXT NOT NULL,
                    binding TEXT NOT NULL, expires INTEGER NOT NULL,
                    state TEXT NOT NULL CHECK (state IN ('pending','dispatched','active')),
                    envelope BLOB, CHECK ((state='active') = (envelope IS NOT NULL))
                )""")
                db.execute("CREATE INDEX response_expiry ON response_objects (expires) WHERE state='active'")
            self._verify(db)
            db.execute("SELECT attempt,digest,owner,binding,expires,state,envelope FROM response_objects LIMIT 0")
            self._purge(db)

    @staticmethod
    def _purge(db):
        # Ambiguous sends retain a budget hold until offline reconciliation.
        db.execute("""DELETE FROM response_objects WHERE attempt IN (
            SELECT attempt FROM response_objects WHERE state='active' AND expires <= unixepoch()
            ORDER BY expires LIMIT 128)""")

    @staticmethod
    def pending(hold: Hold, owner: str, binding: str) -> Pending:
        return Pending(hold.attempt, "resp_fb_" + secrets.token_hex(32), owner, binding)

    def create(self, db, op: Pending) -> bool:
        self._verify(db)
        self._purge(db)
        return db.execute(
            """INSERT INTO response_objects(attempt,digest,owner,binding,expires,state)
               VALUES(?,?,?,?,unixepoch()+?,'pending')""",
            (op.attempt, op.digest, op.owner, op.binding, _TTL),
        ).rowcount == 1

    def abort(self, db, op: Pending) -> bool:
        self._verify(db)
        return db.execute(
            """DELETE FROM response_objects WHERE attempt=? AND digest=? AND owner=? AND binding=?
               AND state IN ('pending','dispatched')""", (op.attempt, op.digest, op.owner, op.binding),
        ).rowcount == 1

    async def claim(self, op: Pending) -> None:
        def mark():
            with self._transaction(write=True) as db:
                if db.execute(
                    """UPDATE response_objects SET state='dispatched'
                       WHERE attempt=? AND digest=? AND owner=? AND binding=?
                       AND state='pending' AND expires > unixepoch()""",
                    (op.attempt, op.digest, op.owner, op.binding),
                ).rowcount != 1:
                    raise Unavailable
        await asyncio.to_thread(mark)

    def activate(self, db, record: Record) -> bool:
        self._verify(db)
        op = record.pending
        row = db.execute(
            """SELECT expires FROM response_objects WHERE attempt=? AND digest=? AND owner=? AND binding=?
               AND state='dispatched' AND expires > unixepoch()""",
            (op.attempt, op.digest, op.owner, op.binding),
        ).fetchone()
        if row is None:
            return False
        value = [self._ledger, op.attempt, op.digest, op.owner, op.binding, row[0],
                 record.alias, record.upstream_id, record.projection]
        if record.history is not None:
            if record.projection is not None:
                return False
            value.append(record.history)
        blob = json.dumps(value, separators=(",", ":")).encode()
        return db.execute(
            "UPDATE response_objects SET state='active', envelope=? WHERE attempt=? AND state='dispatched'",
            (self._cipher.encrypt(blob), op.attempt),
        ).rowcount == 1

    async def lookup(self, handle: str, owner: str) -> Record:
        if not isinstance(handle, str) or not _HANDLE.fullmatch(handle):
            raise Unavailable

        def read():
            with self._transaction() as db:
                digest = fingerprint(handle)
                row = db.execute(
                    """SELECT attempt,binding,expires,envelope FROM response_objects
                       WHERE digest=? AND owner=? AND state='active' AND expires > unixepoch()""",
                    (digest, owner),
                ).fetchone()
                if row is None:
                    raise Unavailable
                attempt, binding, expires, blob = row
                value = json.loads(self._cipher.decrypt(blob))
                if value[:6] != [self._ledger, attempt, digest, owner, binding, expires]:
                    raise Unavailable
                if len(value) == 9:  # Existing reference-only handles.
                    value.append(None)
                alias, remote, projection, history = value[6:]
                return Record(Pending(attempt, handle, owner, binding), alias, remote, projection, history)
        return await asyncio.to_thread(read)

    async def revoke(self, record: Record) -> None:
        """Commit the local tombstone before asking the provider to delete."""
        def remove():
            op = record.pending
            with self._transaction(write=True) as db:
                if db.execute(
                    """DELETE FROM response_objects WHERE attempt=? AND digest=? AND owner=? AND binding=?
                       AND state='active' AND expires > unixepoch()""",
                    (op.attempt, op.digest, op.owner, op.binding),
                ).rowcount != 1:
                    raise Unavailable
        await asyncio.to_thread(remove)
