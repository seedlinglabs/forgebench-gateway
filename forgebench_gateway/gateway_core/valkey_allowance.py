"""Experimental: admit buffered requests from a short-lived shared reservation.

A worker reserves an *allowance* in the shared ledger with the unchanged budget
script, as an ordinary hold with its own dated attempt ID. While it is open,
buffered requests reserve and settle against it in memory. It closes within a
second and settles once with their total spend. Money admitted here is therefore
always already held in Valkey, under every applicable limit.

- Requests never wait for an allowance. Without a suitable one they use the
  exact per-request reservation, including after any refusal or lost reply.
- A request with unknown usage, or one that outlives its allowance by _GRACE
  seconds, first gets its own hold. Only then does the allowance let go of it.
  Both are held for a moment. If the second does not fit, the allowance stays.
- No allowance is used in the last _MARGIN seconds of a UTC day, which leaves
  time to give late requests their own hold on the right day. The primary only
  accepts reservations on the current day. Keep worker clocks within that margin.
- After a crash the allowance stays pending. Its opaque ID starts with TAG.

Requests settled from an allowance leave no attempt record of their own, so
attempt IDs must be unique, as ValkeyCalendarBudget already requires.
"""

import asyncio
import logging
from contextvars import Context
from datetime import datetime, timezone
from time import time
from uuid import uuid4

from .budget import BudgetConflict, BudgetExceeded, Hold
from .errors import GatewayError
from .valkey_budget import _MAX, ValkeyCalendarBudget

logger = logging.getLogger(__name__)

TAG = "a110ca7e"  # Keeps the 32 hex digits that reconcile_valkey_policy expects.
_LIFE = 1.0  # Also the period over which demand is measured.
_RENEW = 0.7
_GRACE = 5.0
_MARGIN = 30.0
_SHARE = 100  # Take at most 1/_SHARE of the smallest remaining limit.
_BUSY = 4  # Fewer requests per _LIFE would cost more round trips than they save.
_PAUSE = 1.0
_RETRY = 0.05, 5.0
_PATIENCE = 4.0  # A caller waits this long for its own hold. The move goes on without it.


class _Allowance:
    __slots__ = "hold", "label", "until", "free", "low", "spent", "count", "closed", "timer"

    def __init__(self, hold: Hold, until: float):
        self.hold = hold
        self.label = hold.attempt[:11]
        self.until = until
        self.free = hold.estimate
        self.low = hold.estimate // 2
        self.spent = 0
        self.count = 0
        self.closed = False
        self.timer = None


class _Move:
    """One request on its way from an allowance to a hold of its own."""

    __slots__ = "actual", "allowance", "error", "evidence", "hold", "task", "tried", "unsure", "wake"

    def __init__(self, allowance: _Allowance, hold: Hold):
        self.allowance = allowance
        self.hold = hold
        self.actual = None
        self.evidence = None
        self.unsure = False  # A reservation may have committed without a reply.
        self.error = False
        self.tried = asyncio.Event()
        self.wake = asyncio.Event()
        self.task = None


async def _sleep(event: asyncio.Event, delay: float) -> None:
    try:
        async with asyncio.timeout(delay):
            await event.wait()
    except TimeoutError:
        pass


class AllowanceBudget:
    """Wrap one client's calendar store. Use only for buffered requests."""

    def __init__(self, exact: ValkeyCalendarBudget, *, clock=time):
        self._exact = exact
        self._clock = clock
        self._loop = None
        self._reset()

    def _reset(self) -> None:
        self._current: _Allowance | None = None
        self._local: dict[str, tuple[_Allowance, Hold]] = {}
        self._moves: dict[str, _Move] = {}
        self._tasks: set[asyncio.Task] = set()
        self._gate = asyncio.Semaphore(16)
        self._nudge = asyncio.Event()
        self._closing = False
        self._filling = False
        self._paused = 0.0
        self._asked = self._calls = 0
        self._rate = self._call_rate = 0
        self._since = 0.0

    async def reserve(self, hold: Hold) -> bool:
        allowance = self._current
        attempt = hold.attempt
        if (
            allowance is not None and hold.estimate <= allowance.free
            and asyncio.get_running_loop() is self._loop and self._loop.time() < allowance.until
            and attempt.startswith(allowance.label) and attempt not in self._local
        ):
            # No await between the checks and the deduction.
            allowance.free -= hold.estimate
            allowance.count += 1
            self._local[attempt] = allowance, hold
            self._asked += hold.estimate
            self._calls += 1
            if allowance.free < allowance.low:
                self._refill()
            return True
        return await self._reserve_exact(hold)

    async def _reserve_exact(self, hold: Hold) -> bool:
        loop = asyncio.get_running_loop()
        if self._loop is None or self._loop.is_closed():
            # Whatever a dead loop left behind stays held in the ledger.
            self._loop = loop
            self._reset()
            self._since = loop.time()
        if self._loop is not loop:
            return await self._exact.reserve(hold)
        if (entry := self._local.get(hold.attempt)) is not None:
            if entry[1].estimate != hold.estimate:
                raise BudgetConflict
            return False
        self._demand()
        self._asked += hold.estimate
        self._calls += 1
        self._refill()
        try:
            return await self._exact.reserve(hold)
        except BudgetExceeded:
            # Near a limit, return idle money and stop competing for the rest.
            self._paused = loop.time() + _PAUSE
            if self._current is not None:
                self._close(self._current)
            raise

    async def settle(self, hold: Hold, actual: int | None) -> None:
        entry = self._local.get(hold.attempt)
        if entry is None:
            return await self._exact.settle(hold, actual)
        allowance, original = entry
        if original.estimate != hold.estimate:
            raise BudgetConflict
        if actual is None:
            return await self._separate(allowance, original)
        if type(actual) is not int or actual < 0:
            raise ValueError("Expected a nonnegative integer amount")
        if allowance.spent + actual > _MAX:
            self._start(allowance, original)
            raise ValueError("Valkey budget amount exceeds exact integer range")
        if (move := self._moves.get(hold.attempt)) is not None:
            # Its own hold may exist already. The task finds out and settles once.
            if move.actual is not None and move.actual != actual:
                raise BudgetConflict
            move.actual = actual
            self._start(allowance, original)
            return
        self._settle_local(allowance, original, actual)

    async def record_request(self, hold: Hold, provider: str, request_id: str) -> None:
        entry = self._local.get(hold.attempt)
        if entry is None:
            return await self._exact.record_request(hold, provider, request_id)
        await self._separate(*entry, (provider, request_id))

    async def aclose(self, timeout: float = 5.0) -> None:
        """Settle everything finished. Anything else keeps a hold in the ledger."""
        loop = asyncio.get_running_loop()
        if self._loop is not loop:
            return
        self._closing = True
        if self._current is not None:
            self._close(self._current)
        for allowance in {id(a): a for a, _ in self._local.values()}.values():
            self._eject(allowance)
        self._nudge.set()
        for move in self._moves.values():
            move.wake.set()
        deadline = loop.time() + timeout
        while self._tasks and (left := deadline - loop.time()) > 0:
            await asyncio.wait(set(self._tasks), timeout=left, return_when=asyncio.FIRST_COMPLETED)
        tasks = set(self._tasks)
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        for allowance, hold in self._local.values():
            logger.error(
                "Budget allowance %s left pending at shutdown for request %s, estimate %d. Known spend: %d",
                allowance.hold.attempt, hold.attempt, hold.estimate, allowance.spent,
            )
        if tasks or self._local:
            logger.warning("Budget allowances left pending at shutdown. Reconcile the ledger.")

    # Everything below runs on self._loop.

    def _spawn(self, work) -> asyncio.Task:
        # Do not retain the triggering request's context variables.
        task = self._loop.create_task(work, context=Context())
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)
        return task

    def _demand(self) -> tuple[int, int]:
        """Money and requests per _LIFE, from this period or the one before."""
        now = self._loop.time()
        periods = (now - self._since) / _LIFE
        if periods >= 1:
            self._rate, self._call_rate = int(self._asked / periods), int(self._calls / periods)
            self._asked = self._calls = 0
            self._since = now
        return max(self._asked, self._rate), max(self._calls, self._call_rate)

    def _refill(self) -> None:
        if self._filling or self._closing or self._loop.time() < self._paused:
            return
        if self._demand()[1] < _BUSY:
            return
        if 86400 - self._clock() % 86400 <= _MARGIN:
            self._paused = self._loop.time() + _PAUSE
            return
        self._filling = True
        self._spawn(self._fill())

    async def _fill(self) -> None:
        opened = False
        try:
            now = self._clock()
            day = datetime.fromtimestamp(now, timezone.utc).date()
            until = self._loop.time() + min(_LIFE, 86400 - now % 86400 - _MARGIN)
            room = min(s.remaining for s in await self._exact.for_day(day).snapshots())
            money, calls = self._demand()
            size = min(2 * money, room // _SHARE)
            if room <= 0 or calls < _BUSY or size * calls < _BUSY * money or self._closing:
                return
            hold = Hold(self._exact.attempt_id(TAG + uuid4().hex[:24], day=day), size)
            try:
                await self._exact.reserve(hold)
            except BudgetExceeded:
                return
            except Exception:  # noqa: BLE001 - It may have committed. Never use it, only release it.
                self._spawn(self._settle(hold, 0))
                return
            allowance = _Allowance(hold, until)
            previous, self._current = self._current, allowance
            if previous is not None:
                self._close(previous)
            left = until - self._loop.time()
            if left <= 0 or self._closing or self._loop.time() < self._paused:
                self._close(allowance)
                return
            allowance.timer = self._loop.call_later(left * _RENEW, self._renew, allowance, context=Context())
            opened = True
        except Exception:  # noqa: BLE001 - Requests keep using exact reservations.
            return
        finally:
            self._filling = False
            if not opened:
                self._paused = max(self._paused, self._loop.time() + _PAUSE)

    def _renew(self, allowance: _Allowance) -> None:
        allowance.timer = self._loop.call_at(allowance.until, self._close, allowance, context=Context())
        self._refill()

    def _close(self, allowance: _Allowance, grace: float = _GRACE) -> None:
        if allowance.closed:
            if not grace:
                self._eject(allowance)
            return
        allowance.closed = True
        if self._current is allowance:
            self._current = None
        if allowance.timer is not None:
            allowance.timer.cancel()
            allowance.timer = None
        if not allowance.count:
            self._spawn(self._settle(allowance.hold, allowance.spent))
        elif grace:
            allowance.timer = self._loop.call_later(grace, self._eject, allowance, context=Context())
        else:
            self._eject(allowance)

    def _eject(self, allowance: _Allowance) -> None:
        for owner, hold in list(self._local.values()):
            if owner is allowance:
                self._start(allowance, hold)

    def _settle_local(self, allowance: _Allowance, hold: Hold, actual: int) -> None:
        allowance.spent += actual
        self._release(allowance, hold, actual)
        if allowance.free < 0:
            # Other workers cannot see this overage until the allowance settles.
            self._close(allowance, 0)

    def _release(self, allowance: _Allowance, hold: Hold, actual: int) -> None:
        del self._local[hold.attempt]
        self._moves.pop(hold.attempt, None)
        allowance.free += hold.estimate - actual
        allowance.count -= 1
        if allowance.closed and not allowance.count:
            if allowance.timer is not None:
                allowance.timer.cancel()
            self._spawn(self._settle(allowance.hold, allowance.spent))

    async def _settle(self, hold: Hold, actual: int) -> None:
        """Repeat one exact settlement until it is certain. The script ignores replays."""
        delay, longest = _RETRY
        while True:
            try:
                return await self._exact.settle(hold, actual)
            except GatewayError:
                pass
            except asyncio.CancelledError:
                logger.error("Budget hold %s may still be pending. Known spend: %d", hold.attempt, actual)
                raise
            except KeyError:
                if actual:
                    logger.error("Budget hold %s is missing from the ledger. Known spend: %d", hold.attempt, actual)
                return
            except (BudgetConflict, ValueError):
                logger.error("Budget hold %s needs reconciliation. Known spend: %d", hold.attempt, actual)
                return
            # Shutdown sets the nudge for good, so keep a floor between attempts.
            await asyncio.sleep(_RETRY[0])
            await _sleep(self._nudge, delay)
            delay = min(2 * delay, longest)

    def _start(self, allowance: _Allowance, hold: Hold) -> _Move:
        move = self._moves.get(hold.attempt)
        if move is None:
            move = self._moves[hold.attempt] = _Move(allowance, hold)
        move.wake.set()
        if move.task is None or move.task.done():
            move.task = self._spawn(self._move(move))
        return move

    async def _separate(self, allowance: _Allowance, hold: Hold, evidence=None) -> None:
        move = self._start(allowance, hold)
        if evidence is not None:
            move.evidence = evidence
        move.tried.clear()
        await _sleep(move.tried, _PATIENCE)  # Many moves may be queued during an outage.
        if move.error or not move.tried.is_set():
            raise GatewayError(503, "Gateway budget unavailable")

    async def _held(self, hold: Hold) -> bool:
        try:
            await self._exact.inspect(hold)
        except KeyError:
            return False
        return True

    async def _move(self, move: _Move) -> None:
        """Give a request its own hold, or settle it exactly once if its usage arrives first."""
        hold, allowance = move.hold, move.allowance
        delay, longest = _RETRY
        try:
            while True:
                move.wake.clear()
                held = False
                try:
                    async with self._gate:
                        if move.actual is None:
                            move.unsure = True
                            # A replay means an earlier attempt committed. The ID is ours alone.
                            await self._exact.reserve(hold)
                            held = True
                        elif move.unsure:
                            held = await self._held(hold)
                    move.unsure = move.error = False
                except BudgetExceeded:
                    # Certain. The allowance still holds this money.
                    move.unsure = move.error = False
                except Exception:  # noqa: BLE001
                    move.error = True
                if held:
                    self._release(allowance, hold, 0)
                    if move.evidence is not None and move.actual is None:
                        try:
                            await self._exact.record_request(hold, *move.evidence)
                        except Exception:  # noqa: BLE001 - The hold itself is safe.
                            move.error = True
                    if move.actual is not None:
                        await self._settle(hold, move.actual)
                    return
                if move.actual is not None and not move.unsure:
                    self._settle_local(allowance, hold, move.actual)
                    return
                move.tried.set()
                if move.error and move.actual is None and self._over(hold):
                    # The primary no longer accepts this day. Keep the whole allowance. Do not attach
                    # this request's ID to it, which would offer one charge as evidence for them all.
                    logger.error(
                        "Budget allowance %s stays pending for request %s (%s), estimate %d. Known spend: %d",
                        allowance.hold.attempt, hold.attempt, ":".join(move.evidence or ("no provider ID",)),
                        hold.estimate, allowance.spent,
                    )
                    return
                await _sleep(move.wake, delay)
                delay = min(2 * delay, longest)
        finally:
            move.tried.set()

    def _over(self, hold: Hold) -> bool:
        today = datetime.fromtimestamp(self._clock(), timezone.utc).date()
        return not hold.attempt.startswith(self._exact.attempt_id("x", day=today)[:11])


class OwnedClient:
    """Settle every open allowance before the app closes its Valkey client."""

    def __init__(self, client, stores):
        self._client = client
        self._stores = tuple(stores)

    async def __aenter__(self):
        await self._client.__aenter__()
        return self

    async def __aexit__(self, *exc):
        try:
            await asyncio.gather(*(store.aclose() for store in self._stores))
        finally:
            await self._client.__aexit__(*exc)
