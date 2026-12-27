"""Large requests are encoded during the reservation and sent only after it succeeds."""

import asyncio
import json
import unittest
from unittest.mock import patch

from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.gateway_core.results import PATH_MESSAGES
from forgebench_gateway.providers import anthropic_messages, execution, openai_chat, transport


class EarlyEncodingTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.events = []
        for module in (openai_chat, anthropic_messages):
            encode = module._encode
            self.enterContext(patch.object(module, "_encode", lambda body, encode=encode: self.encode(encode, body)))
        for name in ("send", "open_stream"):
            self.enterContext(patch.object(transport, name, self.send))

    def encode(self, encode, body):
        self.events.append("encode")
        return encode(body)

    async def send(self, url, *, content, **_):
        self.events.append("send")
        self.sent = json.loads(content)
        raise GatewayError(418, "stop")

    def requests(self, text):
        messages = [{"role": "user", "content": text}]
        chat = {"model": "gpt-4o-mini", "messages": messages}
        sender = openai_chat.OpenAIChatSender(standalone_contract="off")
        for stream in (False, True):
            yield chat, lambda admit, stream=stream: execution.chat(
                sender, {**chat, "model": "m"}, openai_chat.FAMILIES["openai"], chat, "k",
                stream=stream, timeout=5, admit=admit,
            )
            body = {"model": "c", "max_tokens": 9, "messages": messages}
            yield body, lambda admit, stream=stream, body=body: execution.messages(
                anthropic_messages.MESSAGES, PATH_MESSAGES, body, stream=stream, model="m", key="k",
                client_headers={}, timeout=5, admit=admit,
            )

    def admit(self, *, wait=True, error=None):
        async def admit(_call):
            self.events.append("reserve")
            if wait:
                await asyncio.sleep(0.01)
            self.events.append("denied" if error else "admitted")
            if error:
                raise error
            return finish

        async def finish(outcome):
            self.events.append(outcome.state)

        return admit

    async def run_all(self, text, expected, raised, **admission):
        for body, run in self.requests(text):
            self.events.clear()
            with self.subTest(body=body.keys()), self.assertRaises(type(raised)):
                await run(self.admit(**admission))
            self.assertEqual(self.events, expected)
            if "send" in expected:
                self.assertEqual(self.sent, body)

    async def test_order(self):
        stop = GatewayError(418, "stop")
        large = "a" * 40_000
        await self.run_all(large, ["reserve", "encode", "admitted", "send", "failed"], stop)
        await self.run_all(large, ["reserve", "admitted", "encode", "send", "failed"], stop, wait=False)
        await self.run_all("a", ["reserve", "admitted", "encode", "send", "failed"], stop)

    async def test_a_refused_reservation_sends_nothing(self):
        denied = GatewayError(429, "budget")
        await self.run_all("a" * 40_000, ["reserve", "encode", "denied"], denied, error=denied)
        await self.run_all("a" * 40_000, ["reserve", "denied"], denied, error=denied, wait=False)
        await asyncio.sleep(0.01)
        self.assertEqual(self.events, ["reserve", "denied"])  # the pending encode was dropped

    async def test_an_encoding_error_still_follows_admission(self):
        def fail(*_):
            self.events.append("encode")
            raise ValueError("bad")

        with patch.object(self, "encode", fail):
            await self.run_all(
                "a" * 40_000, ["reserve", "encode", "admitted", "encode", "failed"], ValueError(),
            )

    async def test_cancelling_the_reservation_sends_nothing(self):
        for _, run in self.requests("a" * 40_000):
            self.events.clear()
            task = asyncio.create_task(run(self.admit()))
            await asyncio.sleep(0.002)
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task
            self.assertEqual(self.events, ["reserve", "encode"])
