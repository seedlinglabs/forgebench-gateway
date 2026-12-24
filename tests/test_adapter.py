"""Check a translated Chat request at both HTTP boundaries and in the ledger."""

import json
import unittest
from uuid import uuid4

import httpx

from forgebench_gateway.gateway_core.budget import MemoryBudget
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.text_pricing import (
    TextRates,
    scoped_text_budget_admit,
)
from forgebench_gateway.standalone import create_app

CHAT = "/v1/chat/completions"
MODEL = "command-r-plus-08-2024"
PROMPT = {
    "model": "writer",
    "messages": [{"role": "user", "content": "Hello"}],
    "top_p": 0.8,
}
END = {
    "finish_reason": "COMPLETE",
    "usage": {"tokens": {"input_tokens": 3, "output_tokens": 2}},
}


class CohereChatTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.budget = MemoryBudget(10_000)
        self.requests = []
        keys = MemoryClientKeys()
        keys.register("example-client", ClientAccess("editor", frozenset({"writer"})))
        app = create_app(
            environ={
                "FORGEBENCH_GATEWAY_MODELS": json.dumps({"writer": f"cohere/{MODEL}"}),
                "COHERE_API_KEY": "example-provider",
            },
            client_keys=keys,
            client_admit=scoped_text_budget_admit(
                {"editor": self.budget},
                {("cohere", MODEL): TextRates(2, 5)},
                lambda _: uuid4().hex,
            ),
            mock_provider=self.provider,
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.api = await self.enterAsyncContext(
            httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app),
                base_url="http://gateway",
                headers={"Authorization": "Bearer example-client"},
            )
        )

    def provider(self, request):
        self.requests.append(request)
        message = {"role": "assistant", "content": [{"type": "text", "text": "Hi"}]}
        if not json.loads(request.content)["stream"]:
            return httpx.Response(200, json={"id": "one", "message": message, **END})

        events = [
            {"type": "message-start", "id": "one"},
            {
                "type": "content-delta",
                "delta": {"message": {"content": {"text": "Hi"}}},
            },
            {"type": "message-end", "delta": END},
        ]
        body = "".join(f"data: {json.dumps(event)}\n\n" for event in events)
        return httpx.Response(
            200, text=body, headers={"Content-Type": "text/event-stream"}
        )

    async def test_translate_and_charge(self):
        response = await self.api.post(CHAT, json=PROMPT)
        self.assertEqual(response.status_code, 200, response.text)
        (request,) = self.requests
        self.assertEqual(str(request.url), "https://api.cohere.com/v2/chat")
        self.assertEqual(request.headers["authorization"], "Bearer example-provider")
        self.assertEqual(
            json.loads(request.content),
            {
                "model": MODEL,
                "messages": PROMPT["messages"],
                "p": 0.8,
                "stream": False,
            },
        )
        self.assertEqual(response.json()["model"], "writer")
        self.assertEqual(response.json()["choices"][0]["message"]["content"], "Hi")
        balance = await self.budget.snapshot()
        self.assertEqual((balance.committed, balance.held), (3 * 2 + 2 * 5, 0))

    async def test_stream_reports_usage_but_keeps_unverified_spend_pending(self):
        response = await self.api.post(
            CHAT,
            json={
                **PROMPT,
                "stream": True,
                "stream_options": {"include_usage": True},
            },
        )
        self.assertEqual(response.status_code, 200, response.text)
        frames = [
            line[6:] for line in response.text.splitlines() if line.startswith("data: ")
        ]
        self.assertEqual(frames[-1], "[DONE]")
        self.assertEqual(json.loads(frames[-2])["usage"]["total_tokens"], 5)
        balance = await self.budget.snapshot()
        self.assertEqual(balance.committed, 0)
        self.assertGreater(balance.held, 0)

    async def test_unsupported_choice_count_stops_before_dispatch(self):
        response = await self.api.post(CHAT, json={**PROMPT, "n": 2})
        self.assertEqual(response.status_code, 400)
        self.assertEqual(self.requests, [])
        self.assertEqual((await self.budget.snapshot()).held, 0)
