"""Group budget writes into few SQLite transactions, with fair and bounded waits.

One commit costs several disk syncs, and SQLite admits one writer at a time. Its
own busy handler polls less and less often, so on a slow disk the same writer can
lose the race until it times out. Two rules prevent that.

- Within a process, one short-lived thread per database writes everything that is
  waiting in one transaction. Every write has its own savepoint, so a refusal
  affects no other. A caller hears of success only after the shared commit.
- Between processes, a writer first takes a turn: an flock on the ledger's identity
  file, held only until its transaction begins. A process that has just committed
  must queue behind one that is already waiting. SQLite's own lock still protects
  the data, so tools and older workers that take no turn remain safe.

The rollback journal stays. WAL would need fewer syncs, but the change is permanent
for the file, a copy without its -wal file loses committed money, and SQLite before
3.51.3 can corrupt a WAL database when a checkpoint races with a write.
"""

import os
import sqlite3
from collections import deque
from collections.abc import Callable
from concurrent.futures import Future
from contextlib import closing
from pathlib import Path
from threading import Lock, Thread
from time import monotonic, sleep

try:
    import fcntl
except ImportError:
    fcntl = None

WAIT = 5.0  # Seconds before a write that could not begin fails as locked.
_POLL = 0.002
_BATCH = 256  # Bounds how long one transaction blocks the other processes.
# The ledger may work again later. Everything else is an answer about this write.
_UNAVAILABLE = frozenset({
    sqlite3.SQLITE_BUSY, sqlite3.SQLITE_LOCKED, sqlite3.SQLITE_FULL, sqlite3.SQLITE_IOERR, sqlite3.SQLITE_NOMEM,
    sqlite3.SQLITE_CANTOPEN, sqlite3.SQLITE_READONLY, sqlite3.SQLITE_PROTOCOL, sqlite3.SQLITE_INTERRUPT,
})


def _code(error: Exception) -> int:
    return (getattr(error, "sqlite_errorcode", None) or 0) & 0xFF


def unavailable(error: BaseException) -> bool:
    """Whether repeating the same write later can succeed."""
    return isinstance(error, sqlite3.Error) and _code(error) in _UNAVAILABLE


def _locked() -> sqlite3.OperationalError:
    error = sqlite3.OperationalError("database is locked")
    error.sqlite_errorcode = sqlite3.SQLITE_BUSY
    error.sqlite_errorname = "SQLITE_BUSY"
    return error


def begin(
    db: sqlite3.Connection, path: str | Path, waiting: Callable[[], bool] | None = None, *, write: bool = True,
) -> None:
    """Begin a write that survives a power loss once it commits, when it is this process's turn.

    With write=False, begin a read that a series of writers cannot keep out. Give up as locked once waiting() is false, by default after WAIT seconds.
    """
    started = monotonic()
    if waiting is None:
        def waiting():
            return monotonic() - started < WAIT

    turn = _turn(path)
    try:
        while turn is not None:
            try:
                fcntl.flock(turn, fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except BlockingIOError:
                if not waiting():
                    raise _locked() from None
                # A stopped process cannot keep the others out. SQLite's lock decides then.
                if monotonic() - started > WAIT / 2:
                    break
                sleep(_POLL)
            except OSError:
                break
        db.execute("PRAGMA busy_timeout = 0")
        if not write:
            db.execute("BEGIN")
        while True:
            try:
                if not write:
                    db.execute("SELECT 1 FROM sqlite_master LIMIT 1").fetchone()
                    break
                # This pragma reads the schema, so it can meet a lock too. FULL would
                # not sync the removal of the journal, which is what commits.
                db.execute("PRAGMA synchronous = EXTRA")
                db.execute("BEGIN IMMEDIATE")
                break
            except sqlite3.OperationalError as error:
                if _code(error) != sqlite3.SQLITE_BUSY or not waiting():
                    raise
                sleep(_POLL)
        # A commit still waits for readers.
        db.execute(f"PRAGMA busy_timeout = {int(WAIT * 1000)}")
    finally:
        if turn is not None:
            os.close(turn)


def _turn(path: str | Path) -> int | None:
    """Open the identity file, which outlives every worker. Direct library use may have none."""
    if fcntl is None:
        return None
    try:
        return os.open(f"{path}.ledger-id", os.O_RDONLY | os.O_CLOEXEC)
    except OSError:
        return None


class _Job(Future):
    def __init__(self, write, reserve: bool):
        super().__init__()
        self.write = write
        self.reserve = reserve
        self.deadline = monotonic() + WAIT


def submit(path: str | Path, write: Callable[[sqlite3.Connection], bool], *, reserve: bool, existing: bool) -> Future:
    """Run write(db) in a shared durable transaction and resolve to its result.

    A reservation that returns False, or any write that raises, leaves no trace.
    Cancelling succeeds only while the write has not begun. With existing, never
    create the database.
    """
    job = _Job(write, reserve)
    key = str(path), existing
    with _lock:
        writer = _writers.get(key)
        if writer is None:
            # Start first. The thread cannot look at the queue before this block ends.
            writer = _Writer(key)
            try:
                Thread(target=writer.run, name="budget-writer").start()
            except RuntimeError as error:
                raise OSError("Cannot start the budget writer") from error
            _writers[key] = writer
        # Settlements return money, so they go before new reservations.
        (writer.reserves if reserve else writer.settles).append(job)
    return job


class _Writer:
    def __init__(self, key: tuple[str, bool]):
        self.key = key
        self.settles: deque[_Job] = deque()
        self.reserves: deque[_Job] = deque()

    def run(self) -> None:
        while True:
            with _lock:
                if not self.settles and not self.reserves:
                    del _writers[self.key]
                    return
            taken: list[_Job] = []
            try:
                self._transact(taken)
            except BaseException as error:  # noqa: BLE001 - Every caller must hear of it.
                # Without a transaction nobody else would fare better, unless it was only a lock.
                self._fail(taken or self._take(expired=_code(error) == sqlite3.SQLITE_BUSY), error)

    def _take(self, *, expired: bool = False) -> list[_Job]:
        jobs = []
        now = monotonic()
        with _lock:
            for queue in (self.settles, self.reserves):
                while queue and len(jobs) < _BATCH and (not expired or queue[0].deadline <= now):
                    jobs.append(queue.popleft())
        return [job for job in jobs if job.set_running_or_notify_cancel()]

    @staticmethod
    def _fail(jobs: list[_Job], error: BaseException) -> None:
        for job in jobs:
            if not job.done():
                job.set_exception(error)

    def _waiting(self) -> bool:
        """Drop writes that waited too long, and stop when none is left."""
        self._fail(self._take(expired=True), _locked())
        with _lock:
            return bool(self.settles or self.reserves)

    def _transact(self, taken: list[_Job]) -> None:
        path, existing = self.key
        target = Path(path).as_uri() + "?mode=rw" if existing else path
        # Open the file again for every transaction. A kept connection would go on
        # writing to a file that was replaced or removed, and acknowledge it.
        with closing(sqlite3.connect(target, uri=existing, isolation_level=None)) as db:
            db.execute("PRAGMA trusted_schema = OFF")
            try:
                begin(db, path, self._waiting)
            except sqlite3.OperationalError as error:
                if _code(error) == sqlite3.SQLITE_BUSY:
                    self._waiting()
                    return
                raise
            taken += self._take()
            done, changed = [], False
            for job in taken:
                db.execute("SAVEPOINT job")
                try:
                    result, error = job.write(db), None
                except Exception as exc:  # noqa: BLE001 - It belongs to this caller only.
                    if not db.in_transaction:
                        raise  # A full or failing disk ended the transaction for all.
                    result, error = False, exc
                if error is not None or job.reserve and not result:
                    db.execute("ROLLBACK TO job")
                else:
                    changed = True
                db.execute("RELEASE job")
                done.append((job, result, error))
            try:
                db.execute("COMMIT" if changed else "ROLLBACK")
            finally:
                if db.in_transaction:
                    db.execute("ROLLBACK")
        for job, result, error in done:
            if error is None:
                job.set_result(result)
            else:
                job.set_exception(error)


_lock = Lock()
_writers: dict[tuple[str, bool], _Writer] = {}


def _forked() -> None:
    # The parent's thread does not exist here, and its lock may have been held.
    global _lock
    _lock = Lock()
    _writers.clear()


if hasattr(os, "register_at_fork"):
    os.register_at_fork(after_in_child=_forked)
