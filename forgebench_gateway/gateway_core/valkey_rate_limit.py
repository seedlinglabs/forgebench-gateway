"""Shared standalone minute limits with an injected async Valkey client.

Use a dedicated namespace on one authoritative, non-evicting primary and
identical policy on every replica. The server clock defines UTC-aligned
minutes. Committed charges expire at the boundary. Provisional budget holds
survive rollover until commit or release, so an interrupted worker can leave a
hold that must be reconciled offline. An ambiguous command fails closed and
may retain its charge. Drain the old policy before changing it. Key eviction,
early deletion or a restore that loses acknowledged writes can restore quota.
"""

import json
from collections.abc import Awaitable, Callable, Mapping
from contextlib import asynccontextmanager
from dataclasses import dataclass
from hashlib import sha256
from typing import Protocol
from uuid import uuid4

import anyio

from .errors import GatewayError
from .rate_limit import Admission, MinuteLimiter, MinuteUsage, validate_model_scopes
from .settlement import unless_cancelled

# Both keys use one hash slot. Each scope has a counter pair and each live
# receipt records its current token charge. All quota checks precede writes.
# For commit, write the new charge before removing its pending hold, so a
# partial backend failure can only make capacity more restrictive.
_SCRIPT = """
local active, pending = KEYS[1], KEYS[2]
local operation, policy, receipt, charge = ARGV[1], ARGV[2], ARGV[3], ARGV[4]
local now = tonumber(redis.call('TIME')[1])
local minute = math.floor(now / 60) * 60
local identity = tostring(minute) .. ':' .. policy

local function integer(s)
    return s and (s == '0' or string.match(s, '^[1-9][0-9]*$'))
end

local function less(a, b)
    return #a < #b or (#a == #b and a < b)
end

-- Quotas, charges and overages are exact nonnegative decimal integers.
local function arithmetic(a, b, sign)
    if sign < 0 and less(a, b) then error('invalid minute counter') end
    if b == '0' then return a end
    local digits, carry = {}, 0
    for i = 1, math.max(#a, #b) do
        local x = i <= #a and string.byte(a, #a - i + 1) - 48 or 0
        local y = i <= #b and string.byte(b, #b - i + 1) - 48 or 0
        local n = x + sign * y + carry
        digits[i] = string.char(48 + n % 10)
        carry = math.floor(n / 10)
    end
    if carry > 0 then digits[#digits + 1] = '1' end
    local result = string.reverse(table.concat(digits)):gsub('^0+', '')
    return result == '' and '0' or result
end

local function counts(key, scope, live)
    if live then
        local value = redis.call('HGET', key, scope)
        if value then
            local requests, tokens = string.match(value, '^(%d+):(%d+)$')
            if not integer(requests) or not integer(tokens) then error('invalid minute counter') end
            return requests, tokens
        end
    end
    return '0', '0'
end

local active_marker = redis.call('HGET', active, 'policy')
local current = active_marker == identity
if active_marker and not current then
    local prior = tonumber(string.match(active_marker, '^(%d+):[a-f0-9]+$'))
    if not prior or prior >= minute then error('inconsistent minute policy or clock') end
end
local pending_marker = redis.call('HGET', pending, 'policy')
local holds = '0'
if pending_marker then
    if pending_marker ~= policy then error('inconsistent minute policy') end
    holds = redis.call('HGET', pending, 'holds')
    if not integer(holds) or holds == '0' then error('invalid pending hold count') end
end
if (not active_marker and redis.call('EXISTS', active) == 1)
    or (not pending_marker and redis.call('EXISTS', pending) == 1) then
    error('missing minute policy')
end

local active_charge = current and redis.call('HGET', active, receipt)
local held_charge = pending_marker and redis.call('HGET', pending, receipt)
local reply = {1, 0}
local target, marker, live, old, slot_change

if operation == 'admit' or operation == 'hold' then
    if active_charge or held_charge then error('duplicate minute receipt') end
    for i = 5, #ARGV, 3 do
        local scope, rpm, tpm = ARGV[i], ARGV[i+1], ARGV[i+2]
        local requests, tokens = counts(active, scope, current)
        local held_requests, held_tokens = counts(pending, scope, pending_marker)
        requests = arithmetic(requests, held_requests, 1)
        tokens = arithmetic(tokens, held_tokens, 1)
        reply[#reply+1], reply[#reply+2] = requests, tokens
        if (rpm ~= '' and not less(requests, rpm))
            or (tpm ~= '' and less(tpm, arithmetic(tokens, charge, 1))) then
            reply[1] = 0
            if (rpm ~= '' and not less(held_requests, rpm))
                or (tpm ~= '' and less(tpm, arithmetic(held_tokens, charge, 1))) then
                reply[2] = -1
            elseif reply[2] ~= -1 then
                reply[2] = minute + 60 - now
            end
        end
    end
    if reply[1] == 0 then return reply end
    if operation == 'hold' then
        target, marker, live = pending, policy, pending_marker
    else
        target, marker, live = active, identity, current
    end
    slot_change = 1
elseif operation == 'commit' then
    if not integer(held_charge) or active_charge then error('invalid pending receipt') end
    target, marker, live, charge, slot_change = active, identity, current, held_charge, 1
elseif operation == 'release' then
    if not held_charge then return 1 end
    target, marker, live, old, slot_change = pending, policy, pending_marker, held_charge, -1
elseif operation == 'rollback' or operation == 'settle' then
    if not active_charge then return 1 end
    target, marker, live, old = active, identity, current, active_charge
    slot_change = operation == 'rollback' and -1 or 0
else
    error('invalid minute operation')
end

local function updates(key, is_live, before, after, slots)
    local write = {}
    if before and not integer(before) then error('invalid minute receipt') end
    for i = 5, #ARGV, 3 do
        local scope, tpm = ARGV[i], ARGV[i+2]
        local requests, tokens = counts(key, scope, is_live)
        if slots ~= 0 then requests = arithmetic(requests, '1', slots) end
        if tpm ~= '' then
            if before then tokens = arithmetic(tokens, before, -1) end
            if after then tokens = arithmetic(tokens, after, 1) end
        end
        write[#write+1], write[#write+2] = scope, requests .. ':' .. tokens
    end
    return write
end

local function remove(key, write)
    if key == pending then
        if holds == '1' then
            redis.call('DEL', pending)
            return
        end
        write[#write+1], write[#write+2] = 'holds', arithmetic(holds, '1', -1)
    end
    -- Clear the live receipt in the same command as the refund.
    redis.call('HSET', key, receipt, 'removed', unpack(write))
    redis.call('HDEL', key, receipt)
end

if slot_change < 0 then
    remove(target, updates(target, live, old, nil, -1))
else
    local write = updates(target, live, old, charge, slot_change)
    if operation == 'hold' then
        write[#write+1], write[#write+2] = 'holds', arithmetic(holds, '1', 1)
    end
    local release
    if operation == 'commit' then
        release = updates(pending, pending_marker, held_charge, nil, -1)
    end
    if target == active and not current and active_marker then redis.call('DEL', active) end
    redis.call('HSET', target, 'policy', marker, receipt, charge, unpack(write))
    if target == active and not current then redis.call('EXPIREAT', active, minute + 60) end
    if release then remove(pending, release) end
end
if operation == 'admit' or operation == 'hold' then return reply end
return 1
"""


class _Client(Protocol):
    def register_script(self, script: str) -> Callable[..., Awaitable[object]]: ...


def _decimal(value: object) -> int:
    if type(value) is bytes:
        value = value.decode("ascii")
    if type(value) is not str or not value.isascii() or not value.isdecimal():
        raise ValueError("Invalid minute counter")
    return int(value)


def _scope(*parts: str) -> str:
    if any(not isinstance(part, str) or not part.strip() for part in parts):
        raise ValueError("Expected nonempty minute scope names")
    return "s:" + json.dumps(parts, separators=(",", ":"))


@dataclass(frozen=True)
class _Receipt:
    field: str
    scopes: tuple[tuple[str, int | None, int | None], ...]


class ValkeyMinutes:
    """Support the standalone shared reserve/settle interface."""

    def __init__(
        self,
        client: _Client,
        namespace: str,
        clients: Mapping[str, MinuteLimiter],
        models: Mapping[tuple[str, str], MinuteLimiter],
        *,
        teams: Mapping[str, MinuteLimiter] | None = None,
        membership: Mapping[str, str] | None = None,
        team_model_limits: Mapping[tuple[str, str], MinuteLimiter] | None = None,
    ):
        if type(namespace) is not str or not namespace.strip() or not (clients or teams):
            raise ValueError("Expected a namespace and client or team limits")
        self._clients = {key: (_scope("client", key), *limit.bounds) for key, limit in clients.items()}
        validate_model_scopes(models, self._clients, "client")
        self._models = {key: (_scope("model", *key), *limit.bounds) for key, limit in models.items()}
        self._teams = {key: (_scope("team", key), *limit.bounds) for key, limit in (teams or {}).items()}
        validate_model_scopes(team_model_limits or {}, self._teams, "team")
        self._team_models = {
            key: (_scope("team_model", *key), *limit.bounds) for key, limit in (team_model_limits or {}).items()
        }
        self._membership = dict(membership or {}) if self._teams else {}
        if self._teams and (not self._membership or not set(self._membership.values()) <= self._teams.keys()):
            raise ValueError("Missing team rate limit")
        scopes = sorted([
            *self._clients.values(), *self._models.values(), *self._teams.values(), *self._team_models.values()
        ])
        policy = json.dumps([scopes, sorted(self._membership.items())], separators=(",", ":"))
        self._policy = sha256(policy.encode()).hexdigest()
        # Encode the caller's name so braces and other namespaces cannot collide.
        prefix = "forgebench:minutes:v1:{" + namespace.encode().hex() + "}:"
        self._keys = [prefix + "active", prefix + "pending"]
        self._script = client.register_script(_SCRIPT)

    def _scopes(self, client: str, model: str) -> tuple[tuple[str, int | None, int | None], ...]:
        team_id = self._membership.get(client)
        team = self._teams.get(team_id)
        aggregate = self._clients.get(client)
        if (self._teams and team is None) or (self._clients and aggregate is None):
            raise GatewayError(403, "Gateway rate limit unavailable")
        alias = self._team_models.get((team_id, model)) if self._team_models else None
        return tuple(scope for scope in (team, alias, aggregate, self._models.get((client, model))) if scope)

    async def _run(self, operation: str, key: _Receipt, tokens: int = 0) -> object:
        args = [operation, self._policy, key.field, str(tokens)]
        for scope, rpm, tpm in key.scopes:
            args.extend((scope, str(rpm) if rpm is not None else "", str(tpm) if tpm is not None else ""))
        try:
            return await self._script(keys=self._keys, args=args)
        except Exception:  # Injected clients have no common exception type.
            raise GatewayError(503, "Gateway rate limit unavailable") from None

    async def _change(self, operation: str, key: _Receipt, tokens: int = 0) -> None:
        reply = await self._run(operation, key, tokens)
        if type(reply) is not int or reply != 1:
            raise GatewayError(503, "Gateway rate limit unavailable")

    async def _admit(
        self, operation: str, key: _Receipt, tokens: int, usage: list[MinuteUsage] | None,
    ) -> Admission:
        reply = await self._run(operation, key, tokens)
        try:
            if type(reply) is not list or len(reply) != 2 + 2 * len(key.scopes):
                raise ValueError("Invalid admission reply")
            accepted, wait, *counts = reply
            if (
                type(accepted) is not int or type(wait) is not int
                or (accepted == 1 and wait != 0)
                or (accepted == 0 and wait != -1 and not 1 <= wait <= 60)
                or accepted not in (0, 1)
            ):
                raise ValueError("Invalid admission decision")
            windows = [
                MinuteUsage(rpm, tpm, _decimal(requests), _decimal(used))
                for (_, rpm, tpm), requests, used in zip(key.scopes, counts[::2], counts[1::2], strict=True)
            ]
            exceeded = any(
                (rpm is not None and requests >= rpm) or (tpm is not None and used + tokens > tpm)
                for rpm, tpm, requests, used in windows
            )
            if bool(accepted) == exceeded:
                raise ValueError("Inconsistent admission decision")
        except ValueError:
            raise GatewayError(503, "Gateway rate limit unavailable") from None
        if usage is not None:
            usage.extend(windows)
        return Admission(bool(accepted), wait if wait > 0 else None)

    @asynccontextmanager
    async def reserve(
        self, client: str, model: str, tokens: int, *, pending: bool = False,
        usage: list[MinuteUsage] | None = None,
    ):
        if type(tokens) is not int or tokens < 0:
            raise ValueError("Expected nonnegative integer tokens")
        scopes = self._scopes(client, model)
        tracked = tuple(scope for scope in scopes if scope[1:] != (None, None))
        if not tracked:
            if usage is not None:
                usage.extend(MinuteUsage(rpm, tpm, 0, 0) for _, rpm, tpm in scopes)
            yield Admission(True), None
            return

        key = _Receipt("r:" + uuid4().hex, scopes)
        refund = "release" if pending else "rollback"
        decision = await unless_cancelled(
            self._admit("hold" if pending else "admit", key, tokens, usage),
            lambda decision: self._change(refund, key) if decision.accepted else None,
        )
        if not decision.accepted:
            yield decision, None
            return
        try:
            await anyio.lowlevel.checkpoint_if_cancelled()
            yield decision, key
            if pending:
                await self._change("commit", key)
                refund = "rollback"
                await anyio.lowlevel.checkpoint_if_cancelled()
        except BaseException:
            with anyio.CancelScope(shield=True):
                await self._change(refund, key)
            raise

    async def settle(self, key: _Receipt | None, actual: int) -> None:
        if type(actual) is not int or actual < 0:
            raise ValueError("Expected nonnegative integer tokens")
        if key is not None and any(tpm is not None for _, _, tpm in key.scopes):
            await self._change("settle", key, actual)
