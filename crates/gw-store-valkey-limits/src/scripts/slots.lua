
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
