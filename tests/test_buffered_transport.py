"""Compare complete requests on the aiohttp transport with the HTTPX path they bypass."""

import asyncio
import gzip
import importlib.util
import logging
import unittest
from contextlib import contextmanager
from unittest.mock import patch

import httpx

from forgebench_gateway.gateway_core import budget_evidence
from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.providers import transport

OK = b"HTTP/1.1 200 OK\r\nX-Multi: a\r\nx-multi: b\r\nSet-Cookie: s=1\r\nContent-Length: 2\r\n\r\n{}"


@contextmanager
def through_httpx():
    """HTTPX logs each request at INFO, so the transport leaves such requests to it."""
    log = logging.getLogger("httpx")
    level, disabled = log.level, log.propagate
    log.setLevel(logging.INFO)
    log.propagate = False
    log.addHandler(handler := logging.NullHandler())
    try:
        yield
    finally:
        log.removeHandler(handler)
        log.setLevel(level)
        log.propagate = disabled


class Provider:
    """Record the exact bytes of each request and answer with scripted ones."""

    def __init__(self, *replies):
        self.replies = list(replies)
        self.requests = []
        self.connections = 0

    async def __aenter__(self):
        self.server = await asyncio.start_server(self.serve, "127.0.0.1", 0)
        self.url = f"http://127.0.0.1:{self.server.sockets[0].getsockname()[1]}/v1/chat?a=b%20c"
        return self

    async def __aexit__(self, *_):
        self.server.close()

    async def serve(self, reader, writer):
        self.connections += 1
        try:
            while True:
                head = await reader.readuntil(b"\r\n\r\n")
                size = int(head.lower().split(b"content-length:")[1].split(b"\r\n")[0])
                self.requests.append(head + await reader.readexactly(size))
                reply = self.replies.pop(0) if len(self.replies) > 1 else self.replies[0]
                if reply is None:
                    await asyncio.sleep(30)
                writer.write(reply)
                await writer.drain()
                if b"content-length" not in reply.lower() or b"cut" in reply:
                    return
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            writer.close()


@unittest.skipUnless(importlib.util.find_spec("aiohttp"), "Requires the transport extra")
class BufferedTransportTest(unittest.IsolatedAsyncioTestCase):
    async def exchange(self, reply, *, headers=None, httpx_path=False, timeout=5.0, limit=1, url=None):
        """Return everything a caller, the tracker, the spend record and the provider can see."""
        pools = transport.ClientPools(transport_name="aiohttp")
        async with Provider(*(reply if isinstance(reply, list) else [reply])) as provider, pools.lifespan():
            calls = []
            original = transport._DirectClient.send_buffered

            async def counted(client, request):
                calls.append(request)
                return await original(client, request)

            transport._DirectClient.send_buffered = counted
            try:
                with (
                    pools.bind(), transport.native_attempts(limit), transport.track_dispatch() as tracker,
                    budget_evidence.capture() as evidence, through_httpx() if httpx_path else _nothing(),
                ):
                    results = []
                    for _ in range(2):
                        try:
                            response = await transport.send(
                                url or provider.url, headers=headers or {"content-type": "application/json"},
                                content=b'{"a":1}', timeout=timeout, secrets=("secret-key",),
                            )
                            results.append((
                                response.status_code, response.content, response.headers.raw,
                                list(response.headers.items()), response.is_closed, response.text,
                            ))
                        except GatewayError as exc:
                            results.append((
                                type(exc), exc.status_code, exc.detail, exc.headers, exc.upstream,
                                exc.reply_rejected, type(exc.__cause__),
                            ))
                    pool = next(iter(pools._loops[asyncio.get_running_loop()].values()))
                    slots = pool._transport._slots._available
            finally:
                transport._DirectClient.send_buffered = original
            self.assertEqual(bool(calls), not httpx_path)
            requests = [r.replace(provider.url.split("/")[2].encode(), b"HOST") for r in provider.requests]
            return results, tracker.started, evidence.sends, requests, provider.connections, slots

    async def assert_same(self, reply, **options):
        direct = await self.exchange(reply, **options)
        self.assertEqual(direct, await self.exchange(reply, httpx_path=True, **options))
        self.assertEqual(direct[-1], transport.MAX_CONNECTIONS)
        return direct

    async def test_request_bytes(self):
        for headers in (
            {"content-type": "application/json", "accept": "application/json", "authorization": "Bearer secret-key"},
            {"Authorization": "Bearer secret-key", "Content-Type": "application/json", "X-Custom": "a, b"},
            {"user-agent": "sdk/1", "Accept-Encoding": "identity", "connection": "keep-alive"},
            {"x-api-key": "secret-key", "anthropic-version": "2023-06-01"},
        ):
            with self.subTest(headers=headers):
                results, _, _, requests, connections, _ = await self.assert_same(OK, headers=headers)
                self.assertEqual(results[0][0], 200)
                self.assertEqual(connections, 1)
                # A provider cookie is never returned with a later request.
                self.assertNotIn(b"cookie", b"".join(requests).lower())

    async def test_responses(self):
        packed = gzip.compress(b'{"b":2}')
        chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"
        error = b'{"error":{"message":"bad secret-key","type":"x"}}'
        for name, reply in {
            "gzip": b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: %d\r\n\r\n%b" % (len(packed), packed),
            "bad gzip": b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 2\r\n\r\n{}",
            "chunked": chunked.replace(b"Transfer", b"X-Content-Length: 1\r\nTransfer") + b"2\r\n{}\r\n0\r\n\r\n",
            "bad chunk": chunked + b"zz\r\n",
            "empty": b"HTTP/1.1 204 No Content\r\nX-Content-Length: 0\r\n\r\n",
            "until close": b"HTTP/1.1 200 OK\r\n\r\n{}",
            "latin-1": b"HTTP/1.1 200 OK\r\nX-Name: caf\xe9\r\nContent-Length: 2\r\n\r\n{}",
            "cut": b"HTTP/1.1 200 OK\r\nX-Cut: cut\r\nContent-Length: 9\r\n\r\n{}",
            "cut before headers": b"HTTP/1.1 200 OK\r\nX-Cut: cut",
            "invalid": b"nonsense cut\r\n\r\n",
            "error": b"HTTP/1.1 429 Slow\r\nRetry-After: 3\r\nContent-Length: %d\r\n\r\n%b" % (len(error), error),
            "large error": b"HTTP/1.1 500 No\r\nContent-Length: 70000\r\n\r\n" + b"x" * 70000,
            "redirect": b"HTTP/1.1 307 Go\r\nLocation: http://127.0.0.2/\r\nContent-Length: 0\r\n\r\n",
            "bad redirect": b"HTTP/1.1 302 Go\r\nLocation: http://[/\r\nContent-Length: 0\r\n\r\n",
        }.items():
            with self.subTest(name):
                await self.assert_same(reply)

    async def test_deadlines_and_failed_connections(self):
        for reply in ([None], [b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{}", None]):
            with self.subTest(reply=reply):
                results = (await self.assert_same(reply, timeout=0.1))[0]
                self.assertIs(results[0][-1], TimeoutError)
        with self.subTest("refused"):
            for limit in (1, 2):
                results, started, sends, *_ = await self.assert_same(
                    OK, url="http://127.0.0.1:1/v1/chat", limit=limit,
                )
                self.assertIsNone(results[0][1])
                self.assertFalse(started)

    async def test_slow_connection_can_be_retried(self):
        import aiohttp

        async def stall(*_):
            await asyncio.sleep(30)

        with (
            patch.object(aiohttp.TCPConnector, "_create_connection", stall),
            patch.object(transport, "CONNECT_TIMEOUT_S", 0.05),
        ):
            for limit in (1, 2):
                results, started, *_ = await self.assert_same(OK, limit=limit)
                self.assertIs(results[0][-1], httpx.ConnectTimeout)
                self.assertFalse(started)

    async def test_cancellation_frees_the_connection(self):
        pools = transport.ClientPools(transport_name="aiohttp")
        async with Provider(None) as provider, pools.lifespan():
            with pools.bind():
                task = asyncio.create_task(transport.send(provider.url, headers={}, content=b"{}", timeout=5))
                while not provider.requests:
                    await asyncio.sleep(0)
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await task
                direct = transport.client(transport._origin(provider.url))._transport
                self.assertEqual(direct._slots._available, transport.MAX_CONNECTIONS)
                self.assertFalse(direct._connectors[True]._acquired)


@contextmanager
def _nothing():
    yield


if __name__ == "__main__":
    unittest.main()
