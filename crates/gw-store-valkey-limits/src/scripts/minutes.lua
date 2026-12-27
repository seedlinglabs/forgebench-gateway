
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
