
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

local function state_of(record)
    local state = string.sub(record, 65, 65)
    if (state == 'C' or state == 'U') and #record == 65 then return state end
    if (state == 'A' or state == 'R') and #record == 129 then return state end
    error('invalid marker')
end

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
