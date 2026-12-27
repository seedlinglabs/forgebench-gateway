"""An in-memory model of the calendar budget script, and a loop with virtual time."""

import asyncio
import re

MAX = 2**53 - 1


def amount(raw):
    if raw is None or not re.fullmatch(rb"0|[1-9][0-9]{0,15}", raw) or int(raw) > MAX:
        return None
    return int(raw)


class Ledger:
    """Follow _SCRIPT step by step in calendar mode, on one dict per hash key."""

    def __init__(self, clock):
        self.clock = clock
        self.data = {}

    def run(self, keys, args):
        key = keys[0] if type(keys[0]) is bytes else keys[0].encode()
        args = [a if type(a) is bytes else str(a).encode() for a in args]
        reply = self._run(key, args)
        return reply.encode() if type(reply) is str else reply

    def _run(self, key, args):
        month, first, last, op, *rest = args
        assert month == b"month"
        first, last, now = int(first), int(last), int(self.clock())
        op = op.decode()
        if op == "provision":
            if now >= last:
                return "unavailable"
            if key in self.data:
                return "exists"
            self.data[key] = {b"budget:month:v1": b"0:1:" + key}
            return "created"
        table = self.data.get(key)
        if table is None:
            return "unavailable"
        size = len(table)
        marker = table.get(b"budget:month:v1", b"")
        state = marker.partition(b":")[0]
        sealed = state == b"sealed"
        outstanding = 0 if sealed else amount(state)

        def identity():
            return (b"sealed" if sealed else b"%d" % outstanding) + b":%d:" % size + key

        if outstanding is None or outstanding >= size or marker != identity():
            return "unavailable"
        if op == "seal":
            if now < last:
                return "unavailable"
            if outstanding:
                return "pending"
            sealed = True
            table[b"budget:month:v1"] = identity()
            return "sealed"
        attempt, estimate, actual, terms, *scopes = rest
        fields, limits = scopes[::2], [int(n) for n in scopes[1::2]]
        cost = int(estimate)
        balances, exceeded = [], False
        for field, limit in zip(fields, limits, strict=True):
            used = held = 0
            if field in table:
                cap, used, held = map(int, table[field].split(b":"))
                if cap != limit or held > limit:
                    return "unavailable"
            else:
                size += 1
            exceeded |= cost > limit - held - used
            balances.append([used, held])
        if op == "snapshots":
            return [n for pair in balances for n in pair]
        entry = table.get(attempt)
        terms = estimate + b":" + terms
        if entry is not None:
            prior, _, original = entry.partition(b":")
            if original != terms:
                return "conflict"
            if op in ("inspect", "correlate", "lookup"):
                if not prior and not outstanding:
                    return "unavailable"
                for field, (used, held) in zip(fields, balances, strict=True):
                    if field not in table or (used < int(prior) if prior else held < cost):
                        return "unavailable"
                if prior:
                    return b"actual:" + prior
                if op == "inspect":
                    return "pending"
                pair = table.get(b"r:" + attempt)
                if op == "lookup":
                    if pair and pair != b"?" and len(pair) <= 64 and table.get(b"i:" + pair) == attempt:
                        return b"hint:" + pair
                    return "pending"
                proposed, index = actual, b"i:" + actual
                owner = table.get(index)
                size += (pair is None) + (owner is None)
                if pair and pair != proposed:
                    proposed = b"?"
                if owner and owner != attempt:
                    owner = b"?"
                table.update({
                    b"budget:month:v1": identity(), b"r:" + attempt: proposed, index: owner or attempt,
                })
                return "pending"
            if op == "reserve":
                return "replay"
            if not actual or actual == prior:
                return "settled"
            if prior:
                return "conflict"
        else:
            if op != "reserve":
                return "missing"
            if sealed or not first <= now < last:
                return "unavailable"
            if exceeded:
                return "exceeded"
            size += 1
        if sealed:
            return "unavailable"
        outstanding += 1 if op == "reserve" else -1
        if outstanding < 0:
            return "unavailable"
        for field, pair in zip(fields, balances, strict=True):
            if op == "reserve":
                pair[1] += cost
            else:
                if field not in table or pair[1] < cost:
                    return "unavailable"
                if int(actual) > MAX - pair[0]:
                    return "overflow"
                pair[1] -= cost
                pair[0] += int(actual)
        table[b"budget:month:v1"] = identity()
        table[attempt] = actual + b":" + terms
        for field, limit, (used, held) in zip(fields, limits, balances, strict=True):
            table[field] = b"%d:%d:%d" % (limit, used, held)
        return "fresh" if op == "reserve" else "settled"

    def split(self, keys, args):
        """Follow _SPLIT, the allowance's own script."""
        key = keys[0] if type(keys[0]) is bytes else keys[0].encode()
        args = [a if type(a) is bytes else str(a).encode() for a in args]
        allowance, estimate, spent, terms, count, *pairs = args
        pairs = list(zip(pairs[::2], pairs[1::2], strict=True))
        scopes, requests = pairs[:int(count)], pairs[int(count):]
        table = self.data.get(key)
        if table is None:
            return b"unavailable"
        size, marker = len(table), table.get(b"budget:month:v1", b"")
        state, _, identity = marker.partition(b":")
        if identity != b"%d:" % size + key:
            return b"unavailable"
        if (entry := table.get(allowance)) is None:
            return b"missing"
        prior, _, original = entry.partition(b":")
        if original != estimate + b":" + terms:
            return b"conflict"
        if prior:
            same = all(table.get(field, b"").partition(b":")[2] == cost + b":" + terms for field, cost in requests)
            return b"settled" if prior == spent and same else b"conflict"
        outstanding = amount(state)
        if not outstanding or outstanding >= size:
            return b"unavailable"
        unresolved = sum(int(cost) for _, cost in requests)
        if any(field in table for field, _ in requests) or unresolved > int(estimate):
            return b"conflict"
        write = {field: b":" + cost + b":" + terms for field, cost in requests}
        for field, limit in scopes:
            cap, used, held = table.get(field, b"::").split(b":")
            if cap != limit or not int(estimate) <= int(held) <= int(limit):
                return b"unavailable"
            if int(used) + int(spent) > MAX:
                return b"overflow"
            write[field] = b"%b:%d:%d" % (cap, int(used) + int(spent), int(held) - int(estimate) + unresolved)
        write[allowance] = spent + b":" + original
        write[b"budget:month:v1"] = b"%d:%d:" % (outstanding - 1 + len(requests), size + len(requests)) + key
        table.update(write)
        return b"settled"

    def attempts(self):
        """Every attempt as {ID: (estimate, actual or None)}."""
        found = {}
        for table in self.data.values():
            for field, value in table.items():
                if field.startswith(b"a:"):
                    actual, estimate, _ = value.split(b":", 2)
                    found[field[2:].decode()] = int(estimate), int(actual) if actual else None
        return found

    def balances(self, scopes=None):
        """Scopes as {name: (limit, committed, held)}, or every one by default."""
        fields = {b"s:" + scope.encode() for scope in scopes} if scopes is not None else None
        return {
            field[2:].decode(): tuple(map(int, table[field].split(b":")))
            for table in self.data.values()
            for field in (table if fields is None else fields & table.keys()) if field.startswith(b"s:")
        }


class VirtualLoop(asyncio.SelectorEventLoop):
    """Advance time to the next timer instead of waiting for it."""

    def __init__(self):
        super().__init__()
        self.now = 0.0
        poll = self._selector.select

        def select(timeout=None):
            if timeout is None:
                raise RuntimeError("Every task is waiting forever")
            self.now += max(timeout, 0)
            return poll(0)

        self._selector.select = select

    def time(self):
        return self.now


def run(main):
    with asyncio.Runner(loop_factory=VirtualLoop) as runner:
        return runner.run(main)
