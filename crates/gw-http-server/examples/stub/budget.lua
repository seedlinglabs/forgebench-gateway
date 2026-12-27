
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
