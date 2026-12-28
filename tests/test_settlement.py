"""Settle late, crash, fill the disk: a paid reply arrives once and no money goes missing."""

import asyncio
import json
import multiprocessing
import os
import random
import re
import signal
import sqlite3
import subprocess
import sys
import threading
import unittest
from contextlib import closing
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from time import monotonic, sleep, time
from unittest import mock

import httpx
from budget_model import Ledger

from forgebench_gateway.gateway_core import settlement, sqlite_budget, sqlite_writer
from forgebench_gateway.gateway_core.budget import BudgetConflict, BudgetExceeded, Hold
from forgebench_gateway.gateway_core.budget_policy import _ClientBudgets, budget_hooks, provision_budget_db
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.idempotency import LocalIdempotencyStore
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.sqlite_budget import SQLiteBudget, SQLiteBudgetGroup
from forgebench_gateway.gateway_core.text_pricing import TextRates
from forgebench_gateway.gateway_core.valkey_budget import provision_month
from forgebench_gateway.gateway_core.valkey_policy import configure
from forgebench_gateway.standalone import create_app
from forgebench_gateway.standalone_demo import SETTINGS, reply

LIMIT = 10**9
FORK = multiprocessing.get_context("fork" if sys.platform == "linux" else "spawn")


def holds(path):
    """Attempts with their estimate and actual. Balances must agree with them exactly."""
    with closing(sqlite3.connect(path)) as db:
        assert db.execute("PRAGMA integrity_check").fetchall() == [("ok",)]
        db.execute("BEGIN")  # Both tables from one moment, also while settlements go on.
        rows = db.execute("SELECT scope, attempt, estimate, actual FROM budget_attempts").fetchall()
        for scope, cap, balance in db.execute("SELECT scope, cap, balance FROM budget_scopes"):
            owed = sum(int(e if a is None else a) for s, _, e, a in rows if s == scope)
            assert int(balance) == int(cap) - owed, (scope, balance, owed)
    return {attempt: (int(estimate), None if actual is None else int(actual)) for _, attempt, estimate, actual in rows}


def group(path, ledger, client="a"):
    return _ClientBudgets(path, {client: {"daily": LIMIT, "monthly": LIMIT}}, {}, {}, ledger)[client]


class Lock:
    """Another process's long transaction."""

    def __init__(self, path):
        self.db = sqlite3.connect(path, isolation_level=None)
        self.db.execute("BEGIN IMMEDIATE")

    def release(self):
        self.db.close()


class LedgerCase(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        folder = TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name).resolve() / "spend.db"
        self.ledger = provision_budget_db(self.path)


class WriterTest(LedgerCase):
    async def test_writes_that_wait_together_commit_together(self):
        lock = Lock(self.path)
        budget = group(self.path, self.ledger)
        items = [Hold(f"h{i}", 10) for i in range(100)]
        tasks = [asyncio.create_task(budget.reserve(item)) for item in items]
        await asyncio.sleep(.3)
        self.assertFalse(any(task.done() for task in tasks))
        with mock.patch.object(sqlite_writer, "begin", wraps=sqlite_writer.begin) as begins:
            lock.release()
            self.assertEqual(await asyncio.gather(*tasks), [True] * 100)
            await asyncio.gather(*(budget.settle(item, 3) for item in items))
        self.assertLess(begins.call_count, 10)
        self.assertEqual(set(holds(self.path).values()), {(10, 3)})
        self.assertEqual(sqlite_writer._writers, {})

    async def test_a_refused_write_changes_nothing_for_the_others(self):
        lock = Lock(self.path)
        small = _ClientBudgets(self.path, {"a": {"daily": 25, "monthly": LIMIT}}, {}, {}, self.ledger)["a"]
        writes = [
            small.reserve(Hold("one", 20)), small.reserve(Hold("much", 20)), small.settle(Hold("absent", 1), 1),
            small.reserve(Hold("two", 5)), group(self.path, "0" * 32).reserve(Hold("elsewhere", 1)),
        ]
        tasks = [asyncio.create_task(write) for write in writes]
        await asyncio.sleep(.1)
        lock.release()
        one, much, absent, two, elsewhere = await asyncio.gather(*tasks, return_exceptions=True)
        self.assertEqual((one, two), (True, True))
        self.assertIsInstance(much, BudgetExceeded)
        self.assertIsInstance(absent, KeyError)
        self.assertIsInstance(elsewhere, ValueError)
        self.assertEqual(await small.reserve(Hold("one", 20)), False)
        with self.assertRaises(BudgetConflict):
            await small.reserve(Hold("one", 21))
        self.assertEqual(holds(self.path), {"one": (20, None), "two": (5, None)})

    async def test_nothing_is_acknowledged_before_the_commit(self):
        reader = sqlite3.connect(self.path, isolation_level=None)
        reader.execute("BEGIN")
        reader.execute("SELECT * FROM budget_scopes").fetchall()  # Blocks the commit, not the write.
        with mock.patch.object(sqlite_writer, "WAIT", .3):
            results = await asyncio.gather(
                *(group(self.path, self.ledger).reserve(Hold(f"h{i}", 1)) for i in range(5)), return_exceptions=True,
            )
        reader.close()
        self.assertEqual({type(r) for r in results}, {sqlite3.OperationalError})
        self.assertEqual(holds(self.path), {})

    async def test_waiting_is_bounded(self):
        lock = Lock(self.path)
        with mock.patch.object(sqlite_writer, "WAIT", .3):
            started = monotonic()
            with self.assertRaisesRegex(sqlite3.OperationalError, "locked"):
                await group(self.path, self.ledger).reserve(Hold("h", 1))
        self.assertLess(monotonic() - started, 2)
        lock.release()
        self.assertEqual(holds(self.path), {})

    async def test_cancellation_leaves_no_hold(self):
        budget = group(self.path, self.ledger)
        lock = Lock(self.path)
        task = asyncio.create_task(budget.reserve(Hold("queued", 1)))
        await asyncio.sleep(.05)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task  # Without waiting for the lock.
        lock.release()
        real = sqlite_budget._write_job

        begun = threading.Event()

        def slow(*args, **kwargs):
            begun.set()
            sleep(.1)
            return real(*args, **kwargs)

        with mock.patch.object(sqlite_budget, "_write_job", slow):
            task = asyncio.create_task(budget.reserve(Hold("running", 1)))
            await asyncio.to_thread(begun.wait)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
        self.assertEqual(holds(self.path), {"running": (1, 0)})

    async def test_library_use_creates_and_reads_a_ledger(self):
        path = self.path.with_name("library.db")
        budget = SQLiteBudgetGroup([SQLiteBudget(path, "s", 5)])
        with self.assertRaises(BudgetExceeded):
            await budget.reserve(Hold("h", 6))
        self.assertEqual((await budget.snapshots())[0].remaining, 5)
        self.assertTrue(await budget.reserve(Hold("h", 5)))
        await budget.settle(Hold("h", 5), 7)
        self.assertEqual((await budget.snapshots())[0].remaining, -2)

    async def test_a_removed_ledger_is_never_recreated(self):
        budget = group(self.path, self.ledger)
        await budget.reserve(Hold("h", 1))
        self.path.unlink()
        with self.assertRaises(sqlite3.OperationalError):
            await budget.reserve(Hold("i", 1))
        self.assertFalse(self.path.exists())


def busy_worker(path, ledger, seconds, results):
    """Reserve and settle all the time, with transactions that take a while."""
    real = sqlite_budget._check_ledger

    def slow(db, expected):
        sleep(.004)
        real(db, expected)

    async def main():
        budget, end, longest, count = group(path, ledger), monotonic() + seconds, 0, 0

        async def client(name):
            nonlocal longest, count
            i = 0
            while monotonic() < end:
                item, i = Hold(f"{os.getpid()}-{name}-{i}", 10), i + 1
                for write in (budget.reserve(item), budget.settle(item, 4)):
                    started = monotonic()
                    await write
                    longest = max(longest, monotonic() - started)
                count += 1
        await asyncio.gather(*(client(name) for name in range(10)))
        return count, longest

    with mock.patch.object(sqlite_budget, "_check_ledger", slow):
        try:
            results.put(asyncio.run(main()))
        except Exception as error:  # noqa: BLE001
            results.put(repr(error))


def acknowledging_worker(path, ledger, sent):
    """Tell the parent of every acknowledged write, until it kills this process."""
    async def client(budget, name):
        for i in range(10**6):
            item = Hold(f"{os.getpid()}-{name}-{i}", 10)
            await budget.reserve(item)
            os.write(sent, f"r {item.attempt}\n".encode())
            await budget.settle(item, 4)
            os.write(sent, f"s {item.attempt}\n".encode())

    async def main():
        await asyncio.gather(*(client(group(path, ledger), name) for name in range(8)))
    asyncio.run(main())


class ProcessTest(LedgerCase):
    def test_busy_workers_take_turns(self):
        results = FORK.Queue()
        workers = [FORK.Process(target=busy_worker, args=(self.path, self.ledger, 3, results)) for _ in range(3)]
        for worker in workers:
            worker.start()
        got = [results.get(timeout=60) for _ in workers]
        for worker in workers:
            worker.join()
        self.assertFalse([r for r in got if isinstance(r, str)])
        self.assertLess(max(longest for _, longest in got), sqlite_writer.WAIT / 2)
        self.assertEqual(set(holds(self.path).values()), {(10, 4)})
        self.assertEqual(len(holds(self.path)), sum(count for count, _ in got))

    @unittest.skipUnless(sys.platform == "linux", "needs a cheap fork with an inherited pipe")
    def test_killed_workers_lose_nothing_they_acknowledged(self):
        for round_ in range(int(os.environ.get("SETTLEMENT_KILLS", "8"))):
            received, sent = os.pipe()
            workers = [FORK.Process(target=acknowledging_worker, args=(self.path, self.ledger, sent)) for _ in range(2)]
            for worker in workers:
                worker.start()
            os.close(sent)
            sleep(random.uniform(.1, .5))
            for worker in workers:
                worker.kill()
            with open(received) as lines:
                acknowledged = [line.split() for line in lines if line.endswith("\n")]
            for worker in workers:
                worker.join()
            found = holds(self.path)
            for kind, attempt in acknowledged:
                self.assertIn(attempt, found)
                if kind == "s":
                    self.assertEqual(found[attempt], (10, 4))
            # Another worker can settle what is left with the known amounts.
            left = [attempt for attempt, (_, actual) in found.items() if actual is None]

            async def finish():
                budget = group(self.path, self.ledger)
                await asyncio.gather(*(budget.settle(Hold(attempt, 10), 4) for attempt in left))
            asyncio.run(finish())
            self.assertEqual({actual for _, actual in holds(self.path).values()}, {4})

    def test_kill_at_each_step_of_a_settlement(self):
        script = """
import asyncio, logging, os, signal, sys
from forgebench_gateway.gateway_core import settlement, sqlite_budget, sqlite_writer
from forgebench_gateway.gateway_core.budget import Hold
from test_settlement import group
path, ledger, step = sys.argv[1:]
die = lambda *_: os.kill(os.getpid(), signal.SIGKILL)
async def main():
    budget, item = group(path, ledger), Hold(step, 10)
    assert await budget.reserve(item)
    if step == "begin":
        sqlite_writer.begin = die
    elif step == "written":
        real = sqlite_budget._write_job
        sqlite_budget._write_job = lambda *a, **k: (real(*a, **k), die())
    elif step == "late":
        async def refuse(*_):
            raise OSError
        assert not await settlement.settle(refuse, item.attempt, 4)
        die()
    await budget.settle(item, 4)
    die()
asyncio.run(main())
"""
        for step, actual in (("begin", None), ("written", None), ("late", None), ("committed", 4)):
            with self.subTest(step=step):
                done = subprocess.run(
                    [sys.executable, "-c", script, str(self.path), self.ledger, step], capture_output=True, text=True,
                    env={**os.environ, "PYTHONPATH": os.pathsep.join(p for p in sys.path if p)}, timeout=60,
                )
                self.assertEqual(done.returncode, -signal.SIGKILL, done.stderr)
                self.assertEqual(holds(self.path)[step], (10, actual))
                if step == "late":  # The operator's evidence was out before the reply.
                    self.assertIn("Budget hold late is still waiting to settle. Known spend: 4", done.stderr)
        for step in ("begin", "written", "late", "committed"):
            asyncio.run(group(self.path, self.ledger).settle(Hold(step, 10), 4))
        self.assertEqual(set(holds(self.path).values()), {(10, 4)})


class Valkey:
    """The model ledger behind a primary that can go away before or after it commits."""

    def __init__(self):
        self.ledger, self.down, self.commits = Ledger(time), False, False

    def register_script(self, _):
        async def call(*, keys, args):
            if self.down and not self.commits:
                raise ConnectionError("Request lost")
            result = self.ledger.run(keys, args)
            if self.down:
                raise ConnectionError("Reply lost")
            return result
        return call

    async def __aenter__(self):
        return self

    async def __aexit__(self, *_):
        self.down = True


class ReplyTest(LedgerCase):
    """Real requests through the app. The store fails once the provider has answered."""

    async def start(self, store, **options):
        self.store, self.calls = store, 0
        prices = {("openai", "gpt-4o-mini"): TextRates(1, 1)}
        if store == "sqlite":
            admit, units = budget_hooks(
                self.path, {"a": {"daily": LIMIT, "monthly": LIMIT}}, {}, {}, prices, {}, ledger_id=self.ledger,
            )
            hooks = dict(client_admit=admit, client_unit_admit=units)
        else:
            self.valkey = Valkey()
            self.valkey.commits = store == "valkey, reply lost"
            await provision_month(self.valkey, "test", datetime.now(timezone.utc).strftime("%Y-%m"))
            hooks = configure(self.valkey, "test", {"a": {"daily": LIMIT}}, {}, {}, prices, {}, set())
            hooks["_owned_valkey_client"] = self.valkey
        keys = MemoryClientKeys()
        keys.register("key", ClientAccess("a", frozenset({"chat"})))
        environ = {k: v for k, v in SETTINGS.items() if k != "FORGEBENCH_GATEWAY_TOKEN"}
        app = create_app(
            environ=environ, client_keys=keys, mock_provider=self.provider, _response_cost_units_per_usd=100,
            idempotency_store=LocalIdempotencyStore(), **hooks, **options,
        )
        self.lifespan = app.router.lifespan_context(app)
        await self.lifespan.__aenter__()
        return httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url="http://gateway",
            headers={"Authorization": "Bearer key"},
        )

    def provider(self, request):
        self.calls += 1
        self.break_store()
        return reply(request)

    def break_store(self):
        if self.store == "sqlite":
            self.lock = Lock(self.path)
        else:
            self.valkey.down = True

    def recover(self):
        if self.store == "sqlite":
            self.lock.release()
        else:
            self.valkey.down = False

    def states(self):
        attempts = holds(self.path) if self.store == "sqlite" else self.valkey.ledger.attempts()
        return [actual for _, actual in attempts.values()]

    async def test_a_paid_reply_is_delivered_once_and_settled_later(self):
        for store in ("sqlite", "valkey", "valkey, reply lost"):
            for stream in (False, True):
                with self.subTest(store=store, stream=stream), mock.patch.object(settlement, "PATIENCE", .3):
                    client = await self.start(store)
                    body = {"model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}],
                            "stream": stream}
                    headers = {"Idempotency-Key": "k"}
                    with self.assertLogs(settlement.__name__) as logs:
                        started = monotonic()
                        response = await client.post("/v1/chat/completions", json=body, headers=headers)
                        self.assertLess(monotonic() - started, 5)
                        self.assertEqual(response.status_code, 200)
                        if stream:
                            self.assertTrue(response.text.endswith("data: [DONE]\n\n"))
                        else:
                            self.assertEqual(response.json()["usage"]["total_tokens"], 7)
                        # No header claims a settlement that has not happened.
                        self.assertNotIn("x-litellm-response-cost", response.headers)
                        self.assertEqual(self.states()[-1], 7 if "lost" in store else None)
                        self.recover()
                        async with asyncio.timeout(15):
                            while "has settled" not in logs.output[-1]:
                                await asyncio.sleep(.05)
                    self.assertRegex(logs.output[0], r"Budget hold \S+ is still waiting to settle. Known spend: 7")
                    self.assertRegex(logs.output[-1], r"Budget hold \S+ has settled")
                    self.assertEqual(self.states()[-1], 7)
                    if not stream:
                        again = await client.post("/v1/chat/completions", json=body, headers=headers)
                        self.assertEqual((again.status_code, again.json()), (200, response.json()))
                        self.assertEqual(again.headers["idempotent-replayed"], "true")
                        self.assertEqual(self.calls, 1)
                    await client.aclose()
                    await self.lifespan.__aexit__(None, None, None)

    async def test_usage_that_cannot_be_true_keeps_the_hold(self):
        body = {"model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]}
        for prompt, completion in ((2**40, 2), (4, 2**40), (2**64, 2), (4, 2**19)):
            usage = {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}
            for store in ("sqlite", "valkey"):
                for stream in (False, True):
                    with self.subTest(usage=usage, store=store, stream=stream):
                        client = await self.start(store)
                        with (
                            mock.patch.object(self, "break_store"),
                            mock.patch("forgebench_gateway.standalone_demo.USAGE", usage),
                            self.assertLogs("forgebench_gateway.gateway_core.budget", "WARNING") as logs,
                        ):
                            response = await client.post("/v1/chat/completions", json={**body, "stream": stream})
                        self.assertEqual(response.status_code, 200)
                        self.assertTrue(response.text.endswith("data: [DONE]\n\n") if stream else response.json())
                        self.assertNotIn("x-litellm-response-cost", response.headers)
                        self.assertRegex(logs.output[0], r"Budget hold \S+ stays pending")
                        self.assertEqual((self.states()[-1], self.calls), (None, 1))
                        await client.aclose()
                        await self.lifespan.__aexit__(None, None, None)

    async def test_usage_that_cannot_be_true_does_not_fill_the_minute(self):
        body = {"model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]}
        usage = {"prompt_tokens": 2**64, "completion_tokens": 1}
        for store in ("sqlite", "valkey"):
            for shared in (False, True):
                for stream in (False, True):
                    with self.subTest(store=store, shared=shared, stream=stream), TemporaryDirectory() as folder:
                        client = await self.start(
                            store, client_limits={"a": MinuteLimiter(tpm=1000)}, compose_client_limits=True,
                            client_limits_db=str(Path(folder).resolve() / "minutes.db") if shared else None,
                        )
                        with mock.patch.object(self, "break_store"):
                            with mock.patch("forgebench_gateway.standalone_demo.USAGE", usage):
                                first = await client.post("/v1/chat/completions", json={**body, "stream": stream})
                                self.assertEqual(first.status_code, 200)
                            again = await client.post("/v1/chat/completions", json=body)
                        self.assertEqual(again.status_code, 200, again.text)
                        self.assertIn(None, self.states())
                        await client.aclose()
                        await self.lifespan.__aexit__(None, None, None)

    async def test_a_settled_reply_keeps_its_cost_header(self):
        client = await self.start("sqlite")
        with mock.patch.object(self, "break_store"):
            response = await client.post("/v1/chat/completions", json={
                "model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]})
        self.assertEqual(response.headers["x-litellm-response-cost"], "0.07")
        await client.aclose()
        await self.lifespan.__aexit__(None, None, None)

    async def test_shutdown_settles_or_names_what_is_left(self):
        body = {"model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]}
        client = await self.start("valkey")
        with self.assertLogs(settlement.__name__) as logs:
            self.assertEqual((await client.post("/v1/chat/completions", json=body)).status_code, 200)
            asyncio.get_running_loop().call_later(.5, self.recover)
            await self.lifespan.__aexit__(None, None, None)
        self.assertEqual(self.states(), [7])
        await client.aclose()

        client = await self.start("valkey")
        with self.assertLogs(settlement.__name__) as logs:
            self.assertEqual((await client.post("/v1/chat/completions", json=body)).status_code, 200)
            started = monotonic()
            await self.lifespan.__aexit__(None, None, None)
            self.assertLess(monotonic() - started, 8)
        self.assertRegex(logs.output[-1], r"ERROR.*Budget hold \S+ may still be pending \(stopped\). Known spend: 7")
        self.assertEqual(self.states(), [None])
        await client.aclose()

    async def test_a_provider_error_survives_a_failed_settlement(self):
        client = await self.start("valkey")
        def refuse(request):
            self.valkey.down = True
            return httpx.Response(400, json={"error": {"message": "Bad input", "type": "invalid_request_error"}})

        with mock.patch(f"{__name__}.reply", refuse), self.assertLogs(settlement.__name__):
            response = await client.post("/v1/chat/completions", json={
                "model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]})
        self.assertEqual(response.status_code, 400)
        self.assertEqual(self.states(), [None])
        await client.aclose()
        await self.lifespan.__aexit__(None, None, None)

    async def test_a_ledger_that_contradicts_the_hold_still_fails(self):
        client = await self.start("sqlite")

        def replaced():
            with closing(sqlite3.connect(self.path)) as db, db:
                db.execute("UPDATE budget_ledger SET id = ?", ("0" * 32,))

        with mock.patch.object(self, "break_store", replaced):
            response = await client.post("/v1/chat/completions", json={
                "model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]})
        self.assertGreaterEqual(response.status_code, 500)
        await client.aclose()
        await self.lifespan.__aexit__(None, None, None)

    async def test_minute_limits_cannot_take_back_a_reply(self):
        from forgebench_gateway import standalone_minute_limits
        from forgebench_gateway.gateway_core.errors import GatewayError
        from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter

        client = await self.start(
            "sqlite", compose_client_limits=True, client_limits={"a": MinuteLimiter(rpm=9, tpm=10**6)},
            client_limits_db=self.path.with_name("minutes.db"),
        )
        broken = mock.AsyncMock(side_effect=GatewayError(503, "Gateway rate limit unavailable"))
        with (
            mock.patch.object(self, "break_store"), self.assertLogs(standalone_minute_limits.__name__),
            mock.patch("forgebench_gateway.gateway_core.sqlite_rate_limit.SQLiteMinutes.settle", broken),
        ):
            response = await client.post("/v1/chat/completions", json={
                "model": "chat", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]})
        self.assertEqual(response.status_code, 200)
        self.assertEqual(self.states(), [7])
        await client.aclose()
        await self.lifespan.__aexit__(None, None, None)


class FullDiskTest(LedgerCase):
    def test_a_full_disk_delays_the_settlement(self):
        # A file size limit stops the journal like a full disk does. It covers the whole process.
        script = """
import asyncio, resource, sys
from forgebench_gateway.gateway_core import settlement, sqlite_writer
from forgebench_gateway.gateway_core.budget import Hold
from test_settlement import group, holds
path, ledger = sys.argv[1:]
soft, hard = resource.getrlimit(resource.RLIMIT_FSIZE)
async def main():
    budget, items = group(path, ledger), [Hold(f"h{i}", 10) for i in range(5)]
    await asyncio.gather(*(budget.reserve(item) for item in items))
    resource.setrlimit(resource.RLIMIT_FSIZE, (1024, hard))
    late = await asyncio.gather(*(
        settlement.settle(lambda item=item: budget.settle(item, 4), item.attempt, 4) for item in items))
    assert late == [False] * 5, late
    try:
        await budget.reserve(Hold("more", 1))
    except Exception as error:
        assert sqlite_writer.unavailable(error), error
    else:
        raise AssertionError("Reserved on a full disk")
    resource.setrlimit(resource.RLIMIT_FSIZE, (soft, hard))
    assert set(holds(path).values()) == {(10, None)}, holds(path)
    async with settlement.app_lifetime():
        pass
    assert set(holds(path).values()) == {(10, 4)} and len(holds(path)) == 5, holds(path)
asyncio.run(main())
"""
        done = subprocess.run(
            [sys.executable, "-c", script, str(self.path), self.ledger], capture_output=True, text=True,
            env={**os.environ, "PYTHONPATH": os.pathsep.join(p for p in sys.path if p)}, timeout=60,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(re.findall("Known spend: 4", done.stderr)), 5)


if __name__ == "__main__":
    unittest.main()
