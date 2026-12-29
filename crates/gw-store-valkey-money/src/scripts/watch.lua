-- Which holds of a month nobody will free. Beside the ledger, never in it: Python doesn't know
-- these two keys, and without them every hold counts as a running request.
--
-- KEYS: the ledger, the notes (a hash), the scopes that refused a request lately (a sorted set).
-- ARGV: the length of a window and of a lease in ms, then 'recent', or
--       'watch', a gateway, an amount it just gave up, and pairs of a scope and what it runs there.
--
-- Notes of a scope: 'd:' is what nobody will free. 'w:' is the open window: its start, the least
-- and the most that no gateway accounted for in it, and '|' before each gateway's running sum.
local key, side, recent = KEYS[1], KEYS[2], KEYS[3]
local time = redis.call('TIME')
local now = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)
local window, lease = tonumber(ARGV[1]), tonumber(ARGV[2])
local function text(n) return string.format('%.0f', n) end

if ARGV[3] == 'recent' then
    local last = text(now - 2 * window)
    local old = redis.call('ZRANGEBYSCORE', recent, '-inf', last)
    for i = 1, #old do redis.call('HDEL', side, 'w:' .. old[i]) end
    if #old > 0 then redis.call('ZREMRANGEBYSCORE', recent, '-inf', last) end
    return redis.call('ZREVRANGE', recent, 0, 1023)
end

local me, given = ARGV[4], tonumber(ARGV[5])
local fields, notes = {}, {}
for i = 6, #ARGV, 2 do
    fields[#fields+1] = ARGV[i]
    notes[#notes+1] = 'd:' .. ARGV[i]
    notes[#notes+1] = 'w:' .. ARGV[i]
end
local rows = redis.call('HMGET', key, unpack(fields))
notes = redis.call('HMGET', side, unpack(notes))
local write, clear = {}, {}
for i = 1, #fields do
    local held = tonumber(string.match(rows[i] or '', ':(%d+)$') or 0)
    local before = tonumber(notes[2 * i - 1] or 0)
    local dead = math.min(before + given, held)
    local note, own = notes[2 * i], tonumber(ARGV[5 + 2 * i])
    -- A gateway that gives up a hold in a scope where nobody waits needs no window.
    if note or given == 0 then
        local start, least, most, runs = string.match(note or '', '^(%d+):(%d+):(%d+)(.*)$')
        local rest, live = held - own, own > 0 and {'|', me, '=', text(own), '=', text(now + lease)} or {}
        for name, sum, till in string.gmatch(runs or '', '|(%w+)=(%d+)=(%d+)') do
            if name ~= me and tonumber(till) > now then
                rest = rest - tonumber(sum)
                live[#live+1] = '|' .. name .. '=' .. sum .. '=' .. till
            end
        end
        rest = math.max(rest, 0)
        start, least, most = tonumber(start or now), tonumber(least or rest), tonumber(most or rest)
        local age = now - start
        if age < 2 * window then
            least, most = math.min(least, rest), math.max(most, rest)
            -- What nobody accounted for during a whole window has no gateway any more.
            if age >= window then dead = math.max(least, math.min(dead, most)) end
        end
        if age >= window then start, least, most = now, rest, rest end
        write[#write+1] = 'w:' .. fields[i]
        write[#write+1] = text(start) .. ':' .. text(least) .. ':' .. text(most) .. table.concat(live)
    end
    if dead > 0 and dead ~= before then
        write[#write+1] = 'd:' .. fields[i]
        write[#write+1] = text(dead)
    elseif dead == 0 and before > 0 then
        clear[#clear+1] = 'd:' .. fields[i]
    end
end
if #write > 0 then
    redis.call('HSET', side, unpack(write))
    redis.call('EXPIRE', side, 3456000)
end
if #clear > 0 then redis.call('HDEL', side, unpack(clear)) end
return 'noted'
