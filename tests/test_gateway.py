"""Exercise the gateway at both HTTP boundaries without opening a socket."""

import json
import unittest

import httpx

from forgebench_gateway.standalone import create_app
from forgebench_gateway.standalone_demo import SETTINGS, reply


class GatewayTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.sent = []
        models = json.loads(SETTINGS["FORGEBENCH_GATEWAY_MODELS"])
        models["search"] = "openai/gpt-5-search-api"
        app = create_app(
            environ={**SETTINGS, "FORGEBENCH_GATEWAY_MODELS": json.dumps(models)},
            mock_provider=self.provider,
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.client = await self.enterAsyncContext(
            httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app),
                base_url="http://gateway",
            )
        )
        self.chat = {
            "model": "chat",
            "messages": [{"role": "user", "content": "Hello"}],
        }

    def provider(self, request):
        self.sent.append(request)
        response = reply(request)
        response.headers["set-cookie"] = "session=private; Path=/"
        return response

    async def test_missing_token_stops_before_dispatch(self):
        response = await self.client.post("/v1/chat/completions", json=self.chat)
        self.assertEqual(response.status_code, 401)
        self.assertEqual(self.sent, [])

    async def test_provider_cookies_stay_out_of_subsequent_requests(self):
        headers = {"Authorization": "Bearer " + SETTINGS["FORGEBENCH_GATEWAY_TOKEN"]}
        for _ in range(2):
            response = await self.client.post(
                "/v1/chat/completions", headers=headers, json=self.chat
            )
            self.assertEqual(response.status_code, 200)
            self.assertNotIn("set-cookie", response.headers)
        self.assertEqual(len(self.sent), 2)
        self.assertNotIn("cookie", self.sent[1].headers)

    async def test_search_replays_plain_text_from_a_proxy(self):
        assistant = {"role": "assistant", "content": "Hello"}
        user = self.chat["messages"][0]
        for fields in ({}, {"refusal": None}, {"refusal": "Declined"}):
            with self.subTest(fields=fields):
                self.sent.clear()
                history = [user, {**assistant, "provider_specific_fields": fields}, user]
                response = await self.client.post(
                    "/v1/chat/completions",
                    headers={"Authorization": "Bearer " + SETTINGS["FORGEBENCH_GATEWAY_TOKEN"]},
                    json={"model": "search", "messages": history},
                )
                if fields.get("refusal"):
                    self.assertEqual(response.status_code, 400)
                    self.assertEqual(self.sent, [])
                else:
                    self.assertEqual(response.status_code, 200)
                    (request,) = self.sent
                    self.assertEqual(json.loads(request.content)["messages"], [user, assistant, user])

    async def test_stream_resolves_alias_and_uses_provider_credentials(self):
        response = await self.client.post(
            "/v1/chat/completions",
            headers={"Authorization": "Bearer " + SETTINGS["FORGEBENCH_GATEWAY_TOKEN"]},
            json={**self.chat, "stream": True},
        )
        self.assertEqual(response.status_code, 200)
        (request,) = self.sent
        self.assertEqual(
            request.headers["authorization"], "Bearer " + SETTINGS["OPENAI_API_KEY"]
        )
        body = json.loads(request.content)
        self.assertEqual(body["model"], "gpt-4o-mini")
        self.assertTrue(body["stream_options"]["include_usage"])

        events = [
            line[6:] for line in response.iter_lines() if line.startswith("data: ")
        ]
        self.assertEqual(events.pop(), "[DONE]")
        text = "".join(
            choice["delta"].get("content", "")
            for event in events
            for choice in json.loads(event)["choices"]
        )
        self.assertEqual(text, "Echo from gpt-4o-mini: Hello")
