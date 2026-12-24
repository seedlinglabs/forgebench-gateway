"""Optional standalone idempotency across replicas on one Valkey primary.

Inject an async register_script client with finite timeouts and a private,
deployment-specific namespace. Use the same capacities on every replica,
durable no-eviction storage and a reliable server clock. Loss of acknowledged
writes (including rollback, failover or deletion) can permit duplicate sends.
Stop all workers and reconcile offline after data loss. Crashes and ambiguous
writes can leave permanent active claims. Never reclaim them on a timer.

By default no response data goes to Valkey. A positive max_replay_bytes
explicitly enables plaintext buffered replies (base64 is only an encoding).
The budget counts original body bytes, excluding encoding and metadata. Replies
expire after one hour, but logs, backups and persistence may retain them longer.
Settled digests block reuse for 24 hours and are swept lazily on claims.
"""

from __future__ import annotations

import asyncio
import base64
import json
import logging
import secrets
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from hashlib import sha256
from typing import Protocol

import anyio

from .idempotency import (
    _MARKER_TTL, _MAX_BODY, _REPLAY_TTL, Conflict, Replay, _check_existing, _identity,
)
from .sqlite_idempotency import StorageError

_INSPECT_BATCH = 128
_INSPECT_LIMIT = 10_000
_INSPECT_TIMEOUT = 5

_MARKER_STATE = """local function state_of(record)
    local state = string.sub(record, 65, 65)
    if (state == 'C' or state == 'U') and #record == 65 then return state end
    if (state == 'A' or state == 'R') and #record == 129 then return state end
    error('invalid marker')
end
"""

# One slot per deployment. A marker is fingerprint + state + optional owner
# or reply checksum. A deadline of -1 keeps an active claim outside all sweeps.
# Lua errors do not roll back earlier commands. Check both indexes, retire
# ownership before caching, and charge before writing a reply.
_SCRIPT = """
local markers, deadlines, charges, response = unpack(KEYS)
local op, id, digest, owner, entries, bytes, marker_ms, replay_ms = unpack(ARGV)
local policy = table.concat({entries, bytes, marker_ms, replay_ms}, ':')
local clock = redis.call('TIME')
local now = clock[1] * 1000 + math.floor(clock[2] / 1000)
local configured = redis.call('HGET', markers, 'policy')
local count = redis.call('ZCARD', deadlines)
if not configured then
    if op ~= 'claim' or redis.call('EXISTS', markers, deadlines, charges, response) ~= 0 then
        error('missing policy')
    end
    redis.call('HSET', markers, 'policy', policy, 'used', '0')
elseif configured ~= policy or redis.call('HLEN', markers) ~= count + 2
    or redis.call('PTTL', markers) ~= -1 or redis.call('PTTL', deadlines) >= 0 then
    error('inconsistent idempotency store')
end

local function remove(field)
    redis.call('HDEL', markers, field)
    redis.call('ZREM', deadlines, field)
end

""" + _MARKER_STATE + """
local record = redis.call('HGET', markers, id)
local deadline = redis.call('ZSCORE', deadlines, id)
if (not record) ~= (not deadline) then error('missing marker or deadline') end
local active = digest .. 'A' .. owner
if op ~= 'claim' then
    if record ~= active then return 'stale' end
    if deadline ~= '-1' then error('expiring active claim') end
    if op == 'release' then
        remove(id)
        return 'settled'
    end
    if op ~= 'complete' and op ~= 'uncertain' then error('invalid operation') end
    local state = op == 'complete' and 'C' or 'U'
    redis.call('HSET', markers, id, digest .. state)
    redis.call('ZADD', deadlines, now + marker_ms, id)
    if op == 'complete' and ARGV[9] then
        -- The response key expires independently. Reclaim a bounded batch
        -- of byte charges before admitting a new reply. Old charges can
        -- temporarily reduce cache space, never marker capacity.
        local expired = redis.call('ZRANGEBYSCORE', charges, '-inf', now, 'LIMIT', 0, 64)
        local refund = 0
        for _, member in ipairs(expired) do
            refund = refund + tonumber(string.match(member, '^(%d+):'))
        end
        local used = tonumber(redis.call('HGET', markers, 'used'))
        if not used or used < refund or used > tonumber(bytes) then error('invalid charges') end
        if #expired > 0 then
            redis.call('ZREM', charges, unpack(expired))
            if refund > 0 then used = redis.call('HINCRBY', markers, 'used', -refund) end
        end
        local size, checksum, payload = ARGV[9], ARGV[10], ARGV[11]
        if used + tonumber(size) <= tonumber(bytes) then
            redis.call('HINCRBY', markers, 'used', size)
            redis.call('ZADD', charges, now + replay_ms, size .. ':' .. owner)
            redis.call('SET', response, payload, 'PX', replay_ms)
            redis.call('HSET', markers, id, digest .. 'R' .. checksum)
        end
    end
    return 'settled'
end

if record then
    local state = state_of(record)
    if state == 'A' and deadline ~= '-1' then error('expiring active claim') end
    if deadline == '-1' or tonumber(deadline) > now then
        if string.sub(record, 1, 64) ~= digest then return 'reused' end
        if state == 'A' or state == 'U' then return 'in_flight' end
        if state == 'R' and tonumber(deadline) - marker_ms + replay_ms > now then
            local payload = redis.call('GET', response)
            if payload then return {'replay', string.sub(record, 66), payload} end
        end
        return 'completed'
    end
    remove(id)
end

-- Also sweep unrelated markers. Never scan the namespace or evict live work.
local expired = redis.call('ZRANGEBYSCORE', deadlines, 0, now, 'LIMIT', 0, 64)
for _, field in ipairs(expired) do
    local old = redis.call('HGET', markers, field)
    if not old or state_of(old) == 'A' then error('invalid expiry') end
    remove(field)
end
if redis.call('ZCARD', deadlines) >= tonumber(entries) then return 'full' end
redis.call('HSET', markers, id, active)
redis.call('ZADD', deadlines, -1, id)
return {'claimed', owner}
"""

_INSPECT_SCRIPT = (
    "#!lua flags=no-writes\n"
    f"local batch, limit = {_INSPECT_BATCH}, {_INSPECT_LIMIT}\n"
    + _MARKER_STATE + """
local markers, deadlines, charges = unpack(KEYS)
local offset, as_of = tonumber(ARGV[1]), tonumber(ARGV[2])
if as_of == 0 then
    local clock = redis.call('TIME')
    as_of = clock[1] * 1000 + math.floor(clock[2] / 1000)
end
local policy = redis.call('HGET', markers, 'policy')
if not policy and redis.call('EXISTS', markers, deadlines, charges) == 0 then
    return {0, as_of, 0, 0}
end
local total = redis.call('ZCARD', deadlines)
if policy ~= ARGV[3] or total > tonumber(ARGV[4])
    or redis.call('HLEN', markers) ~= total + 2 or redis.call('HEXISTS', markers, 'used') ~= 1
    or redis.call('PTTL', markers) ~= -1 or redis.call('PTTL', deadlines) >= 0 then
    error('inconsistent idempotency store')
end
if total > limit then return 'limit' end

local page = redis.call('ZRANGE', deadlines, offset, offset + batch - 1, 'WITHSCORES')
local active, uncertain = 0, 0
for index = 1, #page, 2 do
    local field, deadline = page[index], tonumber(page[index + 1])
    if #field ~= 128 or string.find(field, '[^0-9a-f]') then error('invalid marker field') end
    local record = redis.call('HGET', markers, field)
    if not record then error('missing marker') end
    local state = state_of(record)
    if state == 'A' then
        if deadline ~= -1 then error('expiring active claim') end
        active = active + 1
    else
        if not deadline or deadline <= 0 or deadline >= 9007199254740992
            or deadline ~= math.floor(deadline) then error('invalid marker deadline') end
        if state == 'U' and deadline > as_of then uncertain = uncertain + 1 end
    end
end
return {total, as_of, active, uncertain}
"""
)


class _Client(Protocol):
    def register_script(self, script: str) -> Callable[..., Awaitable[object]]: ...


@dataclass(frozen=True, slots=True)
class ValkeyClaim:
    store: ValkeyIdempotencyStore
    key: str
    digest: str
    owner: str

    async def release(self) -> None:
        await self.store._run(self, "release")

    async def uncertain(self) -> None:
        await self.store._run(self, "uncertain")

    async def complete_stream(self) -> None:
        await self.store._run(self, "complete")

    async def complete(self, status: int, body: bytes, media_type: str) -> None:
        extra: tuple[str, ...] = ()
        if self.store._budget and _cacheable(status, body, media_type, self.store._budget):
            payload = json.dumps([status, base64.b64encode(body).decode("ascii"), media_type])
            extra = (str(len(body)), self._checksum(payload), payload)
        await self.store._run(self, "complete", *extra)

    def _checksum(self, payload: str) -> str:
        return sha256((self.key + self.digest + payload).encode("ascii")).hexdigest()


def _cacheable(status: int, body: bytes, media_type: str, budget: int) -> bool:
    return (
        type(status) is int and 200 <= status < 300
        and type(body) is bytes and len(body) <= min(_MAX_BODY, budget)
        and type(media_type) is str and 0 < len(media_type) <= 1024
        and media_type.isascii() and media_type.isprintable()
    )


def _ascii(value: object) -> str:
    if type(value) is bytes:
        return value.decode("ascii")
    if type(value) is str and value.isascii():
        return value
    raise ValueError("Invalid script reply")


class ValkeyIdempotencyStore:
    """Pass this store as idempotency_store to standalone.create_app.

    max_entries bounds all active and settled markers in the namespace.
    Only successful buffered replies up to 256 KiB with a printable ASCII
    media type of at most 1,024 characters are eligible for opt-in replay.
    """

    def __init__(
        self, client: _Client, namespace: str, *, max_entries: int = 10_000, max_replay_bytes: int = 0,
    ):
        if type(namespace) is not str or not namespace.strip():
            raise ValueError("Expected a nonempty namespace")
        if (type(max_entries) is not int or not 1 <= max_entries < 2**32
                or type(max_replay_bytes) is not int or not 0 <= max_replay_bytes < 2**53):
            raise ValueError("Invalid idempotency capacity")
        self._budget = max_replay_bytes
        self._policy = [str(max_entries), str(max_replay_bytes), str(_MARKER_TTL * 1000), str(_REPLAY_TTL * 1000)]
        self._prefix = "forgebench:idempotency:v1:{" + namespace.encode().hex() + "}:"
        self._client = client
        self._script = client.register_script(_SCRIPT)

    async def inspect_offline(self) -> dict[str, int]:
        """Count active claims and unexpired uncertain markers on the primary.

        Stop all workers and other namespace writers before inspecting. Pass the
        same capacities used by the writers. Batches use the first batch's server
        time and require a stable namespace. Empty namespaces return zero counts.
        Inspection fails above 10,000 stored markers, including expired markers,
        or after five seconds. Counts alone cannot confirm dispatch or billing.
        """
        keys = [self._prefix + suffix for suffix in ("markers", "deadlines", "charges")]
        policy = ":".join(self._policy)
        max_entries = int(self._policy[0])
        total, as_of = 0, 0
        active, uncertain = 0, 0
        try:
            with anyio.fail_after(_INSPECT_TIMEOUT):
                inspect = self._client.register_script(_INSPECT_SCRIPT)
                for offset in range(0, _INSPECT_LIMIT, _INSPECT_BATCH):
                    page = await inspect(keys=keys, args=[str(offset), str(as_of), policy, self._policy[0]])
                    if page in ("limit", b"limit"):
                        break
                    if type(page) is not list or len(page) != 4 or any(type(value) is not int for value in page):
                        raise ValueError
                    count, timestamp, active_batch, uncertain_batch = page
                    if (not 0 <= count <= min(max_entries, _INSPECT_LIMIT)
                            or not 0 < timestamp < 2**53
                            or (offset and (count != total or timestamp != as_of))
                            or min(active_batch, uncertain_batch) < 0
                            or active_batch + uncertain_batch > min(_INSPECT_BATCH, count - offset)):
                        raise ValueError
                    total, as_of = count, timestamp
                    active += active_batch
                    uncertain += uncertain_batch
                    if offset + _INSPECT_BATCH >= total:
                        return {"active": active, "uncertain": uncertain}
        except Exception:
            raise StorageError("Idempotency inspection unavailable or invalid") from None
        raise StorageError("Idempotency inspection exceeds the marker limit")

    async def claim(self, scope: str, key: str, fingerprint: str) -> ValkeyClaim | Replay:
        (caller, header), digest = _identity(scope, key, fingerprint)
        claim = ValkeyClaim(self, caller.hex() + header.hex(), digest.hex(), secrets.token_hex(32))
        return await self._run(claim, "claim")

    async def _run(self, claim: ValkeyClaim, op: str, *extra: str):
        worker = asyncio.create_task(self._execute(claim, op, *extra))
        try:
            return await asyncio.shield(worker)
        except asyncio.CancelledError:
            # Drain even on repeated cancellation. Only undo an acknowledged
            # new claim that could not have reached the dispatching caller.
            with anyio.CancelScope(shield=True):
                while not worker.done():
                    try:
                        await asyncio.shield(worker)
                    except asyncio.CancelledError:
                        continue
                    except Exception:
                        break
                try:
                    if worker.result() is claim:
                        await claim.release()
                except Conflict:
                    pass
                except (Exception, asyncio.CancelledError):
                    logging.getLogger(__name__).error("Cancelled idempotency write. Reconcile the active claim.")
            raise

    async def _execute(self, claim: ValkeyClaim, op: str, *extra: str):
        keys = [self._prefix + suffix for suffix in ("markers", "deadlines", "charges", "response:" + claim.key)]
        args = [op, claim.key, claim.digest, claim.owner, *self._policy, *extra]
        try:
            result = await self._script(keys=keys, args=args)
        except Exception:
            raise StorageError("Idempotency storage unavailable") from None
        try:
            if op != "claim":
                if _ascii(result) in ("settled", "stale"):
                    return
            elif type(result) is list:
                if len(result) == 2 and _ascii(result[0]) == "claimed" and _ascii(result[1]) == claim.owner:
                    return claim
                if self._budget and len(result) == 3 and _ascii(result[0]) == "replay":
                    checksum, payload = _ascii(result[1]), _ascii(result[2])
                    if len(payload) <= 2 * _MAX_BODY and checksum == claim._checksum(payload):
                        status, encoded, mime = json.loads(payload)
                        body = base64.b64decode(encoded, validate=True)
                        if _cacheable(status, body, mime, self._budget):
                            return Replay(status, body, mime)
            else:
                code = _ascii(result)
                if code == "full":
                    raise Conflict(503, "idempotency_unavailable", "Idempotency key store is full. Nothing was sent.")
                if code in ("reused", "in_flight", "completed"):
                    return _check_existing(code != "reused", code == "completed", None)
        except (TypeError, ValueError, RecursionError):
            pass
        raise StorageError("Invalid idempotency storage reply")
