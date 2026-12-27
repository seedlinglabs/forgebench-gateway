"""Explicit shared BudgetStore for standalone workers with an async Valkey client.

Provision a never-used hash key once, outside worker startup. All workers must
use the same authoritative primary, UTF-8, money unit, trusted period-specific
scope names and ledger-wide unique attempt IDs. A scope's first successful
reservation pins its limit. Use new scopes for new periods, keeping the old
group to settle outstanding requests. No expiry or garbage collection.
For new calendar-only deployments, provision_month and for_day use a separate
hash per UTC month. Seal fully settled months before archival and removal.

Require private, durable, non-evicting storage. Stop and reconcile on loss or
rollback before resuming. The marker detects a missing key or deleted fields,
but cannot detect a stale restore or failover that lost acknowledged writes.
Never re-provision a lost ledger. A timeout or cancellation may have committed:
do not forward or refund on ambiguity. Retry settlement with verified usage.

Amounts and each scope's cumulative committed spend must fit in 0..2**53-1.
Choose units with headroom for overages. Out-of-range settlement leaves the
hold intact for operator reconciliation.
"""

import json
from calendar import monthrange
from collections.abc import Awaitable, Callable, Mapping
from datetime import date, datetime, timezone
from typing import Protocol

from .budget import BudgetConflict, BudgetExceeded, BudgetSnapshot, Hold, _amount
from .budget_evidence import valid_id
from .errors import GatewayError
from .settlement import BudgetUnavailable

_MAX = 2**53 - 1
_MONTH_FIELD = b"budget:month:v1"

# ARGV: operation, attempt field, estimate, actual (empty means unknown),
# canonical scope set, then (scope field, limit) pairs in snapshot order.
# Calendar mode prefixes these with 'month', inclusive start and exclusive end
# (UTC seconds for the admission day or the entire administrative month).
# Script errors don't roll back previous commands. Prepare *all* mutations
# before one HSET, including the marker's expected field count.
_SCRIPT = """
local key, op = KEYS[1], ARGV[1]
local marker = 'budget:v1'
local calendar = op == 'month'
local now, first, last
local outstanding, sealed = 0, false
if calendar then
    marker = 'budget:month:v1'
    table.remove(ARGV, 1)
    first = tonumber(table.remove(ARGV, 1))
    last = tonumber(table.remove(ARGV, 1))
    op = ARGV[1]
    now = tonumber(redis.call('TIME')[1])
end
local function identity(size)
    local value = string.format('%.0f:', size) .. key
    if not calendar then return value end
    return (sealed and 'sealed' or string.format('%.0f', outstanding)) .. ':' .. value
end
if op == 'provision' then
    if calendar and now >= last then return 'unavailable' end
    if redis.call('EXISTS', key) ~= 0 then return 'exists' end
    redis.call('HSET', key, marker, identity(1))
    return 'created'
end

-- Never use Lua's implicit number-to-string conversion for money.
local max = 9007199254740991
local function amount(s)
    if not s or #s > 16 or not string.match(s, '^%d+$') then return nil end
    if #s > 1 and string.sub(s, 1, 1) == '0' then return nil end
    local n = tonumber(s)
    if n <= max then return n end
end

if redis.call('PTTL', key) ~= -1 then return 'unavailable' end
local size = redis.call('HLEN', key)
local fields, limits = {marker, ARGV[2]}, {}
for i = 6, #ARGV, 2 do
    fields[#fields+1] = ARGV[i]
    limits[#fields] = ARGV[i+1]
end
local data = redis.call('HMGET', key, unpack(fields))
if calendar then
    local state = string.match(data[1] or '', '^([^:]+):')
    sealed = state == 'sealed'
    outstanding = sealed and 0 or amount(state)
    if not outstanding or outstanding >= size then return 'unavailable' end
end
if data[1] ~= identity(size) then return 'unavailable' end
if calendar and op == 'seal' then
    if now < last then return 'unavailable' end
    if outstanding ~= 0 then return 'pending' end
    sealed = true
    redis.call('HSET', key, marker, identity(size))
    return 'sealed'
end

local entry = data[2]
local totals, spent, pending = {}, {}, {}
local estimate = tonumber(ARGV[3])
local exceeded = false
for i = 3, #fields do
    local limit = limits[i]
    local committed, held = 0, 0
    if data[i] then
        local cap, used, reserved = string.match(data[i], '^(%d+):(%d+):(%d+)$')
        if cap ~= limit then return 'unavailable' end
        committed, held = amount(used), amount(reserved)
        if not committed or not held or held > tonumber(limit) then return 'unavailable' end
    else
        size = size + 1
    end
    if estimate > tonumber(limit) - held - committed then exceeded = true end
    if op == 'snapshots' then
        totals[#totals+1] = committed
        totals[#totals+1] = held
    else
        spent[i], pending[i] = committed, held
    end
end
if op == 'snapshots' then return totals end

local terms = ARGV[3] .. ':' .. ARGV[5]
local actual = ARGV[4]
if entry then
    local prior, original = string.match(entry, '^([^:]*):(.*)$')
    if original ~= terms then return 'conflict' end
    if prior ~= '' and not amount(prior) then return 'unavailable' end
    if op == 'inspect' or op == 'correlate' or op == 'lookup' then
        if prior == '' and calendar and outstanding == 0 then return 'unavailable' end
        for i = 3, #fields do
            if not data[i] then return 'unavailable' end
            if prior == '' and pending[i] < estimate then return 'unavailable' end
            if prior ~= '' and spent[i] < tonumber(prior) then return 'unavailable' end
        end
        if prior ~= '' then return 'actual:' .. prior end
        if op == 'inspect' or not calendar then return 'pending' end
        -- Optional metadata for a single unresolved direct provider request.
        -- Keep the reverse index through settlement to suppress reused IDs.
        -- Both fields and the integrity marker change in the same HSET.
        local field = 'r:' .. fields[2]
        local pair = redis.call('HGET', key, field)
        if op == 'lookup' then
            if pair and pair ~= '?' and #pair <= 64
                and redis.call('HGET', key, 'i:' .. pair) == fields[2] then
                return 'hint:' .. pair
            end
            return 'pending'
        end
        local proposed = ARGV[4]
        local index = 'i:' .. proposed
        local owner = redis.call('HGET', key, index)
        if not pair then size = size + 1 end
        if not owner then size = size + 1 end
        if pair and pair ~= proposed then proposed = '?' end
        if owner and owner ~= fields[2] then owner = '?' end
        redis.call('HSET', key, marker, identity(size), field, proposed, index, owner or fields[2])
        return 'pending'
    end
    if op == 'reserve' then return 'replay' end
    if actual == '' or actual == prior then return 'settled' end
    if prior ~= '' then return 'conflict' end
else
    if op ~= 'reserve' then return 'missing' end
    if calendar and (sealed or now < first or now >= last) then return 'unavailable' end
    if exceeded then return 'exceeded' end
    size = size + 1
end

-- Only a fresh reservation or first exact settlement reaches this point.
-- Count attempts, not money: a zero estimate can still be unresolved.
if calendar then
    if sealed then return 'unavailable' end
    outstanding = outstanding + (op == 'reserve' and 1 or -1)
    if outstanding < 0 then return 'unavailable' end
end
local write = {marker, identity(size), fields[2], actual .. ':' .. terms}
for i = 3, #fields do
    local committed, held = spent[i], pending[i]
    if op == 'reserve' then
        held = held + estimate
    else
        if not data[i] or held < estimate then return 'unavailable' end
        if tonumber(actual) > max - committed then return 'overflow' end
        held = held - estimate
        committed = committed + tonumber(actual)
    end
    write[#write+1] = fields[i]
    write[#write+1] = limits[i] .. string.format(':%.0f:%.0f', committed, held)
end
redis.call('HSET', key, unpack(write))
if op == 'reserve' then return 'fresh' end
return 'settled'
"""


class _Client(Protocol):
    def register_script(self, script: str) -> Callable[..., Awaitable[object]]: ...


def _name(value: str) -> bytes:
    if type(value) is not str or not value.strip():
        raise ValueError("Expected a nonempty ledger or scope name")
    return value.encode()


def _money(value: int) -> str:
    _amount(value)
    if value > _MAX:
        raise ValueError("Valkey budget amount exceeds exact integer range")
    return str(value)


async def _execute(script: Callable[..., Awaitable[object]], key: bytes, *args: str | bytes) -> object:
    return await _result(script(keys=[key], args=args))


async def _result(pending: Awaitable[object]) -> object:
    try:
        result = await pending
    except Exception:  # noqa: BLE001 - injected drivers have no shared error type
        # Do not expose driver details, infer a denial, or compensate for a
        # possibly committed write. asyncio cancellation propagates unchanged.
        raise BudgetUnavailable(503, "Gateway budget unavailable") from None
    if type(result) is bytes:
        return result.decode("ascii", errors="replace")
    return result


async def provision(client: _Client, ledger: str) -> None:
    """Create a new, empty ledger exactly once. Never call on worker startup."""
    key = _name(ledger)
    reply = await _execute(client.register_script(_SCRIPT), key, "provision")
    if reply == "exists":
        raise FileExistsError("Budget ledger already exists")
    if reply != "created":
        raise GatewayError(503, "Gateway budget unavailable")


def _window(day: date, days: int) -> tuple[str, ...]:
    start = (day - date(1970, 1, 1)).days * 86400
    return "month", str(start), str(start + days * 86400)


def _integer(raw: bytes, *, bits: int = 53) -> int:
    if not raw or len(raw) > 20 or not raw.isdigit() or (len(raw) > 1 and raw.startswith(b"0")):
        raise ValueError
    value = int(raw)
    if value >= 1 << bits:
        raise ValueError
    return value


def _month_marker(key: str, ttl: int, size: int, raw: str | bytes | None) -> tuple[bool, int]:
    if ttl != -1 or not raw:
        raise ValueError
    head, identity = _bytes(raw).split(b":", 1)
    sealed = head == b"sealed"
    count = 0 if sealed else _integer(head)
    if count >= size or identity != f"{size}:{key}".encode():
        raise ValueError
    return sealed, count


def _bytes(raw: str | bytes) -> bytes:
    return raw.encode() if isinstance(raw, str) else raw


def _month_key(namespace: str, month: str) -> str:
    _name(namespace)
    return f"{namespace}:month:{month}"


async def _manage_month(client: _Client, namespace: str, month: str, op: str) -> str:
    first = date.fromisoformat(month + "-01")
    if first.isoformat()[:7] != month:
        raise ValueError("Expected YYYY-MM")
    key = _month_key(namespace, month)
    window = _window(first, monthrange(first.year, first.month)[1])
    reply = await _execute(client.register_script(_SCRIPT), key.encode(), *window, op)
    if reply == "exists":
        raise FileExistsError("Budget ledger already exists")
    if reply == "pending":
        raise RuntimeError("Budget month has unresolved attempts")
    if reply != ("created" if op == "provision" else "sealed"):
        raise GatewayError(503, "Gateway budget unavailable")
    return key


async def provision_month(client: _Client, namespace: str, month: str) -> str:
    """Provision a never-used YYYY-MM once, offline. Return the hash key."""
    return await _manage_month(client, namespace, month, "provision")


async def seal_month(client: _Client, namespace: str, month: str) -> str:
    """Fence an elapsed, fully settled month. Return its key for offline archival.

    Idempotent. Does not delete data. Existing reads and replays still work.
    """
    return await _manage_month(client, namespace, month, "seal")


class ValkeyBudgetGroup:
    """Reserve across 1 to 64 personal and shared scopes with one registered script."""

    def __init__(self, client: _Client, ledger: str, limits: Mapping[str, int]):
        self._key = _name(ledger)
        self._window: tuple[str, ...] = ()
        self._prefix = ""
        self._bound = None
        if not isinstance(limits, Mapping):
            raise TypeError("Expected a mapping of budget scopes to limits")
        limits = dict(limits)
        # Bound script work and stay well within Lua's unpack stack limit.
        if not 1 <= len(limits) <= 64:
            raise ValueError("Expected 1 to 64 budget scopes")
        self._limits = tuple(limits.values())
        self._scopes = tuple(
            arg for scope, limit in limits.items() for arg in (b"s:" + _name(scope), _money(limit))
        )
        # Bind an attempt to its exact scope set regardless of iteration order.
        self._terms = json.dumps(sorted(limits), separators=(",", ":"))
        self._script = client.register_script(_SCRIPT)

    @classmethod
    def for_day(
        cls, client: _Client, namespace: str, day: date, *,
        daily: Mapping[str, int], monthly: Mapping[str, int],
    ) -> "ValkeyBudgetGroup":
        """Pin a UTC admission day. Use YYYY-MM: prefixed attempt IDs.

        Snapshots follow daily then monthly order. Pass {} for unused caps.
        """
        if type(day) is not date:
            raise ValueError("Expected a UTC date")
        month = day.isoformat()[:7]
        limits = {}
        for period, caps in ((day.isoformat(), daily), (month, monthly)):
            if not isinstance(caps, Mapping):
                raise TypeError("Expected a mapping of budget scopes to limits")
            for scope, limit in caps.items():
                _name(scope)
                limits[f"{period}:{scope}"] = limit
        group = cls(client, _month_key(namespace, month), limits)
        group._window = _window(day, 1)
        group._prefix = month + ":"
        if bind := getattr(group._script, "bind", None):
            group._bound = bind([group._key], group._window, (group._terms, *group._scopes))
        return group

    async def _request(self, op: str, hold: Hold, actual: int | None, *, hint: str = "") -> str:
        if self._prefix and not hold.attempt.startswith(self._prefix):
            raise BudgetConflict
        varying = op, b"a:" + hold.attempt.encode(), _money(hold.estimate), hint if actual is None else _money(actual)
        if self._bound is None:
            reply = await _execute(self._script, self._key, *self._window, *varying, self._terms, *self._scopes)
        else:
            reply = await _result(self._bound(*varying))
        if type(reply) is not str:
            raise GatewayError(503, "Gateway budget unavailable")
        if reply == "conflict":
            raise BudgetConflict
        if reply == "missing":
            raise KeyError(hold.attempt)
        if reply == "exceeded":
            raise BudgetExceeded
        if reply == "overflow":
            raise ValueError("Valkey budget committed spend exceeds exact integer range")
        return reply

    async def reserve(self, hold: Hold) -> bool:
        reply = await self._request("reserve", hold, None)
        if reply not in ("fresh", "replay"):
            raise GatewayError(503, "Gateway budget unavailable")
        return reply == "fresh"

    async def settle(self, hold: Hold, actual: int | None) -> None:
        if await self._request("settle", hold, actual) != "settled":
            raise GatewayError(503, "Gateway budget unavailable")

    async def inspect(self, hold: Hold) -> int | None:
        """Read one exact reservation. None means pending, zero means verified no spend."""
        return self._inspected(await self._request("inspect", hold, None))

    @staticmethod
    def _inspected(reply: str) -> int | None:
        if reply == "pending":
            return None
        if reply.startswith("actual:"):
            value = reply[7:]
            if 0 < len(value) <= 16 and value.isascii() and value.isdecimal():
                amount = int(value)
                if amount <= _MAX and str(amount) == value:
                    return amount
        raise GatewayError(503, "Gateway budget unavailable")

    async def snapshots(self) -> tuple[BudgetSnapshot, ...]:
        """Read committed and pending amounts together in limits iteration order."""
        totals = await _execute(
            self._script, self._key, *self._window, "snapshots", "", "0", "", "", *self._scopes,
        )
        if (
            type(totals) is not list or len(totals) != 2 * len(self._limits)
            or any(type(n) is not int or not 0 <= n <= _MAX for n in totals)
        ):
            raise GatewayError(503, "Gateway budget unavailable")
        result = []
        for limit, committed, held in zip(self._limits, totals[::2], totals[1::2], strict=True):
            if held > limit:
                raise GatewayError(503, "Gateway budget unavailable")
            result.append(BudgetSnapshot(limit, committed, held, limit - committed - held))
        return tuple(result)


class ValkeyCalendarBudget:
    """Use a dated, server-generated attempt ID to select the original ledger.

    Pass an instance to the normal scoped pricing hooks. Generate the ID once
    per attempt and retain it for recovery. The primary checks its own clock
    when reserving, while later settlement uses that same ID even after UTC
    midnight. Provision each new month separately before the first request.
    """

    def __init__(
        self, client: _Client, namespace: str, *, daily: Mapping[str, int], monthly: Mapping[str, int],
    ):
        if not isinstance(daily, Mapping) or not isinstance(monthly, Mapping):
            raise TypeError("Expected mappings of budget scopes to limits")
        self._client = client
        self._namespace = namespace
        self._daily = dict(daily)
        self._monthly = dict(monthly)
        # Validate at construction and keep at most one day's compiled arguments.
        # Never cache the primary's clock, balances or admission decision.
        day = datetime.now(timezone.utc).date()
        self._compiled = (self._label(day), self._build(day))

    @staticmethod
    def _label(day: date) -> str:
        if type(day) is not date:
            raise ValueError("Expected a UTC date")
        text = day.isoformat()
        return text[:7] + ":" + text[8:]

    @classmethod
    def attempt_id(cls, opaque: str, *, day: date | None = None) -> str:
        """Prefix a unique opaque value with the UTC date at admission."""
        _name(opaque)
        if day is None:
            day = datetime.now(timezone.utc).date()
        return cls._label(day) + ":" + opaque

    def _build(self, day: date) -> ValkeyBudgetGroup:
        return ValkeyBudgetGroup.for_day(
            self._client, self._namespace, day, daily=self._daily, monthly=self._monthly,
        )

    def for_day(self, day: date) -> ValkeyBudgetGroup:
        """Read the individual balances for a specific UTC day and its month."""
        label = self._label(day)
        cached, group = self._compiled
        if cached != label:
            group = self._build(day)
            self._compiled = label, group
        return group

    def _original(self, hold: Hold) -> ValkeyBudgetGroup:
        attempt = hold.attempt
        if len(attempt) < 12 or attempt[10] != ":" or not attempt[11:].strip():
            raise BudgetConflict
        cached, group = self._compiled
        if attempt.startswith(cached):
            return group
        try:
            day = date.fromisoformat(attempt[:7] + "-" + attempt[8:10])
        except ValueError:
            raise BudgetConflict from None
        if self._label(day) != attempt[:10]:
            raise BudgetConflict
        return self.for_day(day)

    async def reserve(self, hold: Hold) -> bool:
        return await self._original(hold).reserve(hold)

    async def settle(self, hold: Hold, actual: int | None) -> None:
        await self._original(hold).settle(hold, actual)

    async def inspect(self, hold: Hold) -> int | None:
        return await self._original(hold).inspect(hold)

    async def record_request(self, hold: Hold, provider: str, request_id: str) -> None:
        """Attach an optional lookup to an exact pending group, without changing spend."""
        if not valid_id(provider, request_id):
            return
        group = self._original(hold)
        group._inspected(await group._request("correlate", hold, None, hint=f"{provider}:{request_id}"))

    async def inspect_request(self, hold: Hold) -> tuple[int | None, dict[str, str]]:
        """Read the group and any unambiguous monthly correlation atomically."""
        group = self._original(hold)
        reply = await group._request("lookup", hold, None)
        if reply.startswith("hint:"):
            provider, _, request_id = reply[5:].partition(":")
            if valid_id(provider, request_id):
                return None, {"provider": provider, "provider_request_id": request_id}
            return None, {}
        return group._inspected(reply), {}
