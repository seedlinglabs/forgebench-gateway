"""What a client learns from a provider's error: its advice on retries, its format and its request ID."""

import json
import unittest

import httpx

from forgebench_gateway.standalone import create_app

KEYS = {"openai": "sk-openai-provider-key-1234", "anthropic": "sk-anthropic-provider-key-1234"}
MODELS = {
    "chat": "openai/gpt-4o-mini", "claude": "anthropic/claude-sonnet-4-5", "embed": "openai/text-embedding-3-small",
    "translated": "openai/gpt-4o-mini", "gemini": "gemini/gemini-2.5-flash",
    "pool": {
        "model": "openai/gpt-4o-mini", "strategy": "round_robin", "retry_on_429": True,
        "deployments": [{"key_env": f"FORGEBENCH_DEPLOYMENT_KEY_{n}"} for n in "AB"],
    },
}
HI = [{"role": "user", "content": "Hi"}]
CALLS = (
    ("/v1/chat/completions", {"model": "chat", "messages": HI}),
    ("/v1/chat/completions", {"model": "chat", "messages": HI, "stream": True}),
    ("/v1/chat/completions", {"model": "claude", "messages": HI}),
    ("/v1/messages", {"model": "claude", "messages": HI, "max_tokens": 9}),
    ("/v1/messages", {"model": "claude", "messages": HI, "max_tokens": 9, "stream": True}),
    ("/v1/messages", {"model": "translated", "messages": HI, "max_tokens": 9}),
    ("/v1/responses", {"model": "chat", "input": "Hi", "store": False}),
    ("/v1/embeddings", {"model": "embed", "input": "Hi"}),
    ("/v1beta/models/gemini:generateContent", {"contents": [{"role": "user", "parts": [{"text": "Hi"}]}]}),
)
ERROR = {"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}, "request_id": "req_body"}
UPSTREAM = "x-upstream-request-id"
LOG = "forgebench_gateway.standalone"


class ProviderErrorTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.answers, self.sent = [], []

        def provider(request):
            self.sent.append(json.loads(request.content))
            return self.answers.pop(0)

        app = create_app(
            environ={
                "FORGEBENCH_GATEWAY_MODELS": json.dumps(MODELS), "OPENAI_API_KEY": KEYS["openai"],
                "ANTHROPIC_API_KEY": KEYS["anthropic"], "GEMINI_API_KEY": "gemini-provider-key",
                "FORGEBENCH_GATEWAY_TOKEN": "client", "FORGEBENCH_DEPLOYMENT_KEY_A": "deployment-key-a-1234",
                "FORGEBENCH_DEPLOYMENT_KEY_B": "deployment-key-b-1234",
            },
            mock_provider=provider, messages_via_chat=["translated"],
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.client = await self.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url="http://gateway",
        ))

    async def post(self, path, body, *answers):
        self.answers, self.sent = list(answers), []
        name = "x-goog-api-key" if path.startswith("/v1beta") else "x-api-key"
        return await self.client.post(path, json=body, headers={name: "client"})

    async def test_only_the_advice_not_to_retry_reaches_the_client(self):
        for path, body in CALLS:
            for status in (500, 429, 409, 400):
                for advice, expected in (
                    ("false", ["false"]), ("true", []), ("False", []), ("false, false", []), (None, []),
                ):
                    with self.subTest(path=path, body=body, status=status, advice=advice):
                        headers = {} if advice is None else {"x-should-retry": advice}
                        response = await self.post(path, body, httpx.Response(status, json=ERROR, headers=headers))
                        self.assertEqual(response.status_code, status)
                        self.assertEqual(response.headers.get_list("x-should-retry"), expected)

    async def test_the_gateway_follows_the_advice_itself(self):
        limited = {"error": {"message": "slow down", "type": "rate_limit_error"}}
        thinking = {"error": {"type": "invalid_request_error", "message": "Invalid `signature` in `thinking` block"}}
        history = [*HI, {"role": "assistant", "content": [
            {"type": "thinking", "thinking": "a", "signature": "b"}, {"type": "text", "text": "c"},
        ]}, *HI]
        for path, body, status, error in (
            ("/v1/chat/completions", {"model": "pool", "messages": HI}, 429, limited),
            ("/v1/messages", {"model": "claude", "messages": history, "max_tokens": 9}, 400, thinking),
        ):
            for headers, sends in (({}, 2), ({"x-should-retry": "true"}, 2), ({"x-should-retry": "false"}, 1)):
                with self.subTest(path=path, headers=headers):
                    answers = [httpx.Response(status, json=error, headers=headers) for _ in range(2)]
                    response = await self.post(path, body, *answers)
                    self.assertEqual((response.status_code, len(self.sent)), (status, sends))
                    self.assertEqual(response.headers.get("x-should-retry"), "false" if sends == 1 else None)

    async def test_advice_belongs_to_the_last_answer(self):
        first = httpx.Response(429, json={"error": {"message": "slow down"}}, headers={"x-request-id": "first"})
        last = httpx.Response(503, json=ERROR, headers={"x-request-id": "last", "x-should-retry": "false"})
        with self.assertLogs(LOG, "WARNING"):
            response = await self.post("/v1/chat/completions", {"model": "pool", "messages": HI}, first, last)
        self.assertEqual((response.status_code, response.headers[UPSTREAM]), (503, "last"))
        self.assertEqual(response.headers["x-should-retry"], "false")

    async def test_messages_errors_keep_their_envelope(self):
        for stream in (False, True):
            body = {"model": "claude", "messages": HI, "max_tokens": 9, "stream": stream}
            response = await self.post("/v1/messages", body, httpx.Response(529, json=ERROR))
            self.assertEqual(response.json(), {"type": "error", "error": ERROR["error"]})
            response = await self.post("/v1/messages", body, httpx.Response(502, text="<html>"))
            self.assertEqual(response.json(), {"type": "error", "error": {"type": "api_error", "message": "<html>"}})
        response = await self.post("/v1/chat/completions", CALLS[0][1], httpx.Response(500, json=ERROR))
        self.assertEqual(response.json(), {"error": ERROR["error"]})

    async def test_both_request_ids_reach_the_client_and_the_log(self):
        for path, body in CALLS:
            with self.subTest(path=path, body=body):
                name = "request-id" if body.get("model") == "claude" else "x-request-id"
                answer = httpx.Response(500, json=ERROR, headers={name: "req_01.a:B-c"})
                with self.assertLogs(LOG, "WARNING") as logs:
                    response = await self.post(path, body, answer)
                self.assertEqual(response.headers.get_list(UPSTREAM), ["req_01.a:B-c"])
                ours = response.headers["x-request-id"]
                self.assertRegex(ours, "^[0-9a-f]{32}$")
                self.assertIn(ours, logs.output[0])
                self.assertIn("req_01.a:B-c", logs.output[0])

    async def test_an_unusable_success_has_the_id_too(self):
        answer = httpx.Response(200, text="not json", headers={"x-request-id": "req_1"})
        with self.assertLogs(LOG, "WARNING"):
            response = await self.post(*CALLS[0], answer)
        self.assertEqual((response.status_code, response.headers[UPSTREAM]), (502, "req_1"))

    async def test_an_unsafe_id_is_left_out(self):
        for value in ("a" * 129, "a b", "a\tb", "<a>", "", KEYS["openai"], "x-" + KEYS["openai"], "sk-abcdefgh12345678"):
            for status in (500, 200):
                with self.subTest(value=value, status=status), self.assertNoLogs(LOG, "WARNING"):
                    answer = httpx.Response(status, text="no", headers={"x-request-id": value})
                    self.assertNotIn(UPSTREAM, (await self.post(*CALLS[0], answer)).headers)
        with self.assertNoLogs(LOG, "WARNING"):
            response = await self.client.post("/v1/chat/completions", json=CALLS[0][1])
        self.assertEqual(response.status_code, 401)
        self.assertNotIn(UPSTREAM, response.headers)


if __name__ == "__main__":
    unittest.main()
