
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
