"""Check how streams end: disconnects, broken providers, idle limits and slow clients.

A loopback provider answers over real sockets. The client side is plain ASGI, so
each test controls exactly when the client reads or leaves.
"""

import asyncio
import importlib.util
import json
import time
import unittest
from dataclasses import replace
from unittest.mock import patch

import httpx

from forgebench_gateway.embedding import ClientAccess, LeasedClientKeys, registration_digest
from forgebench_gateway.providers import anthropic_messages, transport
from forgebench_gateway.providers.openai_chat import FAMILIES
from forgebench_gateway.standalone import create_app

CHAT, MESSAGES = "/v1/chat/completions", "/v1/messages"
TOKEN = "test-client-token-" + "x" * 32


def delta(text, **fields):
    event = {"id": "c1", "model": "upstream", "choices": [{"index": 0, "delta": {"content": text}}], **fields}
    return b"data: " + json.dumps(event, separators=(",", ":")).encode() + b"\n\n"


def text_delta(text):
    event = {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}
    return b"event: content_block_delta\ndata: " + json.dumps(event).encode() + b"\n\n"


USAGE = {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
START = (
    b'event: message_start\ndata: {"type":"message_start","message":{"role":"assistant","model":"upstream",'
    b'"content":[],"usage":{"input_tokens":3,"output_tokens":1}}}\n\n'
)


class Provider:
    """Send each scripted item: bytes, a delay in seconds, or None to break the connection."""

    def __init__(self):
        self.script = []
        self.gone = asyncio.Event()

    async def __call__(self, reader, writer):
        try:
            while True:
                head = await reader.readuntil(b"\r\n\r\n")
                await reader.readexactly(int(head.lower().split(b"content-length: ")[1].split(b"\r\n")[0]))
                writer.write(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n")
                for item in self.script:
                    if item is None:
                        return
                    if isinstance(item, (int, float)):
                        # A disconnect ends the wait early.
                        try:
                            async with asyncio.timeout(item):
                                if not await reader.read(1):
                                    return
                        except TimeoutError:
                            continue
                    writer.write(b"%x\r\n%s\r\n" % (len(item), item))
                    await writer.drain()
                    await asyncio.sleep(0.002)  # Give each item its own read.
                writer.write(b"0\r\n\r\n")
        except (asyncio.IncompleteReadError, ConnectionError):
            pass
        finally:
            self.gone.set()
            writer.close()


class StreamCases:
    transport_name: str

    async def asyncSetUp(self):
        self.provider = Provider()
        server = await asyncio.start_server(self.provider, "127.0.0.1", 0)
        self.addCleanup(server.close)
        origin = "http://127.0.0.1:%d" % server.sockets[0].getsockname()[1]
        family = replace(FAMILIES["openai"], api_base=origin + "/v1")
        self.enterContext(patch.dict(FAMILIES, openai=family))
        self.enterContext(patch.object(anthropic_messages.MESSAGES, "base_url", origin))
        # The gateway must connect directly, whatever proxy this machine uses.
        self.enterContext(patch.dict("os.environ", NO_PROXY="*", no_proxy="*"))

    async def start(self, **environ):
        self.settled = []
        keys = LeasedClientKeys(max_age_seconds=60)
        access = ClientAccess("reader", frozenset({"chat", "writer"}), frozenset({CHAT, MESSAGES}))
        keys.publish({registration_digest(TOKEN): access}, revision=1, issued_at=int(time.time()))

        async def admit(client, call):
            async def finish(outcome):
                await asyncio.sleep(0)  # A real ledger suspends here.
                self.settled.append((outcome.state, outcome.usage, outcome.usage_final))
            return finish

        self.app = create_app(
            environ={
                "FORGEBENCH_GATEWAY_MODELS": json.dumps({"chat": "openai/gpt-4o-mini", "writer": "anthropic/claude-x"}),
                "OPENAI_API_KEY": "provider-key", "ANTHROPIC_API_KEY": "provider-key",
                "FORGEBENCH_GATEWAY_HTTP_TRANSPORT": self.transport_name, **environ,
            },
            client_keys=keys, client_concurrency={"reader": 1}, client_admit=admit,
        )
        await self.enterAsyncContext(self.app.router.lifespan_context(self.app))

    async def call(self, path=CHAT, *, leave_after=None, on_body=None):
        """Return the status and body messages. ``leave_after`` disconnects once that many chunks arrive."""
        body = json.dumps({
            "model": "chat" if path == CHAT else "writer", "stream": True, "max_tokens": 9,
            "messages": [{"role": "user", "content": "Hi"}],
        }).encode()
        sent, left, requested = [], asyncio.Event(), False

        async def receive():
            nonlocal requested
            if not requested:
                requested = True
                return {"type": "http.request", "body": body, "more_body": False}
            await left.wait()
            return {"type": "http.disconnect"}

        async def send(message):
            sent.append(message)
            if message["type"] == "http.response.body":
                if on_body is not None:
                    await on_body(message)
                if leave_after is not None and len(sent) - 1 == leave_after:
                    left.set()

        headers = [(b"authorization", b"Bearer " + TOKEN.encode()), (b"content-type", b"application/json")]
        scope = {
            "type": "http", "asgi": {"version": "3.0", "spec_version": "2.3"}, "http_version": "1.1", "method": "POST",
            "scheme": "http", "path": path, "raw_path": path.encode(), "query_string": b"", "root_path": "",
            "headers": headers, "client": ("127.0.0.1", 1), "server": ("127.0.0.1", 80), "state": {},
        }
        async with asyncio.timeout(10):
            await self.app(scope, receive, send)
        return sent[0]["status"], sent[1:]

    async def assert_released(self):
        """The only client slot and every provider connection are free again."""
        (pools,) = self.app.state.provider_pools._loops.values()
        for pool in pools.values():
            slots = pool._transport._slots if self.transport_name == "aiohttp" else pool._slots
            self.assertEqual(slots._available, transport.MAX_CONNECTIONS)
        self.provider.script = [delta("again"), b"data: [DONE]\n\n"]
        status, bodies = await self.call()
        self.assertEqual(status, 200)
        self.assertTrue(b"".join(m["body"] for m in bodies).endswith(b"data: [DONE]\n\n"))

    async def test_complete_streams_hide_usage_and_settle_it(self):
        await self.start()
        last = delta("", choices=[], usage=USAGE)
        done = b"data: [DONE]\n\n"
        events = [delta("one", usage=None), delta("two", usage=None), last, done]
        blob = b"".join(events)
        framings = {"single": events, "coalesced": [blob], "fragmented": [blob[i:i + 50] for i in range(0, len(blob), 50)]}
        for name, script in framings.items():
            with self.subTest(framing=name):
                self.settled.clear()
                self.provider.script = script
                status, bodies = await self.call()
                self.assertEqual(status, 200)
                expected = (delta("one") + delta("two") + done).replace(b'"upstream"', b'"chat"')
                self.assertEqual(b"".join(m["body"] for m in bodies), expected)
                self.assertEqual([m["more_body"] for m in bodies], [True] * (len(bodies) - 1) + [False])
                self.assertEqual(self.settled, [("complete", USAGE, True)])
        await self.assert_released()

    async def test_disconnect_closes_the_provider_and_settles_once(self):
        await self.start()
        for path, script in ((CHAT, [delta("one"), delta("two"), 5]), (MESSAGES, [START, text_delta("one"), 5])):
            with self.subTest(path=path):
                self.settled.clear()
                self.provider.gone.clear()
                self.provider.script = script
                began = asyncio.get_running_loop().time()
                status, bodies = await self.call(path, leave_after=2)
                self.assertEqual((status, len(bodies)), (200, 2))
                self.assertEqual([state for state, *_ in self.settled], ["interrupted"])
                async with asyncio.timeout(2):
                    await self.provider.gone.wait()
                self.assertLess(asyncio.get_running_loop().time() - began, 2)
                await self.assert_released()

    async def test_disconnect_while_the_client_is_not_reading(self):
        await self.start()
        self.provider.script = [delta("one"), delta("two"), 5]

        async def never(message):
            await asyncio.Event().wait()

        task = asyncio.create_task(self.call(on_body=never))
        await asyncio.sleep(0.1)
        self.assertEqual(self.settled, [])
        task.cancel()  # As the server does when it stops.
        with self.assertRaises(asyncio.CancelledError):
            await task
        self.assertEqual([state for state, *_ in self.settled], ["interrupted"])
        await self.assert_released()

    async def test_failed_send_settles_and_reaches_the_server(self):
        await self.start()
        self.provider.script = [delta("one"), delta("two"), 5]

        async def fail(message):
            raise OSError("client socket")

        with self.assertRaisesRegex(OSError, "client socket"):
            await self.call(on_body=fail)
        self.assertEqual([state for state, *_ in self.settled], ["interrupted"])
        await self.assert_released()

    async def test_broken_provider_ends_chat_with_an_error_event(self):
        await self.start()
        self.provider.script = [delta("one"), None]
        status, bodies = await self.call()
        self.assertEqual(status, 200)
        *_, error, end = (m["body"] for m in bodies)
        self.assertIn("provider stream for chat broke: RemoteProtocolError", json.loads(error[6:])["error"]["message"])
        self.assertEqual(end, b"")
        self.assertEqual([state for state, *_ in self.settled], ["failed"])
        await self.assert_released()

    async def test_broken_provider_raises_from_messages(self):
        await self.start()
        self.provider.script = [START, text_delta("one"), None]
        with self.assertRaises(httpx.RemoteProtocolError):
            await self.call(MESSAGES)
        self.assertEqual([state for state, *_ in self.settled], ["interrupted"])
        await self.assert_released()

    async def test_provider_error_event_ends_the_stream(self):
        await self.start()
        self.provider.script = [delta("one"), b'data: {"error":{"message":"overloaded","code":529}}\n\n', delta("late")]
        _, bodies = await self.call()
        body = b"".join(m["body"] for m in bodies)
        self.assertIn(b'"message":"overloaded"', body)
        self.assertNotIn(b"late", body)
        self.assertEqual([state for state, *_ in self.settled], ["failed"])
        await self.assert_released()

    async def test_idle_provider_times_out_only_after_the_first_event(self):
        await self.start(FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S="0.2")
        self.provider.script = [b": waiting\n\n", 0.4, delta("one"), 0.1, delta("two"), 0.1, delta("three"), 5]
        began = asyncio.get_running_loop().time()
        _, bodies = await self.call()
        self.assertLess(asyncio.get_running_loop().time() - began, 2)
        body = b"".join(m["body"] for m in bodies)
        self.assertIn(b"three", body)
        self.assertIn(b"ReadTimeout: Provider stream idle timeout", body)
        self.assertEqual([state for state, *_ in self.settled], ["failed"])
        await self.assert_released()

    async def test_slow_client_does_not_use_up_the_idle_limit(self):
        await self.start(FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S="0.2")
        self.provider.script = [delta("one"), delta("two"), b"data: [DONE]\n\n"]

        async def slow(message):
            await asyncio.sleep(0.3)

        _, bodies = await self.call(on_body=slow)
        self.assertTrue(b"".join(m["body"] for m in bodies).endswith(b"data: [DONE]\n\n"))
        self.assertEqual([state for state, *_ in self.settled], ["complete"])
        await self.assert_released()

    async def test_added_middleware_sees_every_chunk(self):
        await self.start()
        seen = []

        class Watch:
            def __init__(self, app):
                self.app = app

            async def __call__(self, scope, receive, send):
                async def watched(message):
                    seen.append(message["type"])
                    await send(message)
                await self.app(scope, receive, watched)

        self.app.middleware_stack = None  # The lifespan call built it. Rebuild with the addition.
        self.app.add_middleware(Watch)
        self.provider.script = [delta("one"), delta("two"), b"data: [DONE]\n\n"]
        _, bodies = await self.call()
        self.assertEqual(seen.count("http.response.body"), len(bodies))


class HttpxStreamTest(StreamCases, unittest.IsolatedAsyncioTestCase):
    transport_name = "httpx"


@unittest.skipUnless(importlib.util.find_spec("aiohttp"), "Requires requirements-transport.txt")
class AiohttpStreamTest(StreamCases, unittest.IsolatedAsyncioTestCase):
    transport_name = "aiohttp"


if __name__ == "__main__":
    unittest.main()
