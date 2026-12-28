"""Small faults that the review of the native gateway found in both gateways."""

import asyncio
import json
import os
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

from forgebench_gateway.gateway_core.audio_duration import AudioTooLong, probe_seconds
from forgebench_gateway.gateway_core.errors import mask_patterns
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.gateway_core.valkey_rate_limit import ValkeyMinutes
from forgebench_gateway.gateway_core.valkey_slots import ValkeySlots
from forgebench_gateway.providers import transport


class SlowStore:
    """Takes a moment for the first command, as a store across a network does."""

    def __init__(self, first):
        self.first, self.operations = first, []

    def register_script(self, _):
        async def run(*, keys, args):
            self.operations.append(args[0])
            if len(self.operations) == 1:
                await asyncio.sleep(.05)
                return self.first
            return 1
        return run


class KnownFaultsTest(unittest.IsolatedAsyncioTestCase):
    async def cancel(self, work):
        task = asyncio.create_task(work)
        await asyncio.sleep(.01)
        for _ in range(2):
            task.cancel()
            await asyncio.sleep(0)
        with self.assertRaises(asyncio.CancelledError):
            await task

    async def test_a_cancelled_client_gives_back_its_slot_and_its_minute(self):
        store = SlowStore(1)
        await self.cancel(ValkeySlots(store, "n").acquire(client=("a", 1), team=None))
        self.assertEqual(store.operations, ["acquire", "release"])
        for pending, undo in ((True, "release"), (False, "rollback")):
            store = SlowStore([1, 0, b"0", b"0"])
            minutes = ValkeyMinutes(store, "n", {"a": MinuteLimiter(rpm=5)}, {})

            async def reserve():
                async with minutes.reserve("a", "m", 1, pending=pending):
                    self.fail("cancelled")

            await self.cancel(reserve())
            self.assertEqual(store.operations, ["hold" if pending else "admit", undo])

    def test_an_impossible_webm_is_too_long(self):
        def element(name, body):
            return name + bytes([0x40 | len(body) >> 8, len(body) & 255]) + body

        for scale, duration in ((b"\xff" * 200, b"\x7f\xef" + b"\xff" * 6), (b"\x0f\x42\x40", b"\x7f\xef" + b"\xff" * 6)):
            info = element(b"\x2a\xd7\xb1", scale) + element(b"\x44\x89", duration)
            with self.assertRaises(AudioTooLong):
                probe_seconds(
                    element(b"\x1aE\xdf\xa3", b"webm") + element(b"\x18\x53\x80\x67", element(b"\x15\x49\xa9\x66", info)),
                    filename="a.webm", limit=60,
                )

    def test_keys_after_an_escape_are_masked(self):
        raw = json.dumps({"detail": "Used key:\nsk-abcdefgh12345678\tBearer abcdefgh12345678"})
        self.assertEqual(mask_patterns(raw), '{"detail": "Used key:\\n***\\tBearer ***"}')
        self.assertEqual(mask_patterns("task-abcdefgh12345678"), "task-abcdefgh12345678")

    def test_a_revocation_is_synced_like_a_charge(self):
        with TemporaryDirectory() as folder:
            keys = SQLiteClientKeys(Path(folder).resolve() / "keys.db")
            with keys._write() as db:
                self.assertEqual(db.execute("PRAGMA synchronous").fetchone()[0], 3)

    def test_unusable_proxy_settings_stop_the_start(self):
        proxies = {"HTTPS_PROXY": "http://127.0.0.1:9", "NO_PROXY": "fd00::/8"}
        with mock.patch.dict(os.environ, proxies):
            with self.assertRaisesRegex(ValueError, "NO_PROXY"):
                transport.validate_configuration()
            os.environ["NO_PROXY"] = "example.com,10.0.0.0/8"
            transport.validate_configuration()


if __name__ == "__main__":
    unittest.main()
