"""Check the shared script connection against a small in-process RESP server."""

import asyncio
import os
import shutil
import ssl
import subprocess
import tempfile
import unittest
from unittest.mock import patch

try:
    import hiredis
    from redis.asyncio import BlockingConnectionPool, Redis
except ImportError:
    raise unittest.SkipTest("Install the Valkey extra") from None

from forgebench_gateway.gateway_core.valkey_pipeline import PipelinedScripts
from forgebench_gateway.gateway_core.valkey_policy import shared_stores


class PipelineTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.connections = 0
        self.ran = []
        self.handshake = True
        self.replies = True
        self.reading = asyncio.Event()
        self.reading.set()
        server = await asyncio.start_server(self.serve, "127.0.0.1", 0)
        self.addCleanup(server.close)
        self.port = server.sockets[0].getsockname()[1]

    async def serve(self, reader, writer):
        self.connections += 1
        parser = hiredis.Reader()
        try:
            while True:
                await self.reading.wait()
                if not (data := await reader.read(65536)):
                    break
                parser.feed(data)
                while (command := parser.gets()) is not False:
                    if command[0] == b"CLIENT":
                        if self.handshake:
                            writer.write(b"+OK\r\n")
                        continue
                    self.ran.append(command[3])
                    if self.replies:
                        writer.write(b"$%d\r\n%b\r\n" % (len(command[3]), command[3]))
        except ConnectionError:
            pass
        finally:
            writer.close()

    def scripts(self, **options):
        pool = BlockingConnectionPool.from_url(
            f"redis://127.0.0.1:{self.port}", socket_connect_timeout=.2, socket_timeout=.2, **options,
        )
        return PipelinedScripts(Redis.from_pool(pool), timeout=.3)

    async def test_waiting_callers_share_one_failed_connection_attempt(self):
        self.handshake = False
        async with self.scripts() as scripts:
            run = scripts.register_script("")
            async with asyncio.timeout(1):
                results = await asyncio.gather(*(run(args=[b"x"]) for _ in range(20)), return_exceptions=True)
            self.assertTrue(all(isinstance(r, ConnectionError) for r in results), results)
            self.assertEqual((self.connections, self.ran), (1, []))
            self.handshake = True
            self.assertEqual(await run(args=[b"next"]), b"next")

    async def test_cancelling_the_first_caller_keeps_the_attempt(self):
        async with self.scripts() as scripts:
            run = scripts.register_script("")
            tasks = [asyncio.create_task(run(args=[b"%d" % i])) for i in range(9)]
            await asyncio.sleep(0)
            tasks[0].cancel()
            results = await asyncio.gather(*tasks, return_exceptions=True)
            self.assertIsInstance(results[0], asyncio.CancelledError)
            self.assertEqual(results[1:], [b"%d" % i for i in range(1, 9)])
            self.assertEqual(self.connections, 1)

    async def test_unsent_scripts_never_run_after_their_callers_failed(self):
        async with self.scripts() as scripts:
            run = scripts.register_script("")
            await run(args=[b"open"])
            self.reading.clear()
            self.replies = False
            # The server's pending read takes the first command, then stops.
            results = await asyncio.gather(
                run(args=[b"first"]), run(args=[b"large", bytes(16_000_000)]), run(args=[b"unsent"]),
                return_exceptions=True,
            )
            self.assertTrue(all(isinstance(r, ConnectionError) for r in results), results)
            self.reading.set()
            await asyncio.sleep(.3)
            self.assertNotIn(b"unsent", self.ran)

    async def test_close_fails_requests_waiting_for_a_connection(self):
        self.handshake = False
        scripts = self.scripts()
        waiting = asyncio.create_task(scripts.register_script("")(args=[b"x"]))
        while not self.connections:
            await asyncio.sleep(.01)
        async with asyncio.timeout(.1):
            await scripts.aclose()
        with self.assertRaises(ConnectionError):
            await waiting
        self.assertEqual(self.ran, [])

    async def test_event_loops_do_not_share_connections(self):
        async with self.scripts() as scripts:
            run = scripts.register_script("")

            async def calls(name):
                for i in range(50):
                    sent = [b"%b%d.%d" % (name, i, j) for j in range(3)]
                    self.assertEqual(await asyncio.gather(*(run(args=[value]) for value in sent)), sent)

            other = asyncio.create_task(asyncio.to_thread(asyncio.run, calls(b"b")))
            async with asyncio.timeout(5):
                await calls(b"a")
                await other
            self.assertEqual(self.connections, 2)

    async def test_resp3_is_refused(self):
        with self.assertRaises(ValueError):
            self.scripts(protocol=3)

    @unittest.skipUnless(shutil.which("openssl"), "needs openssl")
    async def test_tls_checks_the_host_name(self):
        with tempfile.TemporaryDirectory() as root:
            cert, key = f"{root}/cert.pem", f"{root}/key.pem"
            subprocess.run([
                "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=localhost",
                "-addext", "subjectAltName=DNS:localhost", "-keyout", key, "-out", cert,
            ], check=True, capture_output=True)
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.load_cert_chain(cert, key)
            server = await asyncio.start_server(self.serve, "127.0.0.1", 0, ssl=context)
            self.addCleanup(server.close)
            port = server.sockets[0].getsockname()[1]
            asyncio.get_running_loop().set_exception_handler(lambda *_: None)
            for pipeline in (False, True):
                for host, accepted in (("localhost", True), ("127.0.0.1", False)):
                    with self.subTest(pipeline=pipeline, host=host), patch.dict(os.environ, {"SSL_CERT_FILE": cert}):
                        stores = shared_stores(
                            {"valkey_budget_namespace": "n", "valkey_pipeline": pipeline},
                            environ={"FORGEBENCH_GATEWAY_VALKEY_URL": f"rediss://{host}:{port}"},
                        )
                        self.ran.clear()
                        async with stores["_owned_valkey_client"] as client:
                            run = client.register_script("")
                            if accepted:
                                self.assertEqual(await run(args=[b"x"]), b"x")
                            else:
                                with self.assertRaisesRegex(Exception, "IP address mismatch|certificate|connect"):
                                    await run(args=[b"x"])
                                self.assertEqual(self.ran, [])
