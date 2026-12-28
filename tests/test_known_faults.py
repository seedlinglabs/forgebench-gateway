"""Small faults that the review of the native gateway found in both gateways."""

import asyncio
import json
import os
import socket
import struct
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest import mock

import httpx

from forgebench_gateway.gateway_core.audio_duration import AudioTooLong, probe_seconds
from forgebench_gateway.gateway_core.errors import GatewayError, mask_patterns
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.gateway_core.valkey_rate_limit import ValkeyMinutes
from forgebench_gateway.gateway_core.valkey_slots import ValkeySlots
from forgebench_gateway.providers import transport
from forgebench_gateway.providers.openai_chat import _Relay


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

    async def serve(self, script):
        """A provider that writes each step of script and then closes, or resets if a step is None."""
        async def provider(reader, writer):
            head = await reader.readuntil(b"\r\n\r\n")
            await reader.readexactly(int(head.lower().split(b"content-length: ")[1].split(b"\r")[0]))
            for step in script:
                if step is None:
                    writer.get_extra_info("socket").setsockopt(
                        socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0),
                    )
                    writer.transport.abort()
                    return
                writer.write(step)
                await asyncio.sleep(.03)
            writer.close()

        server = await asyncio.start_server(provider, "127.0.0.1", 0)
        self.addCleanup(server.close)
        return f"http://127.0.0.1:{server.sockets[0].getsockname()[1]}/v1"

    async def test_a_broken_reply_fails_at_once_and_is_never_a_clean_end(self):
        chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n"
        closing = b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n"
        for name, script in (
            ("bad chunk", [chunked, b"2\r\n{}\r\n", b"zz\r\nx\r\n"]), ("bad first chunk", [chunked, b"zz\r\nx\r\n"]),
            ("bad chunk with the head", [chunked + b"2\r\n{}\r\nzz\r\nx\r\n"]), ("reset", [closing + b"{}", None]),
            ("reset within a length", [b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{}", None]),
        ):
            for backend in ("aiohttp", "httpx"):
                for _ in range(5):
                    with self.subTest(name=name, backend=backend):
                        url = await self.serve(script)
                        pools = transport.ClientPools(transport_name=backend)
                        async with pools.lifespan(), asyncio.timeout(2):
                            with pools.bind():
                                with self.assertRaises(GatewayError):
                                    await transport.send(url, headers={}, content=b"{}", timeout=60)
                                with self.assertRaises((GatewayError, httpx.HTTPError)):
                                    async for _chunk in await transport.open_stream(
                                        url, headers={}, content=b"{}", timeout=60,
                                    ):
                                        pass

    async def test_events_before_a_broken_one_in_the_same_read_arrive(self):
        good, bad = b'data: {"choices":[],"n":1}\n\n', b'data: {"choices":1}\n\n'
        for backend in ("aiohttp", "httpx"):
            with self.subTest(backend):
                url = await self.serve([b"HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n" + good + bad + good])
                pools = transport.ClientPools(transport_name=backend)
                async with pools.lifespan():
                    with pools.bind():
                        stream = await transport.open_stream(
                            url, headers={}, content=b"{}", timeout=9, translate=_Relay("m", secrets=()),
                        )
                        self.assertEqual(await anext(stream), good)
                        with self.assertRaises(GatewayError):
                            await anext(stream)
                        with self.assertRaises(StopAsyncIteration):
                            await anext(stream)

    async def test_a_complete_reply_before_a_reset_stays_complete(self):
        url = await self.serve([b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}", None])
        pools = transport.ClientPools(transport_name="aiohttp")
        async with pools.lifespan():
            with pools.bind():
                self.assertEqual((await transport.send(url, headers={}, content=b"{}", timeout=9)).content, b"{}")

    async def test_events_before_a_malformed_chunk_always_count(self):
        event = b"data: 1\n\n"
        chunk = b"%x\r\n%b\r\n" % (len(event), event)
        head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: Chunked\r\n\r\n"
        for script in ([head, chunk + b"zz\r\n"], [head + chunk + chunk + b"zz\r\n"], [head + chunk, chunk + b"zz\r\n"],
                       [head + chunk, None], [head[:20], head[20:] + chunk + chunk + b"zz\r\n"]):
            for backend in ("aiohttp", "httpx"):
                if None in script and backend == "httpx":
                    continue  # The reset can reach httpx before it reads.
                for _ in range(10):
                    with self.subTest(script=script, backend=backend):
                        url = await self.serve(script)
                        pools = transport.ClientPools(transport_name=backend)
                        got = b""
                        async with pools.lifespan(), asyncio.timeout(2):
                            with pools.bind(), self.assertRaises((GatewayError, httpx.HTTPError)):
                                stream = await transport.open_stream(url, headers={}, content=b"{}", timeout=60)
                                await asyncio.sleep(.05)  # Let the break arrive before the next read.
                                async for read in stream:
                                    got += read
                        self.assertEqual(got, event * b"".join(filter(None, script)).count(event))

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
