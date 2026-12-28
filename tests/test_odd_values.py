"""Values that no client or provider should send get a clean refusal, never a crash."""

import json
import unittest

import httpx

from forgebench_gateway.gateway_core.budget import MemoryBudget
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.text_pricing import TextRates, scoped_text_budget_admit
from forgebench_gateway.standalone import create_app

MODELS = {"chat": "openai/gpt-4o-mini", "claude": "anthropic/claude-sonnet-4-5"}
ODD = ([], {}, 1, True, 1.5)


def event(value):
    return b"data: " + (value if type(value) is bytes else json.dumps(value, separators=(",", ":")).encode()) + b"\n\n"


class OddValuesTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.sent = 0
        self.store = MemoryBudget(10**9)
        keys = MemoryClientKeys()
        keys.register("k", ClientAccess("a", frozenset(MODELS)))

        async def reads():
            for read in self.reads:
                yield read

        def provider(request):
            self.sent += 1
            kind = "text/event-stream" if len(self.reads) > 1 else "application/json"
            return httpx.Response(200, content=reads(), headers={"content-type": kind})

        app = create_app(
            environ={"FORGEBENCH_GATEWAY_MODELS": json.dumps(MODELS), "OPENAI_API_KEY": "o", "ANTHROPIC_API_KEY": "a"},
            client_keys=keys, mock_provider=provider,
            client_admit=scoped_text_budget_admit(
                {"a": self.store}, {tuple(m.split("/")): TextRates(2, 8) for m in MODELS.values()},
                lambda _: str(len(self.store._entries)),
            ),
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.client = await self.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url="http://gateway",
            headers={"x-api-key": "k"},
        ))

    async def post(self, path, body, *reads):
        self.reads = reads or [b"{}"]
        return await self.client.post(path, json=body)

    def last(self):
        return list(self.store._entries.values())[-1][1]

    async def test_requests(self):
        for path, model, field in (
            ("/v1/chat/completions", "chat", "role"), ("/v1/chat/completions", "claude", "role"),
            ("/v1/messages", "claude", "role"),
        ):
            for value in ODD:
                body = {"model": model, "max_tokens": 1}
                for message in ({field: value}, {field: value, "content": "x"},
                                {"role": "user", "content": [{"type": value}]},
                                {"role": "user", "content": [{"type": "text", "text": "a"}, {"type": value, "text": "b"}]}):
                    with self.subTest(path=path, model=model, message=message):
                        response = await self.post(path, {**body, "messages": [message]})
                        # What the gateway can't size, it refuses with 400 or 503. Some it passes on.
                        self.assertNotEqual(response.status_code, 500)
        for message in ({"role": {}}, {"role": "user", "content": [{"type": {}}]}):
            sent = self.sent
            body = {"model": "chat", "max_tokens": 1, "messages": [message]}
            response = await self.post("/v1/chat/completions", body)
            self.assertEqual((response.status_code, self.sent), (400, sent), response.text)

    async def test_responses_with_a_number_beyond_a_double(self):
        body = {"model": "chat", "input": "a", "max_output_tokens": 16, "store": False}
        response = await self.post(
            "/v1/responses", {**body, "stream": True},
            event(b'{"type":"response.completed","response":{"created_at":1e309}}'), b"",
        )
        self.assertEqual((response.status_code, response.headers["x-should-retry"]), (502, "false"))
        reply = (b'{"object":"response","status":"completed","usage":{"input_tokens":1,"output_tokens":1,'
                 b'"total_tokens":2,"output_tokens_details":{"reasoning_tokens":1e309}}}')
        response = await self.post("/v1/responses", body, reply)
        self.assertEqual((response.status_code, response.headers["x-should-retry"]), (502, "false"))

    async def test_choices_that_are_not_a_list(self):
        usage = event({"model": "m", "choices": [], "usage": {
            "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2,
        }})
        body = {"model": "chat", "max_tokens": 1, "stream": True, "messages": [{"role": "user", "content": "x"}]}
        for value in (1, True, 1.5, {"a": 1}, "x"):
            with self.subTest(value):
                events = [event({"model": "m"}), event({"model": "m", "choices": value})]
                for reads in ([*events, usage], [b"".join(events), b""], [*events, b""]):
                    response = await self.post("/v1/chat/completions", body, *reads)
                    self.assertNotEqual(response.status_code, 500)


if __name__ == "__main__":
    unittest.main()
