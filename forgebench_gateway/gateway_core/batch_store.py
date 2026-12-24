"""Durable opaque file and job handles for the single-host Batch API.

The spend ledger holds encrypted references and hashes. Input and output
bodies stay at the provider. All blocking methods run on a worker thread.
"""

import json
import re
import secrets
from dataclasses import asdict, dataclass, field, replace
from pathlib import Path

from .budget import BudgetConflict, Hold, _amount
from .policy_attempts import attempt_states
from .resource_ledger import EncryptedLedger, Unavailable, fingerprint

_FILE = re.compile(r"file-fb-[a-f0-9]{64}")
_JOB = re.compile(r"batch_fb_[a-f0-9]{64}")
_FILE_COLUMNS = "digest,route,locator,kind,envelope"
_JOB_COLUMNS = "digest,file_digest,attempt,owner,route,locator,phase,revision,envelope"


class Conflict(Exception):
    """Another request has already claimed this file or changed the job."""


@dataclass(frozen=True, slots=True, repr=False)
class Job:
    handle: str
    owner: str
    route: str
    input_handle: str
    input_remote: str
    attempt: str
    quote: dict
    marker: str
    metadata: dict | None
    remote: str | None = None
    snapshot: dict | None = None
    output: str | None = None
    errors: str | None = None
    cancel_sent: bool = False
    phase: str = "pending"
    revision: int = 0

    @property
    def hold(self):
        return Hold(self.attempt, self.quote["estimate"])

    @property
    def columns(self):
        locator = None if self.remote is None else fingerprint("openai", self.remote)
        return (fingerprint(self.handle), fingerprint(self.input_handle), self.attempt,
                self.owner, self.route, locator, self.phase, self.revision)


@dataclass(frozen=True, slots=True, repr=False)
class File:
    handle: str
    owner: str
    route: str
    upstream: str
    created: int
    size: int
    wire_size: int
    contract: dict = field(repr=False)

    @property
    def digest(self):
        return fingerprint(self.handle)

    @property
    def metadata(self):
        output = self.contract.get("kind") in ("output", "error")
        return dict(id=self.handle, object="file", purpose="batch_output" if output else "batch",
                    filename="output.jsonl" if output else "batch.jsonl", bytes=self.size,
                    created_at=self.created, status="processed")


class BatchStore(EncryptedLedger):
    _proof_sql = "SELECT proof FROM batch_key WHERE slot=1"
    _proof_error = "Invalid batch ledger binding"

    @property
    def ledger_id(self):
        return self._ledger

    def __init__(self, path: Path, ledger_id: str, key: str):
        super().__init__(path, ledger_id, key)
        self._path = path
        with self._transaction(write=True, initialize=True) as db:
            existing = db.execute(
                "SELECT 1 FROM sqlite_master WHERE name IN ('batch_key', 'batch_files', 'batch_jobs')"
            ).fetchone()
            if not existing:
                db.execute("CREATE TABLE batch_key (slot INTEGER PRIMARY KEY CHECK (slot=1), proof BLOB NOT NULL)")
                db.execute("INSERT INTO batch_key VALUES (1, ?)", (self._cipher.encrypt(ledger_id.encode()),))
                db.execute("""CREATE TABLE batch_files (
                    ordinal INTEGER PRIMARY KEY AUTOINCREMENT, digest TEXT NOT NULL UNIQUE, owner TEXT NOT NULL,
                    route TEXT NOT NULL, locator TEXT NOT NULL UNIQUE,
                    state TEXT NOT NULL CHECK (state IN ('active', 'deleting', 'deleted')),
                    envelope BLOB, CHECK ((state='deleted') = (envelope IS NULL))
                )""")
                db.execute("CREATE INDEX batch_files_visible ON batch_files(owner,ordinal) WHERE state='active'")
            self._verify(db)
            db.execute("SELECT ordinal,digest,owner,route,locator,state,envelope FROM batch_files LIMIT 0")
            # Upgrade the original Files-only layout once under the same lock.
            if "jobs_version" not in {row[1] for row in db.execute("PRAGMA table_info(batch_key)")}:
                db.execute("""ALTER TABLE batch_files ADD COLUMN kind TEXT NOT NULL DEFAULT 'input'
                              CHECK (kind IN ('input','output','error'))""")
                db.execute("""CREATE TABLE batch_jobs (
                    ordinal INTEGER PRIMARY KEY AUTOINCREMENT, digest TEXT NOT NULL UNIQUE,
                    file_digest TEXT NOT NULL UNIQUE, attempt TEXT NOT NULL UNIQUE, owner TEXT NOT NULL,
                    route TEXT NOT NULL, locator TEXT UNIQUE,
                    phase TEXT NOT NULL CHECK (phase IN ('pending','dispatched','live','reporting','done')),
                    revision INTEGER NOT NULL, envelope BLOB NOT NULL, poll_after INTEGER NOT NULL DEFAULT 0,
                    CHECK ((phase IN ('live','reporting','done')) = (locator IS NOT NULL))
                )""")
                db.execute("CREATE INDEX batch_jobs_visible ON batch_jobs(owner,ordinal) WHERE locator IS NOT NULL")
                db.execute("CREATE INDEX batch_jobs_pending ON batch_jobs(ordinal) WHERE phase!='done'")
                db.execute("""CREATE INDEX batch_jobs_due ON batch_jobs(poll_after,ordinal)
                              WHERE phase IN ('live','reporting')""")
                db.execute("ALTER TABLE batch_key ADD COLUMN jobs_version INTEGER NOT NULL DEFAULT 1")
            if db.execute("SELECT jobs_version FROM batch_key WHERE slot=1").fetchone() == (1,):
                if "poll_after" not in {row[1] for row in db.execute("PRAGMA table_info(batch_jobs)")}:
                    db.execute("ALTER TABLE batch_jobs ADD COLUMN poll_after INTEGER NOT NULL DEFAULT 0")
                db.execute("""CREATE INDEX IF NOT EXISTS batch_jobs_due ON batch_jobs(poll_after,ordinal)
                              WHERE phase IN ('live','reporting')""")
                db.execute("""CREATE TABLE batch_result_claims (
                    locator TEXT PRIMARY KEY NOT NULL, job_digest TEXT NOT NULL,
                    kind TEXT NOT NULL CHECK (kind IN ('output','error')), UNIQUE(job_digest,kind)
                )""")
                # Backfill before accepting work. Ambiguous legacy ownership needs operator review.
                for row in db.execute("SELECT " + _JOB_COLUMNS + " FROM batch_jobs WHERE phase IN ('live','reporting')"):
                    job = self._decode_job(row)
                    self._claim_results(db, job, job.snapshot)
                db.execute("UPDATE batch_key SET jobs_version=2 WHERE slot=1")
            if db.execute("SELECT jobs_version FROM batch_key WHERE slot=1").fetchone() != (2,):
                raise ValueError("Unsupported batch database version")
            db.execute("SELECT " + _FILE_COLUMNS + " FROM batch_files LIMIT 0")
            db.execute("SELECT ordinal,poll_after," + _JOB_COLUMNS + " FROM batch_jobs LIMIT 0")

    def add_file(self, owner: str, route: str, upstream: str, created: int,
                 size: int, wire_size: int, contract: dict) -> File:
        item = File("file-fb-" + secrets.token_hex(32), owner, route, upstream, created, size, wire_size, contract)
        with self._transaction(write=True) as db:
            self._insert_file(db, item)
        return item

    def _insert_file(self, db, item: File):
        locator = fingerprint("openai", item.upstream)
        if db.execute("SELECT 1 FROM batch_result_claims WHERE locator=?", (locator,)).fetchone():
            raise Unavailable
        kind = item.contract.get("kind", "input")
        value = [self._ledger, kind, item.owner, item.route, item.handle, item.upstream,
                 item.created, item.size, item.wire_size, item.contract]
        envelope = self._cipher.encrypt(json.dumps(value, separators=(",", ":")).encode())
        # A repeated upstream ID cannot be assigned to a second owner, even after deletion.
        if db.execute(
            """INSERT INTO batch_files (digest,owner,route,locator,state,kind,envelope)
               VALUES (?,?,?,?,'active',?,?) ON CONFLICT DO NOTHING""",
            (item.digest, item.owner, item.route, locator, kind, envelope),
        ).rowcount != 1:
            raise Unavailable

    def _decode_file(self, row, owner: str) -> File:
        if not row:
            raise Unavailable
        digest, route, locator, indexed_kind, blob = row
        ledger, kind, who, where, handle, upstream, created, size, wire_size, contract = json.loads(
            self._cipher.decrypt(blob)
        )
        if (ledger != self._ledger or indexed_kind != kind or kind != contract.get("kind", "input")
                or who != owner or where != route
                or fingerprint(handle) != digest or fingerprint("openai", upstream) != locator):
            raise Unavailable
        return File(handle, owner, route, upstream, created, size, wire_size, contract)

    def file(self, owner: str, handle: str) -> File:
        with self._transaction() as db:
            return self._file(db, owner, handle)

    def _file(self, db, owner, handle):
        if not isinstance(handle, str) or not _FILE.fullmatch(handle):
            raise Unavailable
        row = db.execute(
            "SELECT " + _FILE_COLUMNS + " FROM batch_files WHERE owner=? AND digest=? AND state='active'",
            (owner, fingerprint(handle)),
        ).fetchone()
        return self._decode_file(row, owner)

    def _page(self, owner: str, routes: tuple[str, ...], *, jobs: bool, limit: int, after: str | None,
              ascending: bool, purpose: str | None = None):
        """Never enumerate a provider project. Keep pagination inside the caller's grants."""
        if not 1 <= limit <= 100:
            raise ValueError
        if not routes:
            if after is not None:
                raise Unavailable
            return [], False
        params = [owner, *routes]
        table, columns = ("batch_jobs", _JOB_COLUMNS) if jobs else ("batch_files", _FILE_COLUMNS)
        visible = "owner=? AND route IN (" + ",".join("?" for _ in routes) + ")"
        visible += " AND locator IS NOT NULL" if jobs else " AND state='active'"
        if purpose is not None:
            if jobs or purpose not in ("batch", "batch_output"):
                raise ValueError
            visible += " AND kind='input'" if purpose == "batch" else " AND kind!='input'"
        with self._transaction() as db:
            if after is not None:
                if not (_JOB if jobs else _FILE).fullmatch(after):
                    raise Unavailable
                cursor = db.execute("SELECT ordinal FROM " + table + " WHERE " + visible + " AND digest=?",
                                    (*params, fingerprint(after))).fetchone()
                if cursor is None:
                    raise Unavailable
                visible += " AND ordinal>?" if ascending else " AND ordinal<?"
                params.append(cursor[0])
            order = "ASC" if ascending else "DESC"
            rows = db.execute(
                "SELECT " + columns + " FROM " + table + " WHERE " + visible
                + " ORDER BY ordinal " + order + " LIMIT ?", (*params, limit + 1),
            ).fetchall()
        decode = self._decode_job if jobs else self._decode_file
        return [decode(row, owner) for row in rows[:limit]], len(rows) > limit

    def files(self, owner: str, routes: tuple[str, ...], **page):
        return self._page(owner, routes, jobs=False, **page)

    def jobs(self, owner: str, routes: tuple[str, ...], **page):
        return self._page(owner, routes, jobs=True, **page)

    def claim_delete(self, item: File):
        """Commit the local exclusion before sending one DELETE. Never retry a lost reply."""
        with self._transaction(write=True) as db:
            if db.execute("SELECT 1 FROM batch_jobs WHERE file_digest=? AND phase!='done'",
                          (item.digest,)).fetchone():
                raise Conflict
            if db.execute(
                """UPDATE batch_files SET state='deleting'
                   WHERE digest=? AND owner=? AND route=? AND locator=? AND state='active'""",
                (item.digest, item.owner, item.route, fingerprint("openai", item.upstream)),
            ).rowcount != 1:
                raise Unavailable

    def confirm_delete(self, item: File):
        with self._transaction(write=True) as db:
            if db.execute(
                """UPDATE batch_files SET state='deleted',envelope=NULL
                   WHERE digest=? AND owner=? AND route=? AND locator=? AND state='deleting'""",
                (item.digest, item.owner, item.route, fingerprint("openai", item.upstream)),
            ).rowcount != 1:
                raise Unavailable

    def undo_unsent_delete(self, item: File):
        """Only the request holding the claim can prove it has not sent DELETE yet."""
        with self._transaction(write=True) as db:
            if db.execute(
                """UPDATE batch_files SET state='active'
                   WHERE digest=? AND owner=? AND route=? AND locator=? AND state='deleting'""",
                (item.digest, item.owner, item.route, fingerprint("openai", item.upstream)),
            ).rowcount != 1:
                raise Unavailable

    def _job_envelope(self, job: Job):
        value = [self._ledger, "batch-job", asdict(job)]
        return self._cipher.encrypt(json.dumps(value, allow_nan=False, separators=(",", ":")).encode())

    def _decode_job(self, row, owner=None) -> Job:
        if not row:
            raise Unavailable
        ledger, kind, fields = json.loads(self._cipher.decrypt(row[-1]))
        job = Job(**fields)
        if (ledger != self._ledger or kind != "batch-job" or job.columns != row[:-1]
                or (owner is not None and owner != job.owner) or not _JOB.fullmatch(job.handle)):
            raise Unavailable
        return job

    def _job(self, db, handle: str, owner: str):
        if not isinstance(handle, str) or not _JOB.fullmatch(handle):
            raise Unavailable
        row = db.execute("SELECT " + _JOB_COLUMNS + " FROM batch_jobs WHERE digest=? AND owner=?",
                         (fingerprint(handle), owner)).fetchone()
        return self._decode_job(row, owner)

    def job(self, owner: str, handle: str) -> Job:
        with self._transaction() as db:
            job = self._job(db, handle, owner)
            if job.remote is None:
                raise Unavailable
            return job

    def _check_input(self, db, job):
        item = self._file(db, job.owner, job.input_handle)
        if (item.route != job.route or item.upstream != job.input_remote
                or item.contract != job.quote["binding"] or item.contract.get("kind", "input") != "input"):
            raise Unavailable

    def check_unused(self, item: File):
        """Early reject replays. The unique insert during admission is authoritative."""
        with self._transaction() as db:
            if db.execute("SELECT 1 FROM batch_jobs WHERE file_digest=?", (item.digest,)).fetchone():
                raise Conflict

    def create(self, db, *, job: Job) -> bool:
        """The spend writer calls this under its own BEGIN IMMEDIATE."""
        self._verify(db)
        self._check_input(db, job)
        if job.phase != "pending" or job.revision or db.execute(
            "INSERT INTO batch_jobs (" + _JOB_COLUMNS + ") VALUES (?,?,?,?,?,?,?,?,?) ON CONFLICT DO NOTHING",
            (*job.columns, self._job_envelope(job)),
        ).rowcount != 1:
            raise Conflict
        return True

    def abort(self, db, *, job: Job) -> bool:
        """Refund only a reservation that provably did not reach dispatch."""
        return self._abort(db, job, "pending")

    def abort_unsent(self, db, *, job: Job) -> bool:
        """Only the dispatching request may call this before invoking the provider."""
        return self._abort(db, job, "dispatched")

    def _abort(self, db, job: Job, phase: str) -> bool:
        self._verify(db)
        if job.phase != phase or self._job(db, job.handle, job.owner) != job:
            raise Conflict
        return db.execute(
            "DELETE FROM batch_jobs WHERE digest=? AND phase=? AND revision=?",
            (fingerprint(job.handle), phase, job.revision),
        ).rowcount == 1

    def _replace(self, db, job: Job, **changes) -> Job:
        # All observations are conditional on the authenticated prior revision.
        # A late poll can neither regress a terminal job nor undo a cancellation.
        if self._job(db, job.handle, job.owner) != job:
            raise Conflict
        updated = replace(job, revision=job.revision + 1, **changes)
        locator, phase, rev = updated.columns[-3:]
        count = db.execute(
            """UPDATE OR IGNORE batch_jobs SET locator=?, phase=?, revision=?, envelope=?
               WHERE digest=? AND phase=? AND revision=?""",
            (locator, phase, rev, self._job_envelope(updated), fingerprint(job.handle), job.phase, job.revision),
        ).rowcount
        if count != 1:
            raise Conflict
        return updated

    def dispatch(self, job: Job) -> Job:
        if job.phase != "pending":
            raise Conflict
        with self._transaction(write=True) as db:
            self._check_input(db, job)
            return self._replace(db, job, phase="dispatched")

    def claim_cancel(self, job: Job) -> Job:
        if job.phase != "live" or job.cancel_sent:
            raise Conflict
        with self._transaction(write=True) as db:
            return self._replace(db, job, cancel_sent=True)

    def undo_unsent_cancel(self, job: Job):
        """Release the local cancel claim before transport, preserving intervening GETs."""
        with self._transaction(write=True) as db:
            current = self._job(db, job.handle, job.owner)
            if (current.attempt != job.attempt or not job.cancel_sent or not current.cancel_sent
                    or current.revision < job.revision):
                raise Conflict
            if current.phase == "live":
                self._replace(db, current, cancel_sent=False)

    def _claim_results(self, db, job, snapshot):
        # Reserve at the first observation, even before a terminal proof is downloadable.
        for kind in ("output", "error"):
            remote = snapshot.get(kind + "_file_id")
            if remote is None:
                continue
            locator = fingerprint("openai", remote)
            claim = (fingerprint(job.handle), kind)
            if db.execute("SELECT 1 FROM batch_files WHERE locator=?", (locator,)).fetchone():
                raise Unavailable
            db.execute("INSERT INTO batch_result_claims VALUES (?,?,?) ON CONFLICT DO NOTHING",
                       (locator, *claim))
            if db.execute("SELECT job_digest,kind FROM batch_result_claims WHERE locator=?",
                          (locator,)).fetchone() != claim:
                raise Unavailable

    def observe(self, job: Job, snapshot: dict, terminal: bool) -> Job:
        """Persist the first terminal observation before requesting any output."""
        if job.phase not in ("dispatched", "live") or (job.remote and job.remote != snapshot["id"]):
            raise Conflict
        with self._transaction(write=True) as db:
            self._claim_results(db, job, snapshot)
            return self._replace(db, job, remote=snapshot["id"], snapshot=snapshot,
                                 phase="reporting" if terminal else "live")

    def settle(self, job: Job, actual: int, files: tuple[File, ...]) -> Job:
        """Use the original periods even after a restart, key retirement or month rollover."""
        _amount(actual)
        if job.phase != "reporting":
            raise Conflict
        attached = {}
        with self._transaction(write=True) as db:
            if self._job(db, job.handle, job.owner) != job:
                raise Conflict
            states, owned = attempt_states(db, self._path, job.hold)
            if not owned or any(entry[1] is not None for _, _, entry in states):
                raise BudgetConflict
            for item in files:
                kind = item.contract["kind"]
                if (kind not in ("output", "error") or kind in attached or item.owner != job.owner
                        or item.route != job.route or job.snapshot.get(kind + "_file_id") != item.upstream):
                    raise Conflict
                if db.execute(
                    "DELETE FROM batch_result_claims WHERE locator=? AND job_digest=? AND kind=?",
                    (fingerprint("openai", item.upstream), fingerprint(job.handle), kind),
                ).rowcount != 1:
                    raise Conflict
                self._insert_file(db, item)
                attached[kind] = item.handle
            if any(bool(job.snapshot.get(k + "_file_id")) != (k in attached) for k in ("output", "error")):
                raise Conflict
            for store, balance, entry in states:
                store._write_scope(db, job.hold, False, actual, balance, entry)
            return self._replace(db, job, phase="done", output=attached.get("output"), errors=attached.get("error"))

    def unfinished(self, *, after: int = 0, limit: int = 10):
        """Bounded local scans. Never look up jobs by listing the provider project."""
        if not 1 <= limit <= 100:
            raise ValueError
        with self._transaction() as db:
            rows = db.execute(
                "SELECT ordinal," + _JOB_COLUMNS + " FROM batch_jobs "
                "WHERE phase!='done' AND ordinal>? ORDER BY ordinal LIMIT ?", (after, limit),
            ).fetchall()
        return [(row[0], self._decode_job(row[1:])) for row in rows]

    def attempt(self, attempt: str) -> Job:
        """Private operator lookup, never routed as an HTTP resource."""
        if not isinstance(attempt, str) or not re.fullmatch("[0-9a-f]{32}", attempt):
            raise Unavailable
        with self._transaction() as db:
            row = db.execute("SELECT " + _JOB_COLUMNS + " FROM batch_jobs WHERE attempt=?", (attempt,)).fetchone()
            return self._decode_job(row)

    def release_pending(self, job: Job) -> None:
        """Resolve an interruption before dispatch. A racing dispatch loses its claim."""
        if job.phase != "pending":
            raise Conflict
        with self._transaction(write=True) as db:
            if not self.abort(db, job=job):
                raise Conflict
            states, owned = attempt_states(db, self._path, job.hold)
            if not owned or any(entry[1] is not None for _, _, entry in states):
                raise BudgetConflict
            for store, balance, entry in states:
                store._write_scope(db, job.hold, False, 0, balance, entry)

    def due(self, interval: int) -> Job | None:
        """Lease one read across workers. A lost lease only delays the next GET."""
        if type(interval) is not int or interval <= 0:
            raise ValueError
        with self._transaction(write=True) as db:
            row = db.execute(
                "SELECT ordinal," + _JOB_COLUMNS + " FROM batch_jobs "
                "WHERE phase IN ('live','reporting') AND poll_after<=unixepoch() "
                "ORDER BY poll_after,ordinal LIMIT 1"
            ).fetchone()
            if row is None:
                return None
            db.execute("UPDATE batch_jobs SET poll_after=unixepoch()+? WHERE ordinal=?", (interval, row[0]))
        # Decode after committing the lease so one unreadable envelope cannot
        # indefinitely starve the rest of the local queue.
        return self._decode_job(row[1:])
