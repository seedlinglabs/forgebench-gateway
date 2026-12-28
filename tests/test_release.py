"""A reservation whose reply was lost, for a call that was never sent, gives its money back."""

import asyncio
import random
import unittest
from unittest import mock

from budget_model import Ledger

from forgebench_gateway.gateway_core import settlement
from forgebench_gateway.gateway_core.budget import Hold, budget_admit
from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.gateway_core.valkey_budget import ValkeyCalendarBudget, provision_month

LIMIT = 400


class Primary:
    """The model ledger. `fates` says what becomes of the next commands: ok, lost, deaf or seconds of delay."""

    def __init__(self, clock):
        self.ledger, self.fates, self.late = Ledger(clock), [], set()

    def register_script(self, _):
        async def call(*, keys, args):
            fate = self.fates.pop(0) if self.fates else "ok"
            if fate == "ok":
                return self.ledger.run(keys, args)
            if fate == "deaf":
                self.ledger.run(keys, args)
            elif fate == "hang":
                self.ledger.run(keys, args)
                await asyncio.sleep(3600)
            elif fate != "lost":
                async def arrive():
                    await asyncio.sleep(fate)
                    self.ledger.run(keys, args)
                task = asyncio.create_task(arrive())
                self.late.add(task)
                task.add_done_callback(self.late.discard)
            raise ConnectionError("No reply")
        return call

    def rows(self):
        """Each attempt with its actual amount, and the money held and spent, which must fit under the cap."""
        held = spent = 0
        rows = {}
        for table in self.ledger.data.values():
            for field, value in table.items():
                if field.startswith(b"a:"):
                    rows[field[2:].decode()] = value.split(b":")[0].decode() or None
                elif field.startswith(b"s:"):
                    cap, used, now = map(int, value.split(b":"))
                    assert used + now <= cap
                    held, spent = max(held, now), max(spent, used)
        return rows, held, spent


class ReleaseTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        # Real time, a thousand times faster.
        for name, value in dict(_RETRY=(0.00005, 0.005), _RELEASE=(0.6, 0.03)).items():
            patch = mock.patch.object(settlement, name, value)
            patch.start()
            self.addCleanup(patch.stop)
        await self.open()

    async def open(self):
        self.primary = Primary(lambda: 1_797_336_000)
        await provision_month(self.primary, "test", "2026-12")
        self.store = ValkeyCalendarBudget(self.primary, "test", daily={"client:a": LIMIT}, monthly={})
        self.count = 0

        def quote(_):
            self.count += 1
            return Hold(f"2026-12:15:{self.count:032x}", 90)

        self.admit = budget_admit(self.store, quote, lambda *_: 7)

    async def idle(self):
        while settlement._waiting().tasks or self.primary.late:
            await asyncio.sleep(0.001)

    async def test_every_way_to_lose_a_reservation(self):
        for fates in (
            ["deaf"], ["lost"], [0.001], [0.03], [0.2], ["deaf", "lost"], ["deaf", "deaf"], ["deaf", 0.05],
            ["lost", "ok", "lost"], ["lost", "ok", "deaf"], [0.05, "ok", 0.1], [0.05, "ok", "ok", "deaf"],
        ):
            with self.subTest(fates=fates), self.assertLogs(settlement.logger, "INFO") as logs:
                before = self.primary.rows()[2]
                self.primary.fates = list(fates)
                with self.assertRaises(GatewayError) as error:
                    await self.admit(None)
                self.assertEqual(error.exception.status_code, 503)
                await self.idle()
                rows, held, spent = self.primary.rows()
                self.assertEqual((rows[f"2026-12:15:{self.count:032x}"], held, spent), ("0", 0, before))
                self.assertIn("is uncertain", logs.output[0])
                self.assertIn("was released", logs.output[-1])

    async def test_a_client_that_leaves_while_its_money_is_reserved(self):
        self.primary.fates = ["hang"]
        task = asyncio.create_task(self.admit(None))
        await asyncio.sleep(0.001)
        self.assertEqual(self.primary.rows()[1], 90)
        task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await task
        await self.idle()
        self.assertEqual(self.primary.rows()[1:], (0, 0))

    async def test_only_admitted_calls_hold_money(self):
        for seed in range(30):
            await self.open()
            rng = random.Random(seed)
            self.primary.fates = [rng.choice(["ok", "ok", "ok", "lost", "deaf", rng.random() / 20]) for _ in range(40)]
            admitted = []
            for _ in range(12):
                try:
                    admitted.append(await self.admit(None))
                except Exception as error:
                    self.assertIn(error.status_code, (429, 503))
                self.primary.rows()
                await asyncio.sleep(rng.random() / 500)
            await self.idle()
            rows, held, _ = self.primary.rows()
            self.assertEqual((list(rows.values()).count(None), held), (len(admitted), 90 * len(admitted)), seed)
            for finish in admitted:
                await finish(None)
            await self.idle()
            self.assertEqual(self.primary.rows()[1], 0)

    async def test_shutdown_and_bounds(self):
        self.primary.fates = ["lost"] * 10**6
        with mock.patch.object(settlement, "_RELEASES", 5):
            async with settlement.app_lifetime(0.02):
                for _ in range(9):
                    with self.assertRaises(GatewayError):
                        await self.admit(None)
                self.assertEqual(len(settlement._waiting().tasks), 5)
        self.assertFalse(settlement._waiting().tasks)
        self.assertEqual(settlement._waiting().releases, 0)


if __name__ == "__main__":
    unittest.main()
