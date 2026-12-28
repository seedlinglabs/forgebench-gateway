"""Request bodies share a bound, are refused before they are read, and give all their room back."""

import asyncio
import json
import os
import unittest
from unittest import mock

import httpx

from forgebench_gateway import body_memory
from forgebench_gateway.body_memory import BodyMemory, BodyRefused, Room
from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.gateway_core.errors import ConfigurationError
from forgebench_gateway.standalone import create_app

MIB = 1 << 20
MAX, TOTAL, SHARE = (f"FORGEBENCH_GATEWAY_MAX_{name}" for name in ("BODY_BYTES", "BODY_MEMORY", "CLIENT_BODY_MEMORY"))
REPLY = {
    "id": "c", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini",
    "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
}


def room(memory, client):
    result = Room()
    result.memory, result.client, result.share = memory, client, memory.share
    return result


def status(call, *args):
    try:
        call(*args)
    except BodyRefused as exc:
        return exc.status_code
    return 200


class LimitsTest(unittest.TestCase):
    def test_clients_have_shares_and_small_requests_a_reserve(self):
        memory = BodyMemory(MIB, 16 * MIB, 4 * MIB)
        rooms = [room(memory, name) for name in "abc"]
        self.assertEqual([status(r.hold, 4 * MIB) for r in rooms], [200] * 3)
        self.assertEqual(status(room(memory, "a").hold, 1), 429)
        # 4 MiB are left, 2 of them for small requests only.
        self.assertEqual(status(room(memory, "d").hold, 3 * MIB), 503)
        for name, size in (("d", 2 * MIB), ("e", MIB), ("f", MIB)):
            rooms.append(room(memory, name))
            self.assertEqual(status(rooms[-1].hold, size), 200)
        self.assertEqual(status(room(memory, "g").hold, 1), 503)
        for r in rooms:
            r.release()
            r.release()
        self.assertEqual((memory.used, memory.clients), (0, {}))

    def test_more_for_the_same_request_counts_the_difference(self):
        memory = BodyMemory(MIB, 8 * MIB, 4 * MIB)
        one = room(memory, "a")
        self.assertEqual(status(one.hold, 5 * MIB), 429)
        self.assertEqual((memory.used, memory.clients), (0, {}))
        for size in (MIB, 2 * MIB, MIB):
            self.assertEqual(status(one.hold, size), 200)
        self.assertEqual(memory.used, 2 * MIB)
        self.assertEqual(status(one.hold, 2 * MIB, 50_000), 429)
        self.assertEqual(status(one.hold, 2 * MIB, 40_000), 200)
        self.assertEqual(memory.used, 40_000 * body_memory._VALUE)

    def test_defaults_and_bad_settings(self):
        memory = BodyMemory.configure({})
        self.assertEqual(memory.longest, 64 * MIB)
        self.assertGreaterEqual(memory.total, 2 * memory.share)
        self.assertGreaterEqual(memory.share, memory.longest)
        with mock.patch.dict(os.environ, FORGEBENCH_GATEWAY_WORKERS="4"):
            self.assertEqual(BodyMemory.configure({}).total, max(body_memory._available() // 16, 128 * MIB))
        self.assertEqual(BodyMemory.configure({TOTAL: str(64 * MIB)}).share, 64 * MIB)
        for bad in ({TOTAL: "1000"}, {SHARE: "1000"}, {TOTAL: str(64 * MIB), SHARE: str(65 * MIB)}, {MAX: "-1"}):
            with self.subTest(bad), self.assertRaisesRegex(ConfigurationError, "FORGEBENCH_GATEWAY_MAX_"):
                BodyMemory.configure(bad)


class Keys:
    revoked = frozenset()

    def lookup(self, digest):
        from hashlib import sha256
        for name in "abc":
            if name not in self.revoked and digest == sha256(f"key-{name}".encode()).digest():
                return ClientAccess(name, frozenset({"m"}))


class GatewayTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.answer = asyncio.Event()
        self.sent = []
        self.keys = Keys()

        async def provider(request):
            self.sent.append(request.content)
            await self.answer.wait()
            return httpx.Response(200, json=REPLY)

        self.app = create_app(
            environ={
                "FORGEBENCH_GATEWAY_MODELS": '{"m":"openai/gpt-4o-mini"}', "OPENAI_API_KEY": "provider-key",
                MAX: str(4 * MIB), TOTAL: str(8 * MIB), SHARE: str(4 * MIB),
            },
            client_keys=self.keys, mock_provider=provider,
        )
        lifespan = self.app.router.lifespan_context(self.app)
        await lifespan.__aenter__()
        self.addAsyncCleanup(lifespan.__aexit__, None, None, None)

    async def call(self, client, chunks, *, length=None):
        """Send one ASGI request. Return its status, JSON, headers and how many chunks were read."""
        headers = [(b"authorization", b"Bearer key-" + client.encode()), (b"content-type", b"application/json")]
        headers.append((b"transfer-encoding", b"chunked") if length is None else (b"content-length", b"%d" % length))
        read, out = 0, []
        source = chunks if hasattr(chunks, "__anext__") else self.pieces(chunks)

        async def receive():
            nonlocal read
            async for chunk, more in source:
                read += 1
                return {"type": "http.request", "body": chunk, "more_body": more}
            await asyncio.Event().wait()

        async def send(message):
            out.append(message)

        await self.app({
            "type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1", "method": "POST", "scheme": "http",
            "path": "/v1/chat/completions", "raw_path": b"/v1/chat/completions", "query_string": b"",
            "root_path": "", "headers": headers, "client": ("127.0.0.1", 1), "server": ("127.0.0.1", 2),
        }, receive, send)
        body = json.loads(b"".join(m.get("body", b"") for m in out[1:]))
        return out[0]["status"], body, dict(out[0]["headers"]), read

    @staticmethod
    async def pieces(chunks):
        for i, chunk in enumerate(chunks):
            yield chunk, i + 1 < len(chunks)

    def body(self, size):
        head = b'{"model":"m","messages":[{"role":"user","content":"'
        return head + b"x" * (size - len(head) - 4) + b'"}]}'

    async def test_refused_before_reading_and_free_again_afterwards(self):
        big = self.body(3 * MIB)
        first = [asyncio.create_task(self.call(name, [big], length=len(big))) for name in "ab"]
        while len(self.sent) < 2:
            await asyncio.sleep(.01)
        for name, code, kind in (("a", 429, "rate_limit_exceeded"), ("c", 503, None)):
            with self.subTest(code):
                answer, body, headers, read = await self.call(name, [big], length=len(big))
                self.assertEqual((answer, read, body["error"]["code"]), (code, 0, kind))
                self.assertEqual(headers[b"retry-after"], b"1")
        # A small request still fits.
        self.answer.set()
        small = self.body(1000)
        self.assertEqual((await self.call("c", [small], length=len(small)))[0], 200)
        self.assertEqual([(await task)[0] for task in first], [200, 200])
        self.assertEqual((await self.call("a", [big], length=len(big)))[0], 200)
        self.assertEqual(len(self.sent), 4)

    async def test_long_and_unannounced_bodies(self):
        self.answer.set()
        code, body, headers, read = await self.call("a", [b""], length=5 * MIB)
        self.assertEqual((code, body["error"]["message"], read), (413, "Request body too large", 0))
        self.assertNotIn(b"retry-after", headers)
        piece = b"x" * MIB
        self.assertEqual((await self.call("a", [piece] * 9))[::3], (413, 5))
        whole = self.body(3 * MIB)
        self.assertEqual((await self.call("a", [whole[:MIB], whole[MIB:]]))[0], 200)
        # Three bytes of text for each of these objects, but far more memory.
        tiny = b'{"model":"m","messages":[' + b"{}," * 100_000 + b"{}]}"
        self.assertEqual((await self.call("a", [tiny], length=len(tiny)))[:2][0], 413)
        self.assertEqual(len(self.sent), 1)

    async def test_every_decoder_has_the_same_depth_limit(self):
        self.answer.set()
        for text in (b"x", b"\\ud83d\\ude00", b"[{" * 9000, b"]" * 9000, b"\\\"[" * 700):
            for depth, status in ((253, 200), (254, 200), (511, 200), (512, 400)):  # One more for the body itself.
                body = b'{"model":"m","messages":[{"role":"user","content":"%b"}],"user":%b1%b}' % (
                    text, b"[" * depth, b"]" * depth,
                )
                with self.subTest(text=text[:9], depth=depth):
                    code, reply, _, _ = await self.call("a", [body], length=len(body))
                    self.assertEqual(code, status, reply)
        # Brackets inside text must not hide the real ones.
        for depth, status in ((511, 200), (512, 400)):
            body = b'{"model":"m","messages":[{"role":"user","content":"x"}],"user":%b1%b}' % (
                b'["]\\\\","\\"]",' * depth, b"]" * depth,
            )
            self.assertEqual((await self.call("a", [body], length=len(body)))[0], status)
        lone = self.body(1000).replace(b"xx", b"\\ud83d", 1)
        for raw in (lone, lone[:-1] + b',"user":' + b"[" * 300 + b"1" + b"]" * 300 + b"}"):
            self.assertEqual((await self.call("a", [raw], length=len(raw)))[0], 400)

    async def test_a_slow_upload_ends_and_asks_for_its_key_again(self):
        self.answer.set()
        small = self.body(1000)

        async def slow(pause):
            yield small[:10], True
            await asyncio.sleep(pause)
            yield small[10:], False

        original = body_memory._PATIENCE
        try:
            body_memory._PATIENCE = .1
            code, body, _, _ = await self.call("a", slow(5), length=len(small))
            self.assertEqual((code, body["error"]["message"]), (408, "Request body timed out"))
        finally:
            body_memory._PATIENCE = original
        task = asyncio.create_task(self.call("a", slow(1.1), length=len(small)))
        await asyncio.sleep(.2)
        self.keys.revoked = {"a"}
        self.assertEqual((await task)[0], 401)
        self.assertEqual(self.sent, [])


if __name__ == "__main__":
    unittest.main()
