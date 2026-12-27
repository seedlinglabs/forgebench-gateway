"""Check worker allowances against a model of the budget script, with faults."""

import asyncio
import json
import logging
import math
import os
import random
import sys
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

from forgebench_gateway.gateway_core import budget_evidence, reconcile_valkey_policy, valkey_budget
from forgebench_gateway.gateway_core.budget import BudgetConflict, BudgetExceeded, Hold
from forgebench_gateway.gateway_core.errors import ConfigurationError, GatewayError
from forgebench_gateway.gateway_core.policy import load_policy
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.gateway_core.valkey_allowance import (
    _MARGIN,
    _OPEN,
    _RETRY,
    _SPLIT,
    TAG,
    AllowanceBudget,
    OwnedClient,
    split,
)
from forgebench_gateway.gateway_core.valkey_budget import ValkeyCalendarBudget, provision_month, seal_month

ROUND_TRIPS = .02  # Ample for two of the model's round trips, about 1 ms each.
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
        self.previous = False  # That version can hide an overrun, so only its own requests are exempt.
        self.block = None
        self.calls = []
        self.owned = set()
        self.trouble = {}  # Attempt to the time by which a lost report was repeated.

    def register_script(self, script):
        """The model needs no script text. Tell the two scripts apart by it."""
        splits = script == _SPLIT

        async def call(*, keys, args):
            if splits:
                op, attempt = "split", args[0]
            else:
                op = args[3] if args[0] == "month" else args[0]
                op = op.decode() if type(op) is bytes else op
                attempt = args[4] if len(args) > 4 else b""
            try:
                return await send(op, attempt, keys, args)
            except asyncio.CancelledError:
                self.trouble.setdefault(attempt[2:].decode(), 0)
                raise

        async def send(op, attempt, keys, args):
            if self.dead:
                await asyncio.Event().wait()
            self.calls.append(op)
            if self.block is not None:
                await self.block(op, attempt)
            roll = 1.0
            if self.rng is not None:
                await asyncio.sleep(self.rng.expovariate(2000))
                roll = self.rng.random()
            if roll < self.faults and op in ("reserve", "settle", "split"):
                late = asyncio.get_running_loop().time() + 2 + _RETRY[1] + _RETRY[0] + ROUND_TRIPS
                self.trouble[attempt[2:].decode()] = late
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
        self.loop = loop
        self.spend = {}
        self.requests = {}
        self.pools = {}  # Allowance to the requests it admitted.
        self.overruns = {}
        self.gaps = []  # Money that the ledger does not show. Raising here would only stop one task.
        self.checks = self.covered = self.excused = 0

    def execute(self, client, op, keys, args):
        reply = (self.ledger.split if op == "split" else self.ledger.run)(keys, args)
        if op == "reserve" and reply == b"fresh":
            client.owned.add(args[4][2:].decode())
        self.check()
        return reply

    def check(self):
        """At every step the ledger covers all known spend and every unresolved estimate.

        The one exception is an overrun whose report is still on its way to the primary.
        Today's path has the same gap: one round trip, or until a lost report is repeated.
        """
        self.checks += 1
        balances = self.ledger.balances(self.spend)
        now = self.loop.time()
        gaps = {}
        for attempt, report in list(self.overruns.items()):
            if self._late(attempt, report, now):
                for scope in self._scopes(report["name"], attempt):
                    gaps[scope] = gaps.get(scope, 0) + report["extra"]
            else:
                del self.overruns[attempt]
        for scope, truth in self.spend.items():
            limit, committed, held = balances[scope]
            assert held <= limit, (scope, balances)
            if truth > committed + held + gaps.get(scope, 0):
                self.gaps.append((truth - committed - held, scope, truth, balances[scope]))
            self.excused += truth > committed + held
            assert not self.strict or committed + held <= limit, (scope, balances[scope])

    @staticmethod
    def _late(attempt, report, now):
        client, pool = report["client"], report["pool"]
        if now < report["due"] or report["dying"] or client.previous:
            return True
        if pool is None and attempt in client.trouble:
            return True  # Today's path reports a settlement once, even if that is lost or cancelled.
        return now < max(client.trouble.get(attempt, 0), client.trouble.get(pool, 0))

    def crashed(self, client):
        """A report on its way when its worker crashed may never arrive."""
        for attempt, report in self.overruns.items():
            if report["client"] is client:
                report["dying"] = self._late(attempt, report, self.loop.time())

    def _covered(self, attempt, report):
        """Idle money in another hold must not hide a gap, so check each allowance alone."""
        now = self.loop.time()
        if self._late(attempt, report, now):
            if report["dying"] or report["pool"] is None or report["client"].previous:
                return
            later = max(report["client"].trouble.get(a, 0) for a in (attempt, report["pool"]))
            self.loop.call_at(max(later, now + ROUND_TRIPS), self._covered, attempt, report)
            return
        entries = self.ledger.attempts()
        owed = known = 0
        for one in {attempt, *self.pools.get(report["pool"], ())}:
            other = self.overruns.get(one)
            if one != attempt and other and self._late(one, other, now):
                continue
            _, estimate, actual = self.requests[one]
            owed += estimate if actual is None else actual
            own = entries.get(one)
            known += 0 if own is None else own[0] if own[1] is None else own[1]
        if report["pool"] is not None:
            estimate, actual = entries[report["pool"]]
            known += estimate if actual is None else actual
        if owed > known:
            self.gaps.append((owed - known, attempt, owed, known))
        self.covered += 1

    def admitted(self, name, hold, pool=None):
        assert hold.attempt not in self.requests
        self.requests[hold.attempt] = [name, hold.estimate, None]
        if pool is not None:
            self.pools.setdefault(pool, []).append(hold.attempt)
        self._add(name, hold, hold.estimate)
        self.check()

    def finished(self, name, hold, actual, client, pool=None):
        self.requests[hold.attempt][2] = actual
        if actual is None:
            return
        self._add(name, hold, actual - hold.estimate)
        if actual > hold.estimate:
            now = self.loop.time()
            report = dict(name=name, extra=actual - hold.estimate, client=client, pool=pool,
                          due=now + ROUND_TRIPS, dying=False)
            self.overruns[hold.attempt] = report
            self.loop.call_later(ROUND_TRIPS, self._covered, hold.attempt, report)

    @staticmethod
    def _scopes(name, attempt):
        for period in (attempt[:7] + "-" + attempt[8:10], attempt[:7]):
            for scope in ("client:" + name, "team:t"):
                yield f"{period}:{scope}"

    def _add(self, name, hold, value):
        for key in self._scopes(name, hold.attempt):
            self.spend[key] = self.spend.get(key, 0) + value


class Previous(AllowanceBudget):
    """What a worker without _SPLIT does to the ledger: one new hold per request, then one settlement."""

    async def _hand_over(self, allowance, requests):
        for hold in requests:
            while True:
                try:
                    await self._exact.reserve(hold)
                    break
                except (BudgetExceeded, GatewayError):
                    await asyncio.sleep(.5)
        await self._settle(allowance.hold, allowance.spent)
        for hold in requests:
            del self._local[hold.attempt]
        return True


def store(client, name, limits):
    caps = [{scope: period[scope] for scope in ("client:" + name, "team:t")} for period in limits]
    return ValkeyCalendarBudget(client, "test", daily=caps[0], monthly=caps[1])


class Worker:
    def __init__(self, world, client, limits, skew=0.0, exact=False, index=0, kind=AllowanceBudget):
        self.index = index  # Seeds repeat exactly without memory addresses in attempt IDs.
        self.world, self.client = world, client
        self.clock = lambda: world.now() + skew
        self.stores = {}
        for name in "ab":
            inner = store(client, name, limits)
            self.stores[name] = inner if exact else kind(inner, clock=self.clock)
        self.exact = exact
        self.tasks = set()
        self.count = 0
        self.direct = set()

    def books(self):
        for budget in () if self.exact else self.stores.values():
            for allowance in {id(a): a for a, _ in budget._local.values()}.values():
                if allowance.split is not None and allowance.split.done():
                    continue  # Given up at shutdown. Its requests leave one by one, with a log line.
                held = [h for a, h in budget._local.values() if a is allowance]
                assert allowance.count == len(held)
                assert allowance.free == (
                    allowance.hold.estimate - allowance.spent - sum(h.estimate for h in held)
                )
                assert all(h.attempt[:11] == allowance.label for h in held)

    async def request(self, rng, name, estimate, seconds, actual, evidence):
        self.count += 1
        hold = Hold(label(self.clock()) + f"{self.index:010x}{self.count:022x}", estimate)
        budget = self.stores[name]
        try:
            if not await budget.reserve(hold):
                raise AssertionError("Unexpected replay")
        except (BudgetExceeded, GatewayError):
            return
        pooled = not self.exact and hold.attempt in budget._local
        pool = budget._local[hold.attempt][0].hold.attempt if pooled else None
        self.world.admitted(name, hold, pool)
        if not pooled:
            self.direct.add(hold.attempt)
        self.books()
        try:
            await asyncio.sleep(seconds)
        except asyncio.CancelledError:
            if self.client.dead:
                raise
            actual = None
        if not self.exact and hold.attempt not in budget._local:
            self.direct.add(hold.attempt)  # It has its own hold by now, settled on today's path.
            pool = None
        self.world.finished(name, hold, actual, self.client, pool)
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
        self.world.crashed(self.client)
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


async def simulate(seed, *, start=NOON, overage=False, late=False, tight=False, exact=(3,), previous=None):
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
        Worker(world, Client(world, rng, faults, late), limits, skew=rng.uniform(-5, 5), exact=i in exact, index=i,
               kind=previous if previous and i % 2 else AllowanceBudget)
        for i in range(4)
    ]
    for worker in workers[1::2] if previous else ():
        worker.client.previous = True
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
    assert not world.gaps, (len(world.gaps), max(world.gaps, key=lambda gap: gap[0]))
    return world, workers, crashed


def settled_once(test, world, workers, crashed):
    """Match each request with one ledger entry, or with its worker's allowances."""
    entries = world.ledger.attempts()
    pooled = 0
    for worker in workers:
        if worker in crashed:
            continue
        mine = {a: r for a, r in world.requests.items() if a[11:21] == f"{worker.index:010x}"}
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
        scripts = {
            text: lua.execute(b"return function(KEYS, ARGV) " + text.encode() + b" end")
            for text in (valkey_budget._SCRIPT, _SPLIT)
        }
        replies = set()

        class Both:
            def register_script(self, text):
                script, model = scripts[text], ledger.split if text == _SPLIT else ledger.run

                async def run_both(*, keys, args):
                    args = [a if type(a) is bytes else a.encode() for a in args]
                    reply = script(lua.table(*keys), lua.table(*args))
                    if lua51.lua_type(reply) == "table":
                        reply = list(reply.values())
                    assert model(keys, args) == reply, (args, reply)
                    assert ledger.data == real
                    replies.add((b"split " if text == _SPLIT else b"") + (reply if type(reply) is bytes else b"totals"))
                    return reply
                return run_both

        async def main():
            rng = random.Random(1)
            client = Both()
            await provision_month(client, "test", "2026-05")
            limits = [{"client:a": 900, "team:t": 1500}, {"client:a": 4000, "team:t": 5000}]
            budget = store(client, "a", limits)
            for step in range(20_000):
                now[0] += rng.expovariate(1 / 60)
                day = datetime.fromtimestamp(now[0] - rng.choice((0, 0, 0, 86400)), timezone.utc)
                hold = Hold(day.strftime("%Y-%m:%d:") + str(rng.randrange(60)), rng.choice((0, 9, 9, 9, 200)))
                work = rng.choice((
                    lambda: budget.reserve(hold), lambda: budget.settle(hold, rng.choice((None, 0, 5, 20))),
                    lambda: budget.inspect(hold), lambda: budget.inspect_request(hold),
                    lambda: budget.record_request(hold, "openai", f"req_{rng.randrange(90):032x}"),
                    lambda: budget.for_day(day.date()).snapshots(),
                    lambda: split(budget, hold, rng.choice((0, 5, 5, 300, 2**53 - 1)), [
                        Hold(hold.attempt + f"-{rng.choice((0, step))}-{i}", rng.choice((0, 3, 9)))
                        for i in range(rng.choice((0, 1, 3)))
                    ]),
                ))
                try:
                    await work()
                except (GatewayError, BudgetExceeded, BudgetConflict, KeyError, ValueError):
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
            b"split settled", b"split conflict", b"split missing", b"split overflow",
        }, replies)
        self.assertTrue(any(r.startswith(b"hint:") for r in replies))


class RandomTest(unittest.TestCase):
    def setUp(self):
        logging.disable(logging.CRITICAL)
        self.addCleanup(logging.disable, logging.NOTSET)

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

    def test_the_invariant_holds_for_the_exact_path(self):
        """The control. It shows that the allowed exceptions are only gaps that exist without allowances."""
        for seed in range(FIRST, FIRST + SEEDS // 2):
            with self.subTest(seed=seed):
                world, *_ = run(simulate(seed, overage=True, tight=True, exact=range(4)))
                self.assertGreater(world.covered, 0)

    def test_overages_with_everything_else(self):
        """Overruns, crashes and lost replies, while two versions share the ledger near a limit, over a month's end."""
        covered = 0
        for seed in range(FIRST, FIRST + SEEDS // 2):
            for previous in (None, Previous):
                for late in (False, True):
                    before = random.Random(seed).choice((3, 6, 33, 36))
                    start = datetime(2026, 6, 1, tzinfo=timezone.utc).timestamp() - before
                    with self.subTest(seed=seed, previous=previous, late=late):
                        world, *_ = run(simulate(
                            seed, start=start, overage=True, late=late, tight=seed % 2 == 0, previous=previous,
                        ))
                        covered += world.covered
        self.assertGreater(covered, 100 * (SEEDS // 2))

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
            self.assertEqual(world.gaps, [])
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
            self.assertEqual(client.calls, ["split", "correlate"])
            inner = budget._exact
            self.assertEqual(
                await inner.inspect_request(lost), (None, {"provider": "openai", "provider_request_id": request}),
            )
            await budget.aclose()
            pending = {a for a, (_, v) in world.ledger.attempts().items() if v is None}
            self.assertEqual(pending, {lost.attempt})
        self.scenario(body)

    def test_a_split_needs_no_room(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            lost = hold()
            await budget.reserve(lost)
            await self.fill(world, budget, hold)
            await budget.settle(lost, None)
            entries = world.ledger.attempts()
            self.assertEqual(entries[lost.attempt], (10, None))
            self.assertIsNotNone(next(v for a, (_, v) in entries.items() if TAG in a))
        self.scenario(body)

    async def fill(self, world, budget, hold):
        """Another worker takes all the money that is left."""
        other = store(Client(world), "a", world.limits)
        day = datetime.fromtimestamp(world.now(), timezone.utc).date()
        await other.reserve(hold((await budget._exact.for_day(day).snapshots())[0].remaining))

    def test_an_overrun_is_visible_when_no_money_is_left(self):
        """The reviewer's case: one call overruns while another has unknown usage and no room for a hold."""
        for unknown_first in (False, True):
            async def body(world, client, budget, hold, warm):
                await warm()
                over, lost = hold(), hold()
                await budget.reserve(over)
                await budget.reserve(lost)
                await self.fill(world, budget, hold)
                steps = [(over, 500), (lost, None)]
                for item, actual in reversed(steps) if unknown_first else steps:
                    world.requests[item.attempt] = ["a", 10, actual]
                    await budget.settle(item, actual)
                await asyncio.sleep(ROUND_TRIPS)
                entries = world.ledger.attempts()
                self.assertEqual(entries[lost.attempt], (10, None))
                filler = max(estimate for estimate, _ in entries.values())
                day = datetime.fromtimestamp(NOON, timezone.utc).date()
                left = (await budget._exact.for_day(day).snapshots())[0].remaining
                self.assertEqual(left, 10**6 - filler - 40 - 500 - 10)
                self.assertLess(left, 0)
                with self.assertRaises(BudgetExceeded):
                    await store(Client(world), "a", world.limits).reserve(hold(1))
            with self.subTest(unknown_first=unknown_first):
                self.scenario(body)

    def test_an_overrun_by_the_last_request_of_a_closed_allowance(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            slow = hold()
            await budget.reserve(slow)
            await asyncio.sleep(2)
            self.assertIsNone(budget._current)
            await budget.settle(slow, 900)
            await asyncio.sleep(.01)
            self.assertIn(900, [v for a, (_, v) in world.ledger.attempts().items() if TAG in a])
        self.scenario(body)

    def test_a_slow_request_gets_its_own_hold(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            slow = [hold() for _ in range(5)]
            for item in slow:
                await budget.reserve(item)
            await asyncio.sleep(10)
            self.assertEqual(client.calls.count("split"), 1)
            self.assertEqual({world.ledger.attempts()[item.attempt] for item in slow}, {(10, None)})
            for item in slow:
                await budget.settle(item, 3)
            self.assertEqual(sum(v for _, v in world.ledger.attempts().values()), 55)
        self.scenario(body)

    def test_unresolved_requests_per_allowance_are_bounded(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            allowance = budget._current
            items = [hold(0) for _ in range(_OPEN + 1)]
            for item in items:
                await budget.reserve(item)
            self.assertEqual(allowance.count, _OPEN)
            self.assertIn(items[-1].attempt, world.ledger.attempts())
            await budget.settle(items[0], None)
            self.assertTrue(all(world.ledger.attempts()[item.attempt] == (0, None) for item in items))
        self.scenario(body)

    def test_usage_arriving_during_an_ambiguous_split(self):
        for commits in (False, True):
            async def body(world, client, budget, hold, warm):
                await warm()
                slow, lost = hold(), hold()
                await budget.reserve(slow)
                await budget.reserve(lost)
                allowance = budget._current
                sent = client.block = None

                async def lose(op, _attempt):
                    nonlocal sent
                    if op == "split":
                        client.block, sent = None, True
                        if commits:
                            await split(budget._exact, allowance.hold, 0, [slow, lost])
                        raise ConnectionError

                client.block = lose
                while sent is None:
                    self.assertLess(world.now(), NOON + 20)
                    await asyncio.sleep(.001)
                await budget.settle(slow, 7)
                await budget.settle(slow, 7)
                await asyncio.sleep(10)
                entries = world.ledger.attempts()
                self.assertEqual(entries[slow.attempt], (10, 7))
                self.assertEqual(entries[lost.attempt], (10, None))
                self.assertEqual(entries[allowance.hold.attempt][1], 0)
                self.assertEqual(budget._local, {})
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

    def test_outage_across_midnight(self):
        """A split is no new reservation, so the primary accepts it on the next day."""
        async def body(world, client, budget, hold, warm):
            await warm()
            lost, slow = hold(), hold()
            await budget.reserve(lost)
            await budget.reserve(slow)

            async def down(*_):
                raise ConnectionError

            client.block = down
            request = "req_" + "b" * 32
            with self.assertRaises(GatewayError):
                await budget.record_request(lost, "openai", request)
            await asyncio.sleep(60)
            await budget.settle(slow, 50)
            client.block = None
            await asyncio.sleep(20)
            entries = world.ledger.attempts()
            self.assertEqual({a for a, (_, v) in entries.items() if v is None}, {lost.attempt})
            self.assertEqual(entries[slow.attempt], (10, 50))
            self.assertEqual(
                await budget._exact.inspect_request(lost), (None, {"provider": "openai", "provider_request_id": request}),
            )
            await budget.aclose()
        midnight = math.ceil(NOON / 86400) * 86400
        with self.assertLogs("forgebench_gateway", "WARNING") as logs:
            self.scenario(body, start=midnight - _MARGIN - 10)
        self.assertIn("still waiting to settle", logs.output[0])

    def test_an_outage_does_not_delay_replies(self):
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

    def test_shutdown_reports_what_it_could_not_settle(self):
        async def body(world, client, budget, hold, warm):
            await warm()
            known, lost, late = hold(), hold(), hold()
            for item in (known, lost, late):
                await budget.reserve(item)
            await budget.settle(known, 9)

            async def down(*_):
                raise ConnectionError

            client.block = down
            with self.assertRaises(GatewayError):
                await budget.record_request(lost, "openai", "req_" + "c" * 32)
            await budget.settle(late, 8)
            await budget.aclose()
            self.assertIsNone(next(v for a, (_, v) in world.ledger.attempts().items() if TAG in a))
        with self.assertLogs("forgebench_gateway", "ERROR") as logs:
            self.scenario(body)
        text = "\n".join(logs.output)
        self.assertRegex(text, f"{TAG}[0-9a-f]+ may still be pending. Known spend: 9")
        self.assertIn("does not include its spend: 8", text)
        self.assertIn("openai:req_" + "c" * 32, text)

    def test_refill_failures_are_logged_once_per_outage(self):
        async def body(world, client, budget, hold, _warm):
            async def down(op, _attempt):
                if op == "snapshots":
                    raise ConnectionError

            async def busy(seconds):
                end = world.now() + seconds
                while world.now() < end:
                    item = hold()
                    await budget.reserve(item)
                    await budget.settle(item, 1)
                    await asyncio.sleep(.05)

            client.block = down
            await busy(10)
            client.block = None
            await busy(3)
            self.assertIsNotNone(budget._current)
        with self.assertLogs("forgebench_gateway", "INFO") as logs:
            self.scenario(body)
        self.assertEqual([line.split(":")[0] for line in logs.output], ["WARNING", "INFO"])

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

            with mock.patch.dict(os.environ, BENCH_ALLOWANCE="1", BENCH_PIPE="1"):  # Old experiment switches.
                for fields, enabled in (({}, False), ({"valkey_budget_allowances": False}, False),
                                        ({"valkey_budget_allowances": True}, True)):
                    client = load(valkey_budget_namespace="n", **fields)["_owned_valkey_client"]
                    self.assertEqual(isinstance(client, OwnedClient), enabled)
                    async with client:
                        pass
                for fields, enabled in (({}, False), ({"valkey_pipeline": False}, False), ({"valkey_pipeline": True}, True)):
                    client = load(valkey_budget_namespace="n", **fields)["_owned_valkey_client"]
                    self.assertEqual(type(client).__name__ == "PipelinedScripts", enabled)
                    async with client:
                        pass
                with mock.patch.dict(sys.modules, {f"{valkey_budget.__package__}.valkey_pipeline": None}):
                    with self.assertRaisesRegex(ValueError, "requirements-valkey"):
                        load(valkey_budget_namespace="n", valkey_pipeline=True)
            for value, extra in ((True, {"budget_db": str(root / "spend.db")}), (1, {"valkey_budget_namespace": "n"})):
                with self.assertRaisesRegex(ConfigurationError, "valkey_pipeline"):
                    load(valkey_pipeline=value, **extra)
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


class ReconcileTest(unittest.TestCase):
    def test_allowances_are_explained(self):
        loop = asyncio.new_event_loop()
        self.addCleanup(loop.close)
        world = World(loop, time() - loop.time())
        month = label(world.now())[:7]
        key = f"test:month:{month}".encode()

        class Connection(Client):
            """The few redis-py calls that the command uses."""

            async def __aenter__(self):
                self.results = []
                return self

            async def __aexit__(self, *_):
                pass

            def pipeline(self, transaction):
                return self

            def pttl(self, _key):
                self.results.append(-1)
                return self

            def hlen(self, _key):
                self.results.append(len(world.ledger.data[key]))
                return self

            def hget(self, _key, field):
                self.results.append(world.ledger.data[key][field])
                return self

            def hscan(self, _key, *, cursor, match, count):
                table = world.ledger.data[key]
                self.results.append((0, {k: v for k, v in table.items() if k.startswith(b"a:")}))
                return self

            async def execute(self):
                return self.results

            async def hmget(self, _key, fields):
                return [world.ledger.data[key].get(field.encode()) for field in fields]

        limits = [{"client:a": 10**6, "team:t": 10**6}] * 2
        exact = store(Client(world), "a", limits)
        prefix = label(world.now())
        crashed, call = Hold(prefix + TAG + "0" * 24, 500), Hold(prefix + "1" * 32, 20)

        async def leave():
            await provision_month(Client(world), "test", month)
            await exact.reserve(crashed)
            await exact.reserve(call)

        asyncio.run(leave())
        with mock.patch.object(reconcile_valkey_policy, "primary", lambda: Connection(world)):
            command = reconcile_valkey_policy._run
            page = command("pending", {"namespace": "test", "month": month})
            self.assertIn("allowance", page["note"])
            records = {record["attempt"]: record for record in page["records"]}
            self.assertTrue(records[crashed.attempt]["allowance"])
            self.assertNotIn("allowance", records[call.attempt])
            shown = command("inspect", records[crashed.attempt])
            self.assertEqual((shown["status"], shown["allowance"], shown["note"]), ("pending", True, page["note"]))
            self.assertEqual(command("inspect", records[call.attempt]), {"status": "pending"})
            evidence = {"evidence": "exact_spend", "reference": "ticket"}
            with self.assertRaises(ValueError):
                command("apply", records[call.attempt] | {"allowance": True, "actual": 3} | evidence)
            for attempt, actual in ((call.attempt, 3), (crashed.attempt, 321)):
                self.assertEqual(
                    command("apply", records[attempt] | {"actual": actual} | evidence), {"status": "settled"},
                )
            page = command("pending", {"namespace": "test", "month": month})
            self.assertEqual(page, {"cursor": "0", "pending": 0, "records": []})
        self.assertEqual({balance[1:] for balance in world.ledger.balances().values()}, {(324, 0)})


if __name__ == "__main__":
    unittest.main()
