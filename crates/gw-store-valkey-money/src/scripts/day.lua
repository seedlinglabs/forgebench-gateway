-- Another UTC day is the only reason to refuse: midnight passed on the way, or the two clocks
-- differ. Say so with this clock, and the gateway takes an ID of the right day and asks once more.
-- The native gateway puts this block in place of the line that checks the key, which ends it. The
-- day comes first, because the other month may not exist yet or any more. Nothing is written, and
-- an attempt that the ledger already knows keeps its answers.
if calendar and op == 'reserve' and (now < first or now >= last)
    and not redis.call('HGET', key, ARGV[2]) then
    return string.format('day:%.0f', now)
end
if redis.call('PTTL', key) ~= -1 then return 'unavailable' end
