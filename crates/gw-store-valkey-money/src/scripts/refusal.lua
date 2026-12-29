    if exceeded then
        -- Why, for the client. The native gateway puts this block in place of the line that only
        -- says 'exceeded'. Nothing here changes a balance, and a request that fits never runs it.
        local large
        for i = 3, #fields do
            local limit = tonumber(limits[i])
            if estimate > limit and (not large or limit < large) then large = limit end
        end
        if large then return string.format('large:%.0f', large) end
        local side, found = string.gsub(key, ':month:(%d%d%d%d%-%d%d)$', ':waits:%1')
        if not calendar or found == 0 then return 'exceeded' end
        -- What nobody will free, by the notes of watch.lua. Without them all holds are running.
        local names = {}
        for i = 3, #fields do names[i - 2] = 'd:' .. fields[i] end
        local notes = redis.pcall('HMGET', side, unpack(names))
        local dead, mine = {}, {}
        for i = 3, #fields do
            dead[i] = math.min(amount(notes[i - 2]) or 0, pending[i])
            local period = string.match(fields[i], '^s:([^:]+):client:')
            if period then mine[period] = pending[i] - dead[i] end
        end
        local reason, asked = 'busy:own', {}
        for i = 3, #fields do
            local rest = tonumber(limits[i]) - spent[i]
            if estimate > rest - pending[i] then
                local lost = estimate > rest - dead[i]
                -- Look again at those that count as lost, because an operator may have freed them.
                if not lost or dead[i] > 0 then
                    asked[#asked+1] = string.format('%.0f', now * 1000)
                    asked[#asked+1] = fields[i]
                end
                local own = mine[string.match(fields[i], '^s:([^:]+):') or ''] or 0
                if lost then
                    reason = 'exceeded'
                elseif reason == 'busy:own' and estimate > rest - pending[i] + own then
                    reason = 'busy'
                end
            end
        end
        if #asked > 0 then
            redis.pcall('ZADD', side .. ':recent', unpack(asked))
            redis.pcall('EXPIRE', side .. ':recent', 86400)
        end
        return reason
    end
