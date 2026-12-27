"""Provider connections over TLS: verification, and reuse of idle connections."""

import asyncio
import importlib.util
import os
import shutil
import ssl
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.providers import transport

load_tls = transport._tls.__wrapped__


class Edge:
    """An HTTPS provider that answers with the number of the connection a request arrived on."""

    def __init__(self, context):
        self.context = context
        self.connections = self.waiting = 0
        self.writers = {}
        self.bodies = []
        self.gate = asyncio.Event()
        self.gate.set()

    async def __aenter__(self):
        self.server = await asyncio.start_server(self.serve, "127.0.0.1", 0, ssl=self.context, backlog=1024)
        self.port = self.server.sockets[0].getsockname()[1]
        return self

    async def __aexit__(self, *_):
        self.server.close()
        for writer in self.writers.values():
            writer.close()

    async def serve(self, reader, writer):
        self.connections += 1
        number = self.connections
        self.writers[number] = writer
        try:
            while True:
                head = await reader.readuntil(b"\r\n\r\n")
                self.bodies.append(await reader.readexactly(int(head.lower().split(b"content-length:")[1].split()[0])))
                self.waiting += 1
                await self.gate.wait()
                self.waiting -= 1
                body = b"%d" % number
                writer.write(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n%b" % (len(body), body))
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            writer.close()

    async def send(self, host="localhost"):
        response = await transport.send(f"https://{host}:{self.port}/v1", headers={}, content=b"{}", timeout=20)
        return int(response.content)

    async def together(self, count):
        """Hold count requests open at once, so that each needs its own connection."""
        self.gate.clear()
        tasks = [asyncio.create_task(self.send()) for _ in range(count)]
        while self.waiting < count:
            await asyncio.sleep(0.01)
            for task in tasks:
                if task.done():
                    task.result()
        self.gate.set()
        return await asyncio.gather(*tasks)


@unittest.skipUnless(shutil.which("openssl"), "needs openssl")
@unittest.skipUnless(importlib.util.find_spec("aiohttp"), "needs aiohttp")
class ProviderTLSTest(unittest.IsolatedAsyncioTestCase):
    @classmethod
    def setUpClass(cls):
        root = tempfile.TemporaryDirectory()
        cls.addClassCleanup(root.cleanup)
        cls.cert, key = f"{root.name}/cert.pem", f"{root.name}/key.pem"
        subprocess.run([
            "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=localhost",
            "-addext", "subjectAltName=DNS:localhost", "-keyout", key, "-out", cls.cert,
        ], check=True, capture_output=True)
        cls.server = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        cls.server.load_cert_chain(cls.cert, key)

    def pools(self, trusted=True):
        with patch.dict(os.environ, {"SSL_CERT_FILE": self.cert} if trusted else {}):
            if not trusted:
                os.environ.pop("SSL_CERT_FILE", None)
            context = load_tls()
        patcher = patch.object(transport, "_tls", lambda: context)
        patcher.start()
        self.addCleanup(patcher.stop)
        self.assertEqual((context.verify_mode, context.check_hostname), (ssl.CERT_REQUIRED, True))
        return transport.ClientPools(transport_name="aiohttp")

    async def test_untrusted_certificates_and_other_names_are_refused_before_sending(self):
        # asyncio reports each handshake that the client gave up.
        asyncio.get_running_loop().set_exception_handler(lambda *_: None)
        for trusted, host in ((False, "localhost"), (True, "127.0.0.1")):
            with self.subTest(trusted=trusted, host=host):
                pools = self.pools(trusted)
                async with Edge(self.server) as edge, pools.lifespan():
                    with pools.bind():
                        if trusted:
                            await edge.send()
                        with transport.track_dispatch() as tracker, self.assertRaises(GatewayError) as failed:
                            await edge.send(host)
                self.assertIn("CERTIFICATE_VERIFY_FAILED", repr(failed.exception.__cause__.__cause__))
                self.assertFalse(tracker.started)

    async def test_the_newest_idle_connection_is_used_first(self):
        pools = self.pools()
        async with Edge(self.server) as edge, pools.lifespan():
            with pools.bind():
                self.assertEqual(sorted(await edge.together(5)), [1, 2, 3, 4, 5])
                newest = await edge.send()
                self.assertEqual([await edge.send() for _ in range(5)], [newest] * 5)
                # A connection the provider has closed is passed over.
                edge.writers[newest].close()
                await asyncio.sleep(0.1)
                other = await edge.send()
                self.assertNotEqual(other, newest)
                self.assertEqual(await edge.send(), other)
                self.assertEqual(edge.connections, 5)

    async def test_large_bodies_arrive_whole_in_bounded_writes(self):
        import aiohttp
        from forgebench_gateway.providers.aiohttp_transport import TLS_WRITE_BYTES

        real, writes = aiohttp.http_writer.StreamWriter.write, []

        async def record(writer, chunk, **options):
            writes.append(len(chunk))
            await real(writer, chunk, **options)

        exact, more = TLS_WRITE_BYTES, 2 * TLS_WRITE_BYTES + 1
        for context, size, expected in (
            (self.server, exact, [exact]), (self.server, more, [exact, exact, 1]), (None, more, [more]),
        ):
            for alternates in ((), (("https://localhost/v1", {}),)):  # An alternate selects the traced path.
                with self.subTest(tls=context is not None, size=size, traced=bool(alternates)):
                    pools, body = self.pools(), os.urandom(size)
                    async with Edge(context) as edge, pools.lifespan():
                        with pools.bind(), patch.object(aiohttp.http_writer.StreamWriter, "write", record):
                            writes.clear()
                            url = f"{'https' if context else 'http'}://localhost:{edge.port}/v1"
                            await transport.send(url, headers={}, content=body, timeout=20, alternates=alternates)
                    self.assertEqual(edge.bodies, [body])
                    self.assertEqual(writes, expected)

    async def test_an_expired_connection_is_not_used(self):
        with patch.object(transport, "KEEPALIVE_EXPIRY_S", 0.2):
            pools = self.pools()
            async with Edge(self.server) as edge, pools.lifespan():
                with pools.bind():
                    self.assertEqual([await edge.send(), await edge.send()], [1, 1])
                    await asyncio.sleep(0.3)
                    self.assertEqual(await edge.send(), 2)

    async def test_every_active_connection_is_kept_for_reuse(self):
        count = transport.MAX_KEEPALIVE_CONNECTIONS + 20
        with patch.object(transport, "CONNECT_TIMEOUT_S", 20):
            pools = self.pools()
            async with Edge(self.server) as edge, pools.lifespan():
                with pools.bind():
                    for _ in range(2):
                        self.assertEqual(len(set(await edge.together(count))), count)
                    self.assertEqual(edge.connections, count)


if __name__ == "__main__":
    unittest.main()
