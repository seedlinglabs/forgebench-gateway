"""Explicit single-host budget storage for independent source installs.

Pass SQLiteBudget("/absolute/local/budget.db", "client-id/2026-12", 1000)
to budget_admit or put it in the scoped_budget_admit mapping. Use a private
local directory and a trusted, unique scope per client, period and unit.
All workers must share the same file. Never rotate or delete it during use.
There is no automatic activation, expiry, or fallback on storage errors.

Cancelled admission releases only a newly created hold before returning.
A process crash or storage failure may leave a hold. Reconcile with exact
spend, using zero only for confirmed non-spend. See the reconcile_budget module for
offline inspection and evidence requirements.
"""

import asyncio
import json
import re
import sqlite3
from collections.abc import Callable, Iterable
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path
from uuid import uuid4

from .budget import BudgetConflict, BudgetExceeded, BudgetSnapshot, Hold, _amount
from .budget_evidence import Capture, valid_id
from .errors import ConfigurationError
from .settlement import settle
from .sqlite_writer import begin, submit


@dataclass(frozen=True, slots=True)
class SQLiteBudget:
    """Lazy BudgetStore with a fixed limit per scope and durable replay history."""

    path: str | Path
    scope: str
    limit: int

    def __post_init__(self) -> None:
        _amount(self.limit)
        if not Path(self.path).is_absolute():
            raise ValueError("Expected an absolute local database path")
        if type(self.scope) is not str or not self.scope.strip():
            raise ValueError("Expected a nonempty budget scope")

    async def snapshot(self) -> BudgetSnapshot:
        """Read one scope without creating a file or registering a limit.

        An unused file path or new scope has the full configured balance.
        """
        return await asyncio.to_thread(self._snapshot)

    def _snapshot(self) -> BudgetSnapshot:
        path = Path(self.path)
        try:
            path.stat()
        except FileNotFoundError:
            return BudgetSnapshot(self.limit, 0, 0, self.limit)

        return SQLiteBudgetGroup([self])._snapshots()[0]

    def _validated_balance(self, cap: str, balance: str) -> int:
        if cap != str(self.limit):
            raise ValueError("Budget limit differs from persisted scope limit")
        if not isinstance(balance, str):
            raise ValueError("Invalid budget balance")
        remaining = int(balance)
        # Verified overages can make the balance negative, never above the cap.
        if remaining > self.limit or str(remaining) != balance:
            raise ValueError("Invalid budget balance")
        return remaining

    def _require_unused_scope(self, db: sqlite3.Connection) -> None:
        # A missing balance cannot mean a new period if its history survived.
        if db.execute(
            "SELECT 1 FROM budget_attempts WHERE scope = ? LIMIT 1", (self.scope,)
        ).fetchone():
            raise ValueError("Missing balance for existing budget scope")

    def _read_snapshot(self, db: sqlite3.Connection) -> BudgetSnapshot:
        row = db.execute(
            "SELECT cap, balance FROM budget_scopes WHERE scope = ?", (self.scope,)
        ).fetchone()
        if row is None:
            self._require_unused_scope(db)
            return BudgetSnapshot(self.limit, 0, 0, self.limit)
        balance = self._validated_balance(*row)

        # Sum decimal text in Python to preserve arbitrary precision.
        pending = db.execute(
            "SELECT estimate FROM budget_attempts WHERE scope = ? AND actual IS NULL",
            (self.scope,),
        )
        held = sum(int(estimate) for (estimate,) in pending)
        return BudgetSnapshot.from_balance(self.limit, balance, held)

    async def reserve(self, hold: Hold) -> bool:
        return await _run((self,), hold, reserve=True, actual=None)

    async def settle(self, hold: Hold, actual: int | None) -> None:
        if actual is not None:
            _amount(actual)
        await _run((self,), hold, reserve=False, actual=actual)

    def _write(
        self, hold: Hold, reserve: bool, actual: int | None, *, existing_only: bool = False
    ) -> bool:
        return _write_scopes((self,), hold, reserve, actual, existing_only=existing_only)

    def _read_scope(
        self, db: sqlite3.Connection, hold: Hold, *, register: bool
    ) -> tuple[int, tuple[str, str | None] | None]:
        if register:
            inserted = db.execute(
                "INSERT INTO budget_scopes(scope, cap, balance) VALUES (?, ?, ?) "
                "ON CONFLICT(scope) DO NOTHING",
                (self.scope, str(self.limit), str(self.limit)),
            )
            if inserted.rowcount:
                self._require_unused_scope(db)
        row = db.execute(
            "SELECT cap, balance FROM budget_scopes WHERE scope = ?", (self.scope,)
        ).fetchone()
        if row is None:
            raise KeyError("Missing budget scope")
        balance = self._validated_balance(*row)
        entry = db.execute(
            "SELECT estimate, actual FROM budget_attempts WHERE scope = ? AND attempt = ?",
            (self.scope, hold.attempt),
        ).fetchone()
        if entry is not None and int(entry[0]) != hold.estimate:
            raise BudgetConflict
        return balance, entry

    def _write_scope(
        self,
        db: sqlite3.Connection,
        hold: Hold,
        reserve: bool,
        actual: int | None,
        available: int,
        entry: tuple[str, str | None] | None,
        *,
        kind: str = "single",
    ) -> None:
        key = (self.scope, hold.attempt)
        if reserve:
            if hold.estimate > available:
                raise BudgetExceeded
            changed = db.execute(
                "INSERT INTO budget_attempts(scope, attempt, estimate, kind) VALUES (?, ?, ?, ?)",
                (*key, str(hold.estimate), kind),
            )
            available -= hold.estimate
        else:
            if entry is None:
                raise KeyError(hold.attempt)
            if actual is None or entry[1] == str(actual):
                return
            if entry[1] is not None:
                raise BudgetConflict
            changed = db.execute(
                "UPDATE budget_attempts SET actual = ? WHERE scope = ? AND attempt = ?",
                (str(actual), *key),
            )
            available += hold.estimate - actual

        if changed.rowcount != 1 or db.execute(
            "UPDATE budget_scopes SET balance = ? WHERE scope = ?",
            (str(available), self.scope),
        ).rowcount != 1:
            raise BudgetConflict


def _check_ledger(db: sqlite3.Connection, expected: str) -> None:
    if db.execute("SELECT id FROM budget_ledger LIMIT 2").fetchall() != [(expected,)]:
        raise ConfigurationError("Budget ledger identity changed")


def _check_reconciliation_ledger(db: sqlite3.Connection, path: Path) -> None:
    # Reuse the policy marker reader without running startup or publishing
    # missing state. Direct library and pre-identity ledgers have neither ID.
    from .budget_policy import _read_identity

    try:
        expected = _read_identity(path.with_name(path.name + ".ledger-id"))
    except FileNotFoundError:
        if db.execute("SELECT 1 FROM sqlite_master WHERE name = 'budget_ledger'").fetchone():
            raise ConfigurationError("Missing budget ledger identity") from None
    else:
        _check_ledger(db, expected)


def prepare_ledger(path: Path, *, new: bool = False, expected: str | None = None) -> str:
    """Create a private ledger or add an identity to a populated legacy schema.

    Never infer that an empty existing file was unused. A worker loading an
    already pinned ledger can only validate the schema and identity.
    """
    uri = path.as_uri() + "?mode=rw"
    with closing(sqlite3.connect(uri, uri=True)) as db, db:
        db.execute("PRAGMA trusted_schema = OFF")
        # A pinned ledger is only read, so a busy one cannot stop a worker from starting.
        begin(db, path, write=expected is None)
        if new:
            _initialize(db)
        else:
            db.execute("SELECT scope, cap, balance FROM budget_scopes LIMIT 0")
            db.execute("SELECT scope, attempt, estimate, actual FROM budget_attempts LIMIT 0")
        if expected is None:
            # A concurrent worker can commit migration before either worker
            # publishes the marker. Only a pre-identity schema needs migration.
            if db.execute(
                "SELECT 1 FROM sqlite_master WHERE name = 'budget_ledger'"
            ).fetchone() is None:
                _ensure_attempt_kind(db)
                _initialize_groups(db)
                db.execute("CREATE TABLE budget_ledger (id TEXT NOT NULL PRIMARY KEY)")
                expected = uuid4().hex
                db.execute("INSERT INTO budget_ledger(id) VALUES (?)", (expected,))
            else:
                row = db.execute("SELECT id FROM budget_ledger").fetchone()
                if not row or not isinstance(row[0], str) or not re.fullmatch("[0-9a-f]{32}", row[0]):
                    raise ConfigurationError("Invalid budget ledger identity")
                expected = row[0]
        _check_ledger(db, expected)
        db.execute("SELECT attempt, estimate, scopes FROM budget_groups LIMIT 0")
        return expected


OperationWrite = Callable[[sqlite3.Connection], bool]


class SQLiteBudgetGroup:
    """Bind each new attempt ID to its original scopes in one ledger."""

    def __init__(
        self, stores: list[SQLiteBudget], *, evidence: Capture | None = None, ledger_id: str | None = None,
    ):
        self._stores = tuple(stores)
        self._evidence = evidence
        self._ledger_id = ledger_id
        if not self._stores or len({Path(store.path) for store in self._stores}) != 1:
            raise ValueError("Expected budget scopes in one database")
        if len({store.scope for store in self._stores}) != len(self._stores):
            raise ValueError("Expected distinct budget scopes")

    async def snapshots(self) -> tuple[BudgetSnapshot, ...]:
        """Read all periods together. The policy database must already exist."""
        return await asyncio.to_thread(self._snapshots)

    def _snapshots(self) -> tuple[BudgetSnapshot, ...]:
        uri = Path(self._stores[0].path).as_uri() + "?mode=ro"
        with closing(sqlite3.connect(uri, uri=True)) as db:
            db.execute("PRAGMA trusted_schema = OFF")
            begin(db, self._stores[0].path, write=False)
            if self._ledger_id is not None:
                _check_ledger(db, self._ledger_id)
            # A rejected first reservation rolls back lazy schema creation
            # only for direct library users without a provisioned policy.
            elif db.execute("PRAGMA page_count").fetchone() == (0,):
                return tuple(BudgetSnapshot(s.limit, 0, 0, s.limit) for s in self._stores)
            return tuple(s._read_snapshot(db) for s in self._stores)

    async def reserve(self, hold: Hold) -> bool:
        return await _run(self._stores, hold, reserve=True, actual=None, group=True, ledger_id=self._ledger_id)

    async def settle(self, hold: Hold, actual: int | None) -> None:
        if actual is not None:
            _amount(actual)
            await _run(self._stores, hold, reserve=False, actual=actual, group=True, ledger_id=self._ledger_id)
        elif self._evidence and (match := self._evidence.match(hold.attempt)):
            await self._record_request(hold, *match)

    async def reserve_operation(
        self, hold: Hold, *, create: OperationWrite, abort: OperationWrite,
    ) -> bool:
        """Create a pending operation only on fresh admission.

        Synchronous callbacks run on the ledger worker. Use only the supplied
        transaction, match the exact attempt and return True on one transition.
        Never commit, roll back, run executescript or perform external I/O.
        Cancellation before dispatch pairs a fresh refund with abort.
        """
        if not callable(create) or not callable(abort):
            raise TypeError("Expected operation callbacks")
        return await _run(
            self._stores, hold, reserve=True, actual=None, group=True,
            ledger_id=self._ledger_id, operation=create, abort=abort,
        )

    async def settle_operation(
        self, hold: Hold, actual: int | None, *, finish: OperationWrite,
    ) -> bool:
        """Activate or abort a pending operation in the exact spend transaction.

        As for reserve_operation, finish must confirm the transition. Unknown
        spend and identical replays return False without running finish.
        """
        if actual is None:
            await self.settle(hold, None)
            return False
        _amount(actual)
        if not callable(finish):
            raise TypeError("Expected an operation callback")
        return await _run(
            self._stores, hold, reserve=False, actual=actual, group=True,
            ledger_id=self._ledger_id, operation=finish,
        )

    async def _record_request(self, hold: Hold, provider: str, request_id: str) -> bool:
        """Best effort only. Never create a ledger or change any balances."""
        if not valid_id(provider, request_id):
            return False

        def write(db):
            if self._ledger_id is not None:
                _check_ledger(db, self._ledger_id)
            scopes = {store.scope for store in self._stores}
            _check_group(
                db, hold, scopes, _group_terms(hold, scopes), reserve=False, evidence=True,
            )
            for store in self._stores:
                _, entry = store._read_scope(db, hold, register=False)
                if entry != (str(hold.estimate), None):
                    return False
            db.execute("""
                CREATE TABLE IF NOT EXISTS budget_requests (
                    attempt TEXT NOT NULL PRIMARY KEY,
                    provider TEXT NOT NULL, request_id TEXT NOT NULL
                )
            """)
            db.execute(
                "INSERT INTO budget_requests(attempt, provider, request_id) VALUES (?, ?, ?) "
                "ON CONFLICT(attempt) DO NOTHING",
                (hold.attempt, provider, request_id),
            )
            return True

        try:
            job = asyncio.wrap_future(submit(self._stores[0].path, write, reserve=False, existing=True))
            try:
                return await asyncio.shield(job)
            except asyncio.CancelledError:
                await _drain(job)
                raise
        except (BudgetConflict, KeyError, ValueError, TypeError, OSError, sqlite3.Error):
            # An interrupted dispatch already has a durable pending hold.
            return False


async def _drain(worker: asyncio.Future[bool]) -> bool:
    while not worker.done():
        try:
            return await asyncio.shield(worker)
        except asyncio.CancelledError:
            continue
    return worker.result()


async def _run(
    stores: tuple[SQLiteBudget, ...],
    hold: Hold,
    *,
    reserve: bool,
    actual: int | None,
    group: bool = False,
    ledger_id: str | None = None,
    operation: OperationWrite | None = None,
    abort: OperationWrite | None = None,
) -> bool:
    def write(reserve, actual, operation):
        return submit(
            stores[0].path,
            lambda db: _write_job(
                db, stores, hold, reserve, actual, group=group, ledger_id=ledger_id, operation=operation,
            ),
            reserve=reserve, existing=ledger_id is not None,
        )

    job = write(reserve, actual, operation)
    worker = asyncio.wrap_future(job)
    try:
        return await asyncio.shield(worker)
    except asyncio.CancelledError:
        if reserve and job.cancel():
            raise  # It was still waiting for its turn.
        # A write already inside SQLite cannot be cancelled by the event loop.
        try:
            fresh = await _drain(worker)
        except (Exception, asyncio.CancelledError):
            fresh = False
        # Only this caller's fresh reservation can be released. Wait for the
        # refund even if the caller is cancelled again while it runs. If it is
        # late, it continues on its own and the money stays held until then.
        if reserve and fresh:
            async def refund():
                await asyncio.wrap_future(write(False, 0, abort))

            await _drain(asyncio.create_task(settle(refund, hold.attempt, 0)))
        raise


def _write_scopes(
    stores: tuple[SQLiteBudget, ...],
    hold: Hold,
    reserve: bool,
    actual: int | None,
    *,
    existing_only: bool = False,
    group: bool = False,
    ledger_id: str | None = None,
    operation: OperationWrite | None = None,
) -> bool:
    """Write once in a separate transaction. Serving goes through sqlite_writer."""
    path = stores[0].path
    must_exist = existing_only or ledger_id is not None
    if must_exist:
        path = Path(path).as_uri() + "?mode=rw"
    with closing(sqlite3.connect(path, uri=must_exist)) as db, db:
        db.execute("PRAGMA trusted_schema = OFF")
        begin(db, stores[0].path)
        done = _write_job(
            db, stores, hold, reserve, actual, existing_only=existing_only, group=group,
            ledger_id=ledger_id, operation=operation,
        )
        if reserve and not done:
            db.rollback()
        return done


def _write_job(
    db: sqlite3.Connection,
    stores: tuple[SQLiteBudget, ...],
    hold: Hold,
    reserve: bool,
    actual: int | None,
    *,
    existing_only: bool = False,
    group: bool = False,
    ledger_id: str | None = None,
    operation: OperationWrite | None = None,
) -> bool:
    """Apply one write inside the caller's transaction. Undo a reservation that returns False."""
    if ledger_id is not None:
        _check_ledger(db, ledger_id)
    elif existing_only:
        _check_reconciliation_ledger(db, Path(stores[0].path))
    else:
        _initialize(db)
    if reserve:
        _ensure_attempt_kind(db)
    register = not existing_only
    terms = None
    kind = "single"
    if group:
        kind = "operation" if operation is not None else "group"
        if ledger_id is None:
            _initialize_groups(db)
        scopes = {store.scope for store in stores}
        terms = _group_terms(hold, scopes, operation=operation is not None)
        register = not _check_group(db, hold, scopes, terms, reserve=reserve)
    else:
        _check_single_scope(db, stores[0].scope, hold)
    states = [store._read_scope(db, hold, register=register) for store in stores]
    if reserve and any(entry is not None for _, entry in states):
        # Matching legacy history in the requested scopes blocks dispatch
        # without creating a binding or adding scopes. The caller rolls back.
        return False
    if operation is not None and not reserve:
        # These attempts have always been atomic. A partial settlement
        # cannot be a legitimate replay of an operation transition.
        previous = {entry for _, entry in states}
        if previous == {(str(hold.estimate), str(actual))}:
            return False
        if previous != {(str(hold.estimate), None)}:
            raise BudgetConflict
    for store, (available, entry) in zip(stores, states):
        store._write_scope(db, hold, reserve, actual, available, entry, kind=kind)
    if reserve and terms is not None:
        if db.execute(
            "INSERT INTO budget_groups(attempt, estimate, scopes) VALUES (?, ?, ?)",
            (hold.attempt, *terms),
        ).rowcount != 1:
            raise BudgetConflict
    if operation is not None:
        if operation(db) is not True:
            raise BudgetConflict
        return True
    return reserve


def _group_terms(
    hold: Hold, scopes: Iterable[str], *, operation: bool = False,
) -> tuple[str, str]:
    # Tag the immutable scope binding itself. Older group writers only accept
    # the original list format and cannot settle an owned attempt by mistake.
    ordered = sorted(scopes)
    binding = {"operation-v1": ordered} if operation else ordered
    return str(hold.estimate), json.dumps(binding, separators=(",", ":"))


def _read_group_terms(db: sqlite3.Connection, hold: Hold) -> tuple[str, str] | None:
    return db.execute(
        "SELECT estimate, scopes FROM budget_groups WHERE attempt = ?", (hold.attempt,)
    ).fetchone()


def _check_single_scope(db: sqlite3.Connection, scope: str, hold: Hold) -> None:
    grouped = _has_group_schema(db)
    if grouped and _read_group_terms(db, hold) is not None:
        raise BudgetConflict
    # In a group-capable ledger a missing binding alone cannot prove that
    # a hold was standalone. Also honor the tag if the group schema was lost.
    if _has_attempt_kind(db):
        if db.execute(
            "SELECT 1 FROM budget_attempts WHERE scope = ? AND attempt = ? AND kind IS NOT 'single'",
            (scope, hold.attempt),
        ).fetchone():
            raise BudgetConflict
    elif grouped:
        raise BudgetConflict


def _check_group_kind(db: sqlite3.Connection, hold: Hold, *, owned: bool) -> None:
    if _has_attempt_kind(db):
        # An intact pre-upgrade group has only its binding. Never accept
        # conflicting ownership tags, including a mix of old and new holds.
        kinds = db.execute(
            "SELECT DISTINCT kind FROM budget_attempts WHERE attempt = ? LIMIT 2",
            (hold.attempt,),
        ).fetchall()
        expected = "operation" if owned else "group"
        if kinds != [(None,)] and kinds != [(expected,)]:
            raise BudgetConflict


def _check_group(
    db: sqlite3.Connection,
    hold: Hold,
    scopes: set[str],
    expected: tuple[str, str],
    *,
    reserve: bool,
    evidence: bool = False,
) -> bool:
    """Validate group history and report whether a binding already exists."""
    original = _read_group_terms(db, hold)
    recorded = {
        scope for (scope,) in db.execute(
            "SELECT scope FROM budget_attempts WHERE attempt = ? LIMIT ?",
            (hold.attempt, len(scopes) + 1),
        )
    }
    if original is not None:
        if recorded != scopes:
            raise BudgetConflict
        owned = original == _group_terms(hold, scopes, operation=True)
        if original != expected and not (evidence and owned):
            raise BudgetConflict
        _check_group_kind(db, hold, owned=owned)
        return True

    if recorded - scopes or (recorded and not reserve):
        raise BudgetConflict
    if not reserve:
        raise KeyError(hold.attempt)
    return False


def _has_group_schema(db: sqlite3.Connection) -> bool:
    return db.execute(
        "SELECT 1 FROM sqlite_master WHERE name IN "
        "('budget_groups', 'budget_ledger', 'budget_attempts_by_attempt') LIMIT 1"
    ).fetchone() is not None


def _has_attempt_kind(db: sqlite3.Connection) -> bool:
    return any(row[1] == "kind" for row in db.execute("PRAGMA table_info(budget_attempts)"))


def _ensure_attempt_kind(db: sqlite3.Connection) -> None:
    if not _has_attempt_kind(db):
        # SQLite adds a constant default without rewriting history. Only a
        # previously standalone schema proves all old holds were independent.
        if _has_group_schema(db):
            db.execute("ALTER TABLE budget_attempts ADD COLUMN kind TEXT")
        else:
            db.execute("ALTER TABLE budget_attempts ADD COLUMN kind TEXT DEFAULT 'single'")


def _initialize_groups(db: sqlite3.Connection) -> None:
    # Existing standalone rows have no reliable group membership to backfill.
    db.execute("""
        CREATE TABLE IF NOT EXISTS budget_groups (
            attempt TEXT NOT NULL PRIMARY KEY, estimate TEXT NOT NULL, scopes TEXT NOT NULL
        )
    """)
    db.execute("CREATE INDEX IF NOT EXISTS budget_attempts_by_attempt ON budget_attempts(attempt)")


def _initialize(db: sqlite3.Connection) -> None:
    # Decimal text keeps arithmetic in Python, including overages
    # beyond SQLite's signed integer range.
    db.execute("""
        CREATE TABLE IF NOT EXISTS budget_scopes (
            scope TEXT PRIMARY KEY, cap TEXT NOT NULL, balance TEXT NOT NULL
        )
    """)
    db.execute("""
        CREATE TABLE IF NOT EXISTS budget_attempts (
            scope TEXT NOT NULL, attempt TEXT NOT NULL,
            estimate TEXT NOT NULL, actual TEXT, kind TEXT,
            PRIMARY KEY (scope, attempt)
        )
    """)
