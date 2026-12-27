"""Check worker allowances against a model of the budget script, with faults."""

import asyncio
import json
import math
import os
import random
import unittest
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from time import time
from unittest import mock

try:
    from lupa import lua51
except ImportError:
    lua51 = None

from budget_model import Ledger, VirtualLoop, run

from forgebench_gateway.gateway_core import budget_evidence, valkey_budget
from forgebench_gateway.gateway_core.budget import BudgetConflict, BudgetExceeded, Hold
from forgebench_gateway.gateway_core.errors import ConfigurationError, GatewayError
from forgebench_gateway.gateway_core.policy import load_policy
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.gateway_core.valkey_allowance import _MARGIN, TAG, AllowanceBudget, OwnedClient
from forgebench_gateway.gateway_core.valkey_budget import ValkeyCalendarBudget, provision_month, seal_month

NOON = datetime(2026, 5, 14, 12, tzinfo=timezone.utc).timestamp()
SCOPES = {"client:a": 0, "client:b": 0, "team:t": 0}
SEEDS = int(os.environ.get("ALLOWANCE_SEEDS", "6"))
FIRST = int(os.environ.get("ALLOWANCE_FIRST_SEED", "0"))


def label(now):
    return datetime.fromtimestamp(now, timezone.utc).strftime("%Y-%m:%d:")


class Client:
    """One worker's connection. Faults can hit before, after or long before a commit."""

    def __init__(self, world, rng=None, faults=0.0, late=False):
        self.world, self.rng = world, rng
        self.faults, self.late = faults, late
        self.dead = False
        self.block = None
        self.calls = []
        self.owned = set()

    def register_script(self, _script):
        async def call(*, keys, args):
            if self.dead:
                await asyncio.Event().wait()
            op = args[3] if args[0] == "month" else args[0]
            op = op.decode() if type(op) is bytes else op
            self.calls.append(op)
            if self.block is not None:
                await self.block(op, args[4] if len(args) > 4 else b"")
            roll = 1.0
            if self.rng is not None:
                await asyncio.sleep(self.rng.expovariate(2000))
                roll = self.rng.random()
            if roll < self.faults / 2:
                await asyncio.sleep(2)
                raise ConnectionError("Request lost")
            if self.late and roll < self.faults * .75:
                asyncio.get_running_loop().call_later(4, self.world.execute, self, op, keys, args)
                await asyncio.sleep(2)
                raise ConnectionError("Committed after the timeout")
            reply = self.world.execute(self, op, keys, args)
            if self.rng is not None:
                await asyncio.sleep(self.rng.expovariate(2000))
            if roll < self.faults:
                await asyncio.sleep(2)
                raise ConnectionError("Reply lost")
            return reply
        return call


class World:
    """The shared ledger, and what really happened to every admitted request."""

    def __init__(self, loop, start=NOON, limits=None, strict=True):
        self.now = lambda: start + loop.time()
        self.ledger = Ledger(self.now)
        self.limits = limits
        self.strict = strict
        self.spend = {}
        self.requests = {}
        self.checks = 0

    def execute(self, client, op, keys, args):
        reply = self.ledger.run(keys, args)
        if op == "reserve" and reply == b"fresh":
            client.owned.add(args[4][2:].decode())
        self.check()
        return reply

    def check(self):
        self.checks += 1
        balances = self.ledger.balances(self.spend)
        for scope, truth in self.spend.items():
            limit, committed, held = balances[scope]
            assert held <= limit, (scope, balances)
            # Every outstanding estimate and known charge is covered in the ledger.
            assert truth <= committed + held, (scope, truth, balances[scope])
            assert not self.strict or committed + held <= limit, (scope, balances[scope])

    def admitted(self, name, hold):
        assert hold.attempt not in self.requests
        self.requests[hold.attempt] = [name, hold.estimate, None]
        self._add(name, hold, hold.estimate)
        self.check()

    def finished(self, name, hold, actual):
        """Overages are only visible once settled, so count them up to the estimate."""
        self.requests[hold.attempt][2] = actual
        if actual is not None and actual < hold.estimate:
            self._add(name, hold, actual - hold.estimate)

    def _add(self, name, hold, value):
        for period in (hold.attempt[:7] + "-" + hold.attempt[8:10], hold.attempt[:7]):
            for scope in ("client:" + name, "team:t"):
                key = f"{period}:{scope}"
                self.spend[key] = self.spend.get(key, 0) + value


def store(client, name, limits):
    caps = [{scope: period[scope] for scope in ("client:" + name, "team:t")} for period in limits]
    return ValkeyCalendarBudget(client, "test", daily=caps[0], monthly=caps[1])


class Worker:
    def __init__(self, world, client, limits, skew=0.0, exact=False):
        self.world, self.client = world, client
        self.clock = lambda: world.now() + skew
        self.stores = {}
        for name in "ab":
            inner = store(client, name, limits)
            self.stores[name] = inner if exact else AllowanceBudget(inner, clock=self.clock)
        self.exact = exact
        self.tasks = set()
        self.count = 0
        self.direct = set()

    def books(self):
        for budget in () if self.exact else self.stores.values():
            for allowance in {id(a): a for a, _ in budget._local.values()}.values():
                held = [h for a, h in budget._local.values() if a is allowance]
                assert allowance.count == len(held)
                assert allowance.free == (
                    allowance.hold.estimate - allowance.spent - sum(h.estimate for h in held)
                )
                assert all(h.attempt[:11] == allowance.label for h in held)

    async def request(self, rng, name, estimate, seconds, actual, evidence):
        self.count += 1
        hold = Hold(label(self.clock()) + f"{id(self) % 2**40:010x}{self.count:022x}", estimate)
        budget = self.stores[name]
        try:
            if not await budget.reserve(hold):
                raise AssertionError("Unexpected replay")
        except (BudgetExceeded, GatewayError):
            return
        self.world.admitted(name, hold)
        if self.exact or hold.attempt not in budget._local:
            self.direct.add(hold.attempt)
        self.books()
        try:
            await asyncio.sleep(seconds)
        except asyncio.CancelledError:
            if self.client.dead:
                raise
            actual = None
        self.world.finished(name, hold, actual)
        if not self.exact and hold.attempt not in budget._local:
            self.direct.add(hold.attempt)  # It has its own hold by now, settled on today's path.
        try:
            if actual is None and evidence:
                await budget.record_request(hold, "openai", evidence)
            else:
                await budget.settle(hold, actual)
        except GatewayError:
            pass
        self.books()
        self.world.check()

    def crash(self):
        self.client.dead = True
        for budget in () if self.exact else self.stores.values():
            self.tasks |= budget._tasks
            for allowance in {id(a): a for a, _ in budget._local.values()}.values():
                if allowance.timer:
                    allowance.timer.cancel()
            if budget._current and budget._current.timer:
                budget._current.timer.cancel()
        for task in self.tasks:
            task.cancel()

    async def close(self):
        if not self.exact:
            await asyncio.gather(*(budget.aclose() for budget in self.stores.values()))


async def simulate(seed, *, start=NOON, overage=False, late=False, tight=False):
    rng = random.Random(seed)
    loop = asyncio.get_running_loop()
    size = rng.choice((30_000, 100_000)) if tight else 10**9
    limits = [{scope: size * k for scope, k in zip(SCOPES, (2, 1, 2))} for k in (1, 3)]
    limits[1] = {scope: 2 * n for scope, n in limits[1].items()}
    world = World(loop, start, limits, strict=not overage)
    setup = Client(world)
    for month in {label(start)[:7], label(start + 86400)[:7]}:
        await provision_month(setup, "test", month)
    faults = rng.choice((0, .01, .1))
    workers = [
        Worker(world, Client(world, rng, faults, late), limits, skew=rng.uniform(-5, 5), exact=i == 3)
        for i in range(4)
    ]
    crashed = set()

    async def load(worker):
        rate = rng.choice((20, 80))
        while loop.time() < 12:
            await asyncio.sleep(rng.expovariate(rate))
            if worker.client.dead:
                return
            estimate = rng.choice((0, 10, 100, 100, 100, 900))
            most = 3 * estimate if overage else estimate
            actual = None if rng.random() < .04 else rng.randint(0, most)
            evidence = f"req_{rng.getrandbits(128):032x}" if rng.random() < .7 else None
            seconds = rng.choice((.001, .05, .05, .3, rng.uniform(0, 9)))
            task = loop.create_task(worker.request(rng, rng.choice("aab"), estimate, seconds, actual, evidence))
            worker.tasks.add(task)
            if rng.random() < .02:
                loop.call_later(rng.uniform(0, .5), task.cancel)

    async def chaos():
        await asyncio.sleep(rng.uniform(2, 10))
        victim = workers[0]
        if rng.random() < .7:
            crashed.add(victim)
            victim.crash()
        await asyncio.sleep(rng.uniform(0, 2))
        if not late:  # A deadline during an outage can leave holds pending.
            workers[1].client.faults = 0
        await workers[1].close()

    await asyncio.gather(chaos(), *(load(w) for w in workers))
    for worker in workers:
        if worker not in crashed:
            results = await asyncio.gather(*worker.tasks, return_exceptions=True)
            errors = [r for r in results if isinstance(r, Exception)]
            assert not errors, errors
    for worker in workers:
        worker.client.faults = 0
    await asyncio.sleep(20)
    for worker in workers:
        if worker not in crashed:
            await worker.close()
    world.check()
    return world, workers, crashed


def settled_once(test, world, workers, crashed):
    """Match each request with one ledger entry, or with its worker's allowances."""
    entries = world.ledger.attempts()
    pooled = 0
    for worker in workers:
        if worker in crashed:
            continue
        mine = {a: r for a, r in world.requests.items() if a[11:21] == f"{id(worker) % 2**40:010x}"}
        pool = 0
        for attempt, (_, estimate, actual) in mine.items():
            if attempt not in entries:
                test.assertNotIn(attempt, worker.direct)
                test.assertIsNotNone(actual, "Unknown usage lost its hold")
                pool += actual
                pooled += 1
            elif attempt in worker.direct:  # Today's path can lose a settlement.
                test.assertIn(entries[attempt], ((estimate, actual), (estimate, None)))
            else:
                test.assertEqual(entries[attempt], (estimate, actual))
        leases = [entries[a] for a in worker.client.owned if a[11:].startswith(TAG)]
        test.assertTrue(all(actual is not None for _, actual in leases), "Allowance left pending")
        test.assertEqual(sum(actual for _, actual in leases), pool)
    return pooled


class ScriptTest(unittest.TestCase):
    @unittest.skipIf(lua51 is None, "Install lupa to compare the model with the real script")
    def test_model_matches_the_lua_script(self):
        now = [NOON]
        ledger, real = Ledger(lambda: now[0]), {}
        lua = lua51.LuaRuntime(encoding=None)

        def call(name, *args):
            if name == b"TIME":
                return lua.table(b"%d" % now[0], b"0")
            table = real.get(args[0])
            if name == b"EXISTS":
                return int(table is not None)
            if name == b"PTTL":
                return -2 if table is None else -1
            if name == b"HLEN":
                return len(table or {})
            if name == b"HGET":
                return (table or {}).get(args[1], False)
            if name == b"HMGET":
                return lua.table(*((table or {}).get(f, False) for f in args[1:]))
            assert name == b"HSET", name
            real.setdefault(args[0], {}).update(zip(args[1::2], args[2::2], strict=True))

        lua.globals()[b"redis"] = lua.table_from({b"call": call})
        script = lua.execute(b"return function(KEYS, ARGV) " + valkey_budget._SCRIPT.encode() + b" end")
        replies = set()

        class Both:
            def register_script(self, _script):
                async def run_both(*, keys, args):
                    args = [a if type(a) is bytes else a.encode() for a in args]
                    reply = script(lua.table(*keys), lua.table(*args))
                    if lua51.lua_type(reply) == "table":
                        reply = list(reply.values())
                    assert ledger.run(keys, args) == reply, (args, reply)
                    assert ledger.data == real
                    replies.add(reply if type(reply) is bytes else b"totals")
                    return reply
                return run_both

        async def main():
            rng = random.Random(1)
            client = Both()
            await provision_month(client, "test", "2026-05")
            limits = [{"client:a": 900, "team:t": 1500}, {"client:a": 4000, "team:t": 5000}]
            budget = store(client, "a", limits)
            for _ in range(20_000):
                now[0] += rng.expovariate(1 / 60)
                day = datetime.fromtimestamp(now[0] - rng.choice((0, 0, 0, 86400)), timezone.utc)
                hold = Hold(day.strftime("%Y-%m:%d:") + str(rng.randrange(60)), rng.choice((0, 9, 9, 9, 200)))
                work = rng.choice((
                    lambda: budget.reserve(hold), lambda: budget.settle(hold, rng.choice((None, 0, 5, 20))),
                    lambda: budget.inspect(hold), lambda: budget.inspect_request(hold),
                    lambda: budget.record_request(hold, "openai", f"req_{rng.randrange(90):032x}"),
                    lambda: budget.for_day(day.date()).snapshots(),
                ))
                try:
                    await work()
                except (GatewayError, BudgetExceeded, BudgetConflict, KeyError):
                    pass
            now[0] = NOON + 40 * 86400
            for attempt, (estimate, actual) in ledger.attempts().items():
                if actual is None:
                    with self.assertRaises(RuntimeError):
                        await seal_month(client, "test", "2026-05")
                    await budget.settle(Hold(attempt, estimate), 1)
            await seal_month(client, "test", "2026-05")

        asyncio.run(main())
        self.assertLessEqual({
            b"fresh", b"replay", b"settled", b"exceeded", b"conflict", b"missing", b"pending", b"unavailable",
            b"totals", b"created", b"sealed",
        }, replies)
        self.assertTrue(any(r.startswith(b"hint:") for r in replies))


class RandomTest(unittest.TestCase):
    def test_random_schedules(self):
        """Estimates never exceed a limit, and each request settles exactly once."""
        pooled = checks = 0
        for seed in range(FIRST, FIRST + SEEDS):
            for tight in (False, True):
                with self.subTest(seed=seed, tight=tight):
                    world, workers, crashed = run(simulate(seed, tight=tight))
                    checks += world.checks
                    if not tight:
                        pooled += settled_once(self, world, workers, crashed)
        self.assertGreater(pooled, 100 * SEEDS)
        self.assertGreater(checks, 1000 * SEEDS)

    def test_overages(self):
        for seed in range(FIRST, FIRST + SEEDS // 2):
            with self.subTest(seed=seed):
                settled_once(self, *run(simulate(seed, overage=True)))
                run(simulate(seed, overage=True, tight=True))

    def test_commits_after_the_timeout(self):
        """These can strand extra money in a hold, but never free any."""
        for seed in range(FIRST, FIRST + SEEDS // 2):
            with self.subTest(seed=seed):
                run(simulate(seed, late=True, tight=seed % 2 == 0))

    def test_day_and_month_rollover(self):
        for seed in range(FIRST, FIRST + SEEDS // 2):
            for day in (datetime(2026, 5, 15, tzinfo=timezone.utc), datetime(2026, 6, 1, tzinfo=timezone.utc)):
                before = random.Random(seed).choice((3, 6, 33, 36))
                with self.subTest(seed=seed, day=day, before=before):
                    settled_once(self, *run(simulate(seed, start=day.timestamp() - before)))


class DirectTest(unittest.TestCase):
    """Fixed schedules for the cases that matter most."""

    def scenario(self, body, *, start=NOON, limit=10**6):
        async def main():
            loop = asyncio.get_running_loop()
            limits = [{scope: limit for scope in SCOPES}] * 2
            world = World(loop, start, limits)
            await provision_month(Client(world), "test", label(start)[:7])
            client = Client(world)
            budget = AllowanceBudget(store(client, "a", limits), clock=world.now)
            count = 0

            def hold(estimate=10):
                nonlocal count
                count += 1
                return Hold(label(world.now()) + f"{count:032x}", estimate)

            async def warm():
                for _ in range(4):
                    first = hold()
                    self.assertTrue(await budget.reserve(first))
                    await budget.settle(first, 10)
                await asyncio.sleep(.01)
                self.assertIsNotNone(budget._current)
                client.calls.clear()

            await body(world, client, budget, hold, warm)
        run(main())

    def test_busy_requests_need_no_round_trip(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            a, b = hold(), hold()
            self.assertTrue(await budget.reserve(a))
            self.assertTrue(await budget.reserve(b))
            self.assertFalse(await budget.reserve(a))
            with self.assertRaises(BudgetConflict):
                await budget.reserve(Hold(a.attempt, 11))
            with self.assertRaises(BudgetConflict):
                await budget.settle(Hold(a.attempt, 11), 1)
            await budget.settle(a, 3)
            with self.assertRaises(KeyError):
                await budget.settle(a, 3)
            client.calls.clear()
            await budget.settle(b, 4)
            self.assertEqual(client.calls, [])
            await budget.aclose()
            self.assertEqual(client.calls, ["settle"])
            self.assertEqual(sum(v for _, v in world.ledger.attempts().values()), 47)
            await budget.aclose()
            c = hold()
            self.assertTrue(await budget.reserve(c))
            self.assertIn(c.attempt, world.ledger.attempts())
        self.scenario(body)

    def test_unknown_usage_gets_its_own_hold_before_release(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            lost = hold()
            await budget.reserve(lost)
            request = "req_" + "a" * 32
            await budget.record_request(lost, "openai", request)
            self.assertEqual(client.calls, ["reserve", "correlate"])
            inner = budget._exact
            self.assertEqual(
                await inner.inspect_request(lost), (None, {"provider": "openai", "provider_request_id": request}),
            )
            await budget.aclose()
            pending = {a for a, (_, v) in world.ledger.attempts().items() if v is None}
            self.assertEqual(pending, {lost.attempt})
        self.scenario(body)

    def test_a_refused_move_keeps_the_allowance(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            lost = hold()
            await budget.reserve(lost)
            other = store(Client(world), "a", world.limits)
            room = (await other.for_day(datetime.fromtimestamp(NOON, timezone.utc).date()).snapshots())[0].remaining
            filler = hold(room)
            await other.reserve(filler)
            await budget.settle(lost, None)
            self.assertNotIn(lost.attempt, world.ledger.attempts())
            await asyncio.sleep(10)
            self.assertIsNone(next(v for a, (_, v) in world.ledger.attempts().items() if TAG in a))
            await other.settle(filler, 0)
            await asyncio.sleep(10)
            entries = world.ledger.attempts()
            self.assertEqual(entries[lost.attempt], (10, None))
            self.assertIsNotNone(next(v for a, (_, v) in entries.items() if TAG in a))
        self.scenario(body)

    def test_usage_arriving_during_an_ambiguous_move(self):
        for commits in (False, True):
            async def body(world, client, budget, hold, warm):
                await warm()
                slow = hold()
                await budget.reserve(slow)

                async def lose(op, attempt):
                    if attempt == b"a:" + slow.attempt.encode():
                        client.block = None
                        if commits:
                            await budget._exact.reserve(slow)
                        raise ConnectionError

                client.block = lose
                while client.block is not None:
                    self.assertLess(world.now(), NOON + 20)
                    await asyncio.sleep(.001)
                await budget.settle(slow, 7)
                await asyncio.sleep(10)
                entries = world.ledger.attempts()
                self.assertEqual(sum(v for _, v in entries.values()), 47)
                self.assertEqual(entries.get(slow.attempt), (10, 7) if commits else None)
            with self.subTest(commits=commits):
                self.scenario(body)

    def test_ambiguous_allowance_is_released_and_never_used(self):
        for commits in (False, True):
            async def body(world, client, budget, hold, _warm):
                lost = []

                async def lose(op, attempt):
                    if op == "reserve" and TAG.encode() in attempt and not lost:
                        lost.append(attempt[2:].decode())
                        if commits:
                            await budget._exact.reserve(Hold(lost[0], 80))
                        raise ConnectionError

                client.block = lose
                for _ in range(4):
                    first = hold()
                    await budget.reserve(first)
                    await budget.settle(first, 10)
                await asyncio.sleep(.5)
                self.assertIsNone(budget._current)
                self.assertEqual(world.ledger.attempts().get(lost[0]), (80, 0) if commits else None)
            with self.subTest(commits=commits):
                self.scenario(body)

    def test_overage_beyond_the_allowance_reports_at_once(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            a, b = hold(), hold()
            await budget.reserve(a)
            await budget.reserve(b)
            await budget.settle(a, 500)
            await asyncio.sleep(.01)
            entries = world.ledger.attempts()
            self.assertEqual(entries[b.attempt], (10, None))
            self.assertIn(500, [v for _, v in entries.values()])
            await budget.settle(b, 9)
            self.assertEqual(world.ledger.attempts()[b.attempt], (10, 9))
        self.scenario(body)

    def test_no_allowance_near_midnight(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            loop = asyncio.get_running_loop()
            lost = hold()
            await budget.reserve(lost)
            while loop.time() < 40:
                item = hold()
                await budget.reserve(item)
                if item.attempt in budget._local:
                    self.assertFalse(10 <= loop.time() < 40)
                await budget.settle(item, 1)
                await asyncio.sleep(.02)
            # The request that outlived its allowance has a hold on its own day.
            self.assertEqual(world.ledger.attempts()[lost.attempt], (10, None))
            await budget.settle(lost, 2)
            await budget.aclose()
            self.assertTrue(all(v is not None for _, v in world.ledger.attempts().values()))
        midnight = math.ceil(NOON / 86400) * 86400
        self.scenario(body, start=midnight - _MARGIN - 10)

    def test_outage_across_midnight_keeps_the_allowance(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            lost, slow = hold(), hold()
            await budget.reserve(lost)
            await budget.reserve(slow)

            async def down(*_):
                raise ConnectionError

            client.block = down
            with self.assertRaises(GatewayError):
                await budget.record_request(lost, "openai", "req_" + "b" * 32)
            await asyncio.sleep(60)
            client.block = None
            await asyncio.sleep(20)
            await budget.settle(slow, 5)
            await asyncio.sleep(10)
            entries = world.ledger.attempts()
            self.assertNotIn(lost.attempt, entries)
            pending = [a for a, (_, v) in entries.items() if v is None]
            self.assertEqual([TAG in a for a in pending], [True])
            await budget.aclose()
        midnight = math.ceil(NOON / 86400) * 86400
        with self.assertLogs("forgebench_gateway", "WARNING") as logs:
            self.scenario(body, start=midnight - _MARGIN - 10)
        self.assertIn("Known spend", logs.output[0])

    def test_a_queue_of_moves_does_not_delay_replies(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            loop = asyncio.get_running_loop()
            for _ in range(3):
                for _ in range(300):
                    item = hold()
                    await budget.reserve(item)
                    await budget.settle(item, 10)
                await asyncio.sleep(.75)
            lost = [hold() for _ in range(200)]
            for item in lost:
                await budget.reserve(item)
                self.assertIn(item.attempt, budget._local)

            async def down(*_):
                await asyncio.sleep(2)
                raise ConnectionError

            client.block = down
            start = loop.time()
            results = await asyncio.gather(*(budget.settle(item, None) for item in lost), return_exceptions=True)
            self.assertTrue(all(isinstance(r, GatewayError) for r in results))
            self.assertLess(loop.time() - start, 5)
            client.block = None
            await asyncio.sleep(20)
            entries = world.ledger.attempts()
            self.assertEqual({entries[item.attempt] for item in lost}, {(10, None)})
            await budget.aclose()
        self.scenario(body, limit=10**8)

    def test_shared_evidence_never_describes_a_whole_allowance(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            known, lost = hold(), hold()
            await budget.reserve(known)
            await budget.settle(known, 9)
            await budget.reserve(lost)
            allowance = budget._current.hold

            async def down(op, _attempt):
                if op == "reserve":
                    raise ConnectionError

            client.block = down
            with self.assertRaises(GatewayError):
                await budget.record_request(lost, "openai", "req_" + "b" * 32)
            await asyncio.sleep(60)
            self.assertEqual(await budget._exact.inspect_request(allowance), (None, {}))
        midnight = math.ceil(NOON / 86400) * 86400
        with self.assertLogs("forgebench_gateway", "ERROR") as logs:
            self.scenario(body, start=midnight - _MARGIN - 10)
        self.assertIn("(openai:req_" + "b" * 32 + ")", logs.output[0])
        self.assertIn("Known spend: 9", logs.output[0])

    def test_shutdown_reports_what_it_could_not_settle(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            known, lost = hold(), hold()
            await budget.reserve(known)
            await budget.settle(known, 9)
            await budget.reserve(lost)
            day = datetime.fromtimestamp(NOON, timezone.utc).date()
            room = (await budget._exact.for_day(day).snapshots())[0].remaining
            await budget._exact.reserve(hold(room))
            await budget.settle(lost, None)
            await budget.aclose()
            self.assertIsNone(next(v for a, (_, v) in world.ledger.attempts().items() if TAG in a))
        with self.assertLogs("forgebench_gateway", "ERROR") as logs:
            self.scenario(body)
        self.assertIn(TAG, logs.output[0])
        self.assertIn("Known spend: 9", logs.output[0])

    def test_small_or_quiet_budgets_stay_exact(self):
        async def body(world, client, budget, hold, _warm):
            for _ in range(20):
                item = hold()
                await budget.reserve(item)
                await budget.settle(item, 1)
                await asyncio.sleep(.01)
            self.assertFalse(any(TAG in a for a in world.ledger.attempts()))
        self.scenario(body, limit=3000)


class PolicyTest(unittest.IsolatedAsyncioTestCase):
    async def test_policy_field(self):
        environ = {"FORGEBENCH_GATEWAY_VALKEY_URL": "redis://127.0.0.1:1/0"}
        with TemporaryDirectory() as folder:
            root = Path(folder).resolve()
            SQLiteClientKeys(root / "keys.db")
            path = root / "policy.json"

            def load(**fields):
                policy = {
                    "version": 1, "key_db": str(root / "keys.db"), "client_budgets": {"a": {"daily": 9}},
                    "model_prices": {"openai": {"m": {"text": {"input_per_token": 1, "output_per_token": 1}}}},
                }
                path.write_text(json.dumps({**policy, **fields}))
                path.chmod(0o600)
                return load_policy(path, environ=environ)

            with mock.patch.dict(os.environ):
                os.environ.pop("BENCH_ALLOWANCE", None)
                for fields, enabled in (({}, False), ({"valkey_budget_allowances": False}, False),
                                        ({"valkey_budget_allowances": True}, True)):
                    client = load(valkey_budget_namespace="n", **fields)["_owned_valkey_client"]
                    self.assertEqual(isinstance(client, OwnedClient), enabled)
                    async with client:
                        pass
                os.environ["BENCH_ALLOWANCE"] = "1"
                self.assertIsInstance(load(valkey_budget_namespace="n")["_owned_valkey_client"], OwnedClient)
            for fields in ({"valkey_budget_allowances": True},
                           {"valkey_budget_allowances": 1, "valkey_budget_namespace": "n"}):
                with self.assertRaisesRegex(ConfigurationError, "valkey_budget_allowances"):
                    load(**fields)

    async def test_streams_and_the_default_stay_exact(self):
        from forgebench_gateway.gateway_core.text_pricing import TextRates
        from forgebench_gateway.gateway_core.valkey_policy import configure
        from forgebench_gateway.providers.execution import CHAT, Call, Outcome
        from forgebench_gateway.prompt_sizing import PromptBound

        loop = asyncio.get_running_loop()
        zero = loop.time()

        class Pool(Client):
            async def __aenter__(self):
                return self

            async def __aexit__(self, *_):
                self.closed = list(self.calls)

        def call(stream):
            return Call(CHAT, "m", "openai", "m", stream, 10, 10, PromptBound(""), 10)

        for enabled in (False, True):
            world = World(loop, time() - zero)
            pool = Pool(world)
            await provision_month(pool, "test", label(world.now())[:7])
            hooks = configure(
                pool, "test", {"a": {"daily": 10**9}}, {}, {}, {("openai", "m"): TextRates(1, 1)}, {}, set(),
                allowances=enabled,
            )
            self.assertEqual("_owned_valkey_client" in hooks, enabled)
            usage = {"prompt_tokens": 5, "completion_tokens": 5}

            async def send(stream, count):
                for _ in range(count):
                    with budget_evidence.capture():
                        finish = await hooks["client_admit"]("a", call(stream))
                    await finish(Outcome("complete", usage, 200, usage_final=True))
                await asyncio.sleep(.02)

            await send(False, 5)
            pool.calls.clear()
            await send(True, 3)
            self.assertEqual(pool.calls, ["reserve", "settle"] * 3)
            pool.calls.clear()
            await send(False, 3)
            midnight = 86400 - world.now() % 86400 <= _MARGIN + 2
            if not midnight:
                self.assertEqual(pool.calls, [] if enabled else ["reserve", "settle"] * 3)
            if enabled:
                async with hooks["_owned_valkey_client"]:
                    pass
                self.assertEqual(world.ledger.balances(), {
                    label(world.now())[:7] + "-" + label(world.now())[8:10] + ":client:a": (10**9, 110, 0),
                })
                self.assertEqual(pool.closed, pool.calls)


if __name__ == "__main__":
    unittest.main()
