"""Admit buffered requests from a short-lived shared reservation.

A worker reserves an *allowance* in the shared ledger with the unchanged budget
script, as an ordinary hold with its own dated attempt ID. While it is open,
buffered requests reserve and settle against it in memory. It closes within a
second and settles once with their total spend. Money admitted here is therefore
always already held in Valkey, under every applicable limit.

- Requests never wait for an allowance. Without a suitable one they use the
  exact per-request reservation, including after any refusal or lost reply.
- _SPLIT ends an allowance early. One atomic step settles its known spend and
  gives every unresolved request an ordinary hold of its own. No limit can
  refuse it: those estimates never exceed the allowance, which is already held.
- An allowance splits as soon as its known spend and unresolved estimates exceed
  it, so an overrun reaches the ledger as fast as an exact settlement would. It
  also splits for unknown usage, at shutdown, and _GRACE seconds after closing.
- A split only writes records that the budget script also writes. Workers
  without this module can share the ledger and settle those holds.
- No allowance is used in the last _MARGIN seconds of a UTC day. The primary only
  accepts reservations on the current day. Keep worker clocks within that margin.
  A split moves money that is already held, so it also works after midnight.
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
from .valkey_budget import _MAX, ValkeyCalendarBudget, _execute, _money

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
_PATIENCE = 4.0  # A caller waits this long for its own hold. The split goes on without it.
_OPEN = 1000  # Unresolved requests per allowance. Bounds the split script and its Lua stack.

# ARGV: allowance field, estimate, known spend, canonical scope set, scope count,
# then (scope field, limit) pairs and (request field, estimate) pairs.
# Uses the calendar format of valkey_budget._SCRIPT, and like it prepares all
# mutations before one HSET. An identical replay changes nothing.
_SPLIT = """
local key, marker = KEYS[1], 'budget:month:v1'
local max = 9007199254740991
local function amount(s)
    if not s or #s > 16 or not string.match(s, '^%d+$') then return nil end
    if #s > 1 and string.sub(s, 1, 1) == '0' then return nil end
    local n = tonumber(s)
    if n <= max then return n end
end

if redis.call('PTTL', key) ~= -1 then return 'unavailable' end
local size = redis.call('HLEN', key)
local terms, last = ARGV[4], 2 + tonumber(ARGV[5])
local fields, values = {marker, ARGV[1]}, {}
for i = 6, #ARGV, 2 do
    fields[#fields+1] = ARGV[i]
    values[#fields] = ARGV[i+1]
end
local data = redis.call('HMGET', key, unpack(fields))
local state, identity = string.match(data[1] or '', '^([^:]+):(.*)$')
if identity ~= string.format('%.0f:', size) .. key then return 'unavailable' end

local entry = data[2]
if not entry then return 'missing' end
local prior, original = string.match(entry, '^([^:]*):(.*)$')
if original ~= ARGV[2] .. ':' .. terms then return 'conflict' end
if prior ~= '' then
    -- Requests may have settled since. Their original terms prove this split.
    if prior ~= ARGV[3] then return 'conflict' end
    for i = last + 1, #fields do
        if not data[i] or string.match(data[i], '^[^:]*:(.*)$') ~= values[i] .. ':' .. terms then
            return 'conflict'
        end
    end
    return 'settled'
end

local outstanding = amount(state)
if not outstanding or outstanding == 0 or outstanding >= size then return 'unavailable' end
local estimate, spent, open = tonumber(ARGV[2]), tonumber(ARGV[3]), 0
local write = {fields[2], ARGV[3] .. ':' .. original}
for i = last + 1, #fields do
    if data[i] then return 'conflict' end
    open = open + tonumber(values[i])
    write[#write+1] = fields[i]
    write[#write+1] = ':' .. values[i] .. ':' .. terms
end
-- Never hold more than before. That is why no limit needs checking here.
if open > estimate then return 'conflict' end
for i = 3, last do
    local cap, used, reserved = string.match(data[i] or '', '^(%d+):(%d+):(%d+)$')
    local committed, held = amount(used), amount(reserved)
    if cap ~= values[i] or not committed or not held or held > tonumber(cap) or held < estimate then
        return 'unavailable'
    end
    if spent > max - committed then return 'overflow' end
    write[#write+1] = fields[i]
    write[#write+1] = cap .. string.format(':%.0f:%.0f', committed + spent, held - estimate + open)
end
local added = #fields - last
write[#write+1] = marker
write[#write+1] = string.format('%.0f:%.0f:', outstanding - 1 + added, size + added) .. key
redis.call('HSET', key, unpack(write))
return 'settled'
"""


async def split(exact: ValkeyCalendarBudget, hold: Hold, spent: int, requests: list[Hold]) -> None:
    """Settle hold with its known spend and hold each request's own estimate instead, atomically.

    Repeat an ambiguous call with identical arguments. Requests need distinct, unused attempt IDs.
    """
    group = exact._original(hold)
    if any(request.attempt[:11] != hold.attempt[:11] for request in requests):
        raise BudgetConflict
    pairs = (arg for r in requests for arg in (b"a:" + r.attempt.encode(), _money(r.estimate)))
    reply = await _execute(
        exact._client.register_script(_SPLIT), group._key, b"a:" + hold.attempt.encode(), _money(hold.estimate),
        _money(spent), group._terms, str(len(group._limits)), *group._scopes, *pairs,
    )
    if reply == "missing":
        raise KeyError(hold.attempt)
    if reply == "conflict":
        raise BudgetConflict
    if reply == "overflow":
        raise ValueError("Valkey budget committed spend exceeds exact integer range")
    if reply != "settled":
        raise GatewayError(503, "Gateway budget unavailable")


class _Allowance:
    __slots__ = "hold", "label", "until", "free", "low", "spent", "count", "closed", "timer", "split"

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
        self.split = None  # Once this task exists, spent and the unresolved requests are fixed.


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
        self._tasks: set[asyncio.Task] = set()
        self._nudge = asyncio.Event()
        self._closing = False
        self._filling = False
        self._failing = False
        self._paused = 0.0
        self._asked = self._calls = 0
        self._rate = self._call_rate = 0
        self._since = 0.0

    @property
    def exact(self):
        """The ledger itself. It knows nothing of a request that an allowance holds."""
        return self._exact

    async def reserve(self, hold: Hold) -> bool:
        allowance = self._current
        attempt = hold.attempt
        if (
            allowance is not None and hold.estimate <= allowance.free and allowance.count < _OPEN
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
            self._split(allowance)
        if allowance.split is None:
            self._settle_local(allowance, original, actual)
        else:
            _money(actual)
            self._spawn(self._settle_split(allowance, original, actual))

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
            self._split(allowance)
        self._nudge.set()
        deadline = loop.time() + timeout
        while self._tasks and (left := deadline - loop.time()) > 0:
            await asyncio.wait(set(self._tasks), timeout=left, return_when=asyncio.FIRST_COMPLETED)
        tasks = set(self._tasks)
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        for allowance, hold in self._local.values():
            logger.error(
                "Budget allowance %s left pending at shutdown. Its known spend %d does not include "
                "request %s, estimate %d",
                allowance.hold.attempt, allowance.spent, hold.attempt, hold.estimate,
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
            except Exception as error:  # noqa: BLE001 - It may have committed. Never use it, only release it.
                self._failed(error, hold)
                self._spawn(self._settle(hold, 0))
                return
            if self._failing:
                self._failing = False
                logger.info("Budget allowances work again")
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
        except Exception as error:  # noqa: BLE001 - Requests keep using exact reservations.
            self._failed(error)
        finally:
            self._filling = False
            if not opened:
                self._paused = max(self._paused, self._loop.time() + _PAUSE)

    def _failed(self, error: Exception, hold: Hold | None = None) -> None:
        if hold is not None:
            logger.warning(
                "Budget allowance %s for %d has no confirmed reservation (%s). Releasing it if it exists",
                hold.attempt, hold.estimate, type(error).__name__,
            )
        elif not self._failing:
            # Once per outage and client, not once per attempt.
            logger.warning(
                "Cannot read balances for a budget allowance (%s). Calls reserve individually until this recovers",
                type(error).__name__,
            )
        self._failing = True

    def _renew(self, allowance: _Allowance) -> None:
        allowance.timer = self._loop.call_at(allowance.until, self._close, allowance, context=Context())
        self._refill()

    def _close(self, allowance: _Allowance) -> None:
        """Stop admitting. Settle now, or once the last request finishes or _GRACE runs out."""
        if allowance.closed:
            return
        self._retire(allowance)
        if allowance.count:
            allowance.timer = self._loop.call_later(_GRACE, self._split, allowance, context=Context())
        else:
            self._spawn(self._settle(allowance.hold, allowance.spent))

    def _retire(self, allowance: _Allowance) -> None:
        allowance.closed = True
        if self._current is allowance:
            self._current = None
        if allowance.timer is not None:
            allowance.timer.cancel()
            allowance.timer = None

    def _settle_local(self, allowance: _Allowance, hold: Hold, actual: int) -> None:
        del self._local[hold.attempt]
        allowance.spent += actual
        allowance.free += hold.estimate - actual
        allowance.count -= 1
        if not allowance.count and (allowance.closed or allowance.free < 0):
            self._retire(allowance)
            self._spawn(self._settle(allowance.hold, allowance.spent))
        elif allowance.free < 0:
            # The ledger holds less than this allowance owes. Show it before admitting anything else.
            self._split(allowance)

    def _split(self, allowance: _Allowance) -> None:
        """Hand every unresolved request its own hold. From here on they settle individually."""
        if allowance.split is None:
            requests = [hold for owner, hold in self._local.values() if owner is allowance]
            self._retire(allowance)
            allowance.split = self._spawn(self._hand_over(allowance, requests))

    async def _hand_over(self, allowance: _Allowance, requests: list[Hold]) -> bool:
        if not await self._settle(allowance.hold, allowance.spent, requests):
            return False
        for hold in requests:
            del self._local[hold.attempt]
        return True

    async def _settle(self, hold: Hold, actual: int, requests: list[Hold] | None = None) -> bool:
        """Repeat one settlement or split until it is certain. The scripts ignore replays."""
        delay, longest = _RETRY
        slow = False
        try:
            while True:
                try:
                    if requests:
                        await split(self._exact, hold, actual, requests)
                    else:
                        await self._exact.settle(hold, actual)
                    return True
                except GatewayError:
                    if delay == longest and not slow:
                        slow = True
                        logger.warning(
                            "Budget hold %s is still waiting to settle. Known spend: %d", hold.attempt, actual,
                        )
                # Shutdown sets the nudge for good, so keep a floor between attempts.
                await asyncio.sleep(_RETRY[0])
                await _sleep(self._nudge, delay)
                delay = min(2 * delay, longest)
        except asyncio.CancelledError:
            logger.error("Budget hold %s may still be pending. Known spend: %d", hold.attempt, actual)
            raise
        except KeyError:
            if actual or requests:
                logger.error("Budget hold %s is missing from the ledger. Known spend: %d", hold.attempt, actual)
        except (BudgetConflict, ValueError):
            logger.error("Budget hold %s needs reconciliation. Known spend: %d", hold.attempt, actual)
        return False

    async def _has_split(self, allowance: _Allowance) -> bool:
        # Cancelling one request must not cancel the split for the others.
        await asyncio.wait({allowance.split})
        return not allowance.split.cancelled() and allowance.split.result()

    async def _settle_split(self, allowance: _Allowance, hold: Hold, actual: int) -> None:
        try:
            done = await self._has_split(allowance)
        except asyncio.CancelledError:
            done = False
        if done:
            await self._settle(hold, actual)
        else:
            self._local.pop(hold.attempt, None)
            logger.error(
                "Request %s was not settled. Budget allowance %s does not include its spend: %d",
                hold.attempt, allowance.hold.attempt, actual,
            )

    async def _record_split(self, allowance: _Allowance, hold: Hold, evidence: tuple[str, str]) -> bool:
        try:
            if await self._has_split(allowance):
                await self._exact.record_request(hold, *evidence)
                return True
        except (asyncio.CancelledError, Exception):  # noqa: BLE001 - The money stays held either way.
            pass
        logger.error("Request %s keeps its budget hold without its provider ID %s:%s", hold.attempt, *evidence)
        return False

    async def _separate(self, allowance: _Allowance, hold: Hold, evidence=None) -> None:
        self._split(allowance)
        work = allowance.split
        if evidence is not None:
            work = self._spawn(self._record_split(allowance, hold, evidence))
        await asyncio.wait({work}, timeout=_PATIENCE)
        if not work.done() or work.cancelled() or not work.result():
            raise GatewayError(503, "Gateway budget unavailable")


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
