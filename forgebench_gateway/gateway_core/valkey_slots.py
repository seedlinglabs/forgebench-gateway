"""Non-expiring concurrency tickets on one authoritative, non-evicting primary.

Use identical policy and membership on every replica. Limits bind on first
successful use and persist after release. Drain all workers and switch to a
fresh namespace for policy changes. Lost writes or eviction can restore live
capacity. A crash or lost reply can leave a ticket held indefinitely. Only
recover it offline after confirming its owner has stopped serving.
"""

import json
import re
import secrets
from collections.abc import Awaitable, Callable
from copy import copy
from hashlib import sha256
from typing import Protocol

from .errors import GatewayError
from .settlement import unless_cancelled

# One sorted set, all scores zero. Lexicographic ranges let us count each
# scope's occupants and list pending tickets without scanning other scopes.
# Check everything before a single ZADD or ZREM. A Lua error cannot roll
# back prior writes, and losing a reply must never split the two scopes.
_SCRIPT = """
local key, op = KEYS[1], ARGV[1]
if redis.call('PTTL', key) >= 0 or redis.call('ZCOUNT', key, 0, 0) ~= redis.call('ZCARD', key) then
    error('invalid slot store')
end

-- The byte after ':' is ';'. Include only members starting with prefix .. ':'.
local function lookup(prefix, limit)
    return redis.call('ZRANGEBYLEX', key, '[' .. prefix .. ':', '(' .. prefix .. ';', 'LIMIT', 0, limit)
end

if op == 'pending' then
    local ids = {}
    for i, row in ipairs(lookup('p', ARGV[2])) do
        ids[i] = string.match(row, '^p:([a-f0-9]+):') or error('invalid ticket')
    end
    return ids
end

local ticket = ARGV[2]
local prefix = 'p:' .. ticket
local rows = lookup(prefix, 2)
if op == 'release' then
    if #rows == 0 then return 0 end
    if #rows ~= 1 then error('duplicate ticket') end
    local client, team = string.match(rows[1], '^p:[a-f0-9]+:([^:]*):([^:]*)$')
    if not client or (client == '' and team == '') then error('invalid ticket') end
    local remove = {rows[1]}
    local function occupant(scope, kind)
        if scope == '' then return end
        local member = 's:' .. scope .. ':' .. ticket
        if #scope ~= 65 or not string.match(scope, '^' .. kind .. '[a-f0-9]+$')
            or not redis.call('ZSCORE', key, member) then error('invalid occupant') end
        remove[#remove+1] = member
    end
    occupant(client, 'c')
    occupant(team, 't')
    redis.call('ZREM', key, unpack(remove))
    return 1
end

if op ~= 'acquire' or #rows ~= 0 then error('invalid slot operation') end
local add = {0, prefix .. ':' .. ARGV[3] .. ':' .. ARGV[5]}
-- The first successful admission also pins the full policy. Per-scope
-- markers alone miss reassigned members and omitted client or team caps.
local policy = 'g:' .. ARGV[7]
local policies = lookup('g', 2)
if #policies == 0 and redis.call('ZCARD', key) == 0 then
    add[#add+1], add[#add+2] = 0, policy
elseif #policies ~= 1 or policies[1] ~= policy then
    error('inconsistent concurrency policy')
end
local function available(scope, cap)
    if scope == '' then return true end
    local marker = 'm:' .. scope
    local limits = lookup(marker, 2)
    local owners = 's:' .. scope
    local used = redis.call('ZLEXCOUNT', key, '[' .. owners .. ':', '(' .. owners .. ';')
    if #limits == 0 and used == 0 then
        add[#add+1], add[#add+2] = 0, marker .. ':' .. cap
    elseif #limits ~= 1 or limits[1] ~= marker .. ':' .. cap then
        error('inconsistent slot limit')
    end
    add[#add+1], add[#add+2] = 0, owners .. ':' .. ticket
    return used < tonumber(cap)
end
local client = available(ARGV[3], ARGV[4])
local team = available(ARGV[5], ARGV[6])
if not client or not team then return 0 end
redis.call('ZADD', key, unpack(add))
return 1
"""


class _Client(Protocol):
    def register_script(self, script: str) -> Callable[..., Awaitable[object]]: ...


def _scope(kind: str, value: tuple[str, int] | None) -> tuple[str, str]:
    if value is None:
        return "", ""
    if type(value) is not tuple or len(value) != 2:
        raise ValueError("Expected a concurrency identifier and limit")
    name, cap = value
    if type(name) is not str or not name.strip() or type(cap) is not int or not 0 < cap < 2**32:
        raise ValueError("Invalid concurrency identifier or limit")
    return kind + sha256(name.encode()).hexdigest(), str(cap)


def _ticket(value: object) -> str:
    if type(value) is not str or not re.fullmatch("[a-f0-9]{64}", value):
        raise ValueError("Invalid concurrency ticket")
    return value


class ValkeySlots:
    def __init__(self, redis: _Client, namespace: str):
        if type(namespace) is not str or not namespace.strip():
            raise ValueError("Expected a concurrency namespace")
        self._key = "forgebench:slots:v1:{" + namespace.encode().hex() + "}"
        self._script = redis.register_script(_SCRIPT)
        self._policy = "-"

    def for_policy(self, clients, teams, membership) -> "ValkeySlots":
        """Snapshot this app's limits once, even when apps share the same store instance."""
        policy = [clients, teams, membership if teams is not None else None]
        bound = copy(self)
        bound._policy = sha256(json.dumps(policy, sort_keys=True, separators=(",", ":")).encode()).hexdigest()
        return bound

    async def _change(self, *args: str) -> bool:
        try:
            reply = await self._script(keys=[self._key], args=list(args))
            if type(reply) is not int or reply not in (0, 1):
                raise ValueError
            return bool(reply)
        except Exception:
            # The primary may have applied the command. Never compensate.
            raise GatewayError(503, "Gateway concurrency unavailable") from None

    async def acquire(self, *, client: tuple[str, int] | None, team: tuple[str, int] | None) -> str | None:
        """Return None only on confirmed overload. Keep the ticket through stream cleanup."""
        if client is None and team is None:
            raise ValueError("Expected a client or team limit")
        ticket = secrets.token_hex(32)
        change = self._change("acquire", ticket, *_scope("c", client), *_scope("t", team), self._policy)
        accepted = await unless_cancelled(change, lambda accepted: self.release(ticket) if accepted else None)
        return ticket if accepted else None

    async def release(self, ticket: str) -> bool:
        """Remove exactly this owner. False means the ticket was already absent."""
        return await self._change("release", _ticket(ticket))

    async def pending(self, *, limit: int = 100) -> list[str]:
        """List at most limit ticket IDs offline. Age cannot establish that an owner stopped."""
        if type(limit) is not int or not 1 <= limit <= 1000:
            raise ValueError("Expected a ticket lookup limit from 1 to 1000")
        try:
            reply = await self._script(keys=[self._key], args=["pending", str(limit)])
            if type(reply) is not list or len(reply) > limit:
                raise ValueError
            tickets = [_ticket(v.decode("ascii") if type(v) is bytes else v) for v in reply]
            if tickets != sorted(set(tickets)):
                raise ValueError
            return tickets
        except Exception:
            raise GatewayError(503, "Gateway concurrency unavailable") from None
