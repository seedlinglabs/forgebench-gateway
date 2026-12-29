#!lua flags=no-writes
local batch, limit = 128, 10000
local function state_of(record)
    local state = string.sub(record, 65, 65)
    if (state == 'C' or state == 'U') and #record == 65 then return state end
    if (state == 'A' or state == 'R') and #record == 129 then return state end
    error('invalid marker')
end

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
