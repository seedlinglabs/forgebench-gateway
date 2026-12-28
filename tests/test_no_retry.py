"""A provider's 2xx may be billed. If the client can't get it, SDKs must not send it again."""

import io
import json
import unittest
import wave
from unittest import mock

import httpx

from forgebench_gateway.gateway_core.budget import BudgetConflict, MemoryBudget
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.text_pricing import TextRates, scoped_text_budget_admit
from forgebench_gateway.standalone import create_app
from forgebench_gateway.standalone_demo import SETTINGS, reply

MODELS = {
    "chat": "openai/gpt-4o-mini", "claude": "anthropic/claude-sonnet-4-5", "gemini": "gemini/gemini-2.5-flash",
    "embed": "openai/text-embedding-3-small", "voyage": "voyage/voyage-3", "jina": "jina_ai/jina-embeddings-v3",
    "google": "gemini/gemini-embedding-001", "cohere": "cohere/embed-v4.0",
    "rerank": "cohere/rerank-v3.5", "voyage-rerank": "voyage/rerank-2", "moderate": "openai/omni-moderation-latest",
    "mistral-moderate": "mistral/mistral-moderation-latest", "image": "openai/gpt-image-1",
    "speech": "openai/tts-1", "whisper": "openai/whisper-1", "deepgram": "deepgram/nova-3",
    "voxtral": "mistral/voxtral-mini-latest", "ocr": "mistral/mistral-ocr-latest",
}
KEYS = ("OPENAI", "ANTHROPIC", "GEMINI", "VOYAGE", "JINA_AI", "COHERE", "MISTRAL", "DEEPGRAM")
HI = [{"role": "user", "content": "Hi"}]


def sound():
    out = io.BytesIO()
    with wave.open(out, "wb") as file:
        file.setparams((1, 2, 8000, 0, "NONE", ""))
        file.writeframes(bytes(16000))
    return out.getvalue()


def calls():
    embed = ("embed", "voyage", "jina", "google", "cohere")
    yield from (("/v1/embeddings", {"model": name, "input": "Hi"}) for name in embed)
    yield from (("/v1/chat/completions", {"model": name, "messages": HI}) for name in ("chat", "claude", "gemini"))
    yield "/v1/messages", {"model": "claude", "messages": HI, "max_tokens": 9}
    yield "/v1/responses", {"model": "chat", "input": "Hi", "store": False}
    yield from (("/v1/rerank", {"model": m, "query": "a", "documents": ["b"]}) for m in ("rerank", "voyage-rerank"))
    yield from (("/v1/moderations", {"model": name, "input": "Hi"}) for name in ("moderate", "mistral-moderate"))
    yield "/v1/images/generations", {"model": "image", "prompt": "a"}
    yield "/v1/audio/speech", {"model": "speech", "input": "Hi", "voice": "alloy"}
    yield from (("/v1/audio/transcriptions", {"model": name}) for name in ("whisper", "deepgram", "voxtral"))
    yield "/v1/audio/translations", {"model": "whisper"}
    yield "/v1/ocr", {"model": "ocr", "document": {"type": "document_url", "document_url": "https://example.com/a.pdf"}}


class NoRetryTest(unittest.IsolatedAsyncioTestCase):
    async def start(self, provider, **options):
        environ = {"FORGEBENCH_GATEWAY_MODELS": json.dumps(MODELS)}
        environ.update({f"{name}_API_KEY": f"{name.lower()}-provider-key" for name in KEYS})
        environ["OPENAI_API_KEY"] = SETTINGS["OPENAI_API_KEY"]
        if "client_keys" not in options:
            environ["FORGEBENCH_GATEWAY_TOKEN"] = "client"
        app = create_app(environ=environ, mock_provider=provider, **options)
        await self.enterAsyncContext(app.router.lifespan_context(app))
        return await self.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url="http://gateway",
            headers={"Authorization": "Bearer client"},
        ))

    async def post(self, client, path, body):
        if "/audio/tr" in path:
            return await client.post(path, data=body, files={"file": ("a.wav", sound(), "audio/wav")})
        return await client.post(path, json=body)

    async def test_an_unusable_success_is_not_retried_but_a_reported_error_can_be(self):
        answer = None
        client = await self.start(lambda request: answer)
        for path, body in calls():
            for content in (b"not json", b"{}", b"[]", b'{"object":"x"}'):
                if path == "/v1/messages" and content != b"not json" or content == b"{}" and body["model"] == "claude":
                    continue  # Native Messages replies pass through.
                answer = httpx.Response(200, content=content, headers={"content-type": "application/json"})
                response = await self.post(client, path, body)
                if response.status_code == 200:
                    continue
                with self.subTest(path=path, model=body["model"], content=content):
                    self.assertEqual(response.status_code, 502, response.text)
                    self.assertEqual(response.headers.get_list("x-should-retry"), ["false"])
            if path in ("/v1/messages", "/v1/responses"):
                continue
            with self.subTest(path=path, model=body["model"], content="reported"):
                answer = httpx.Response(200, json={"error": {"message": "overloaded", "type": "server_error"}})
                response = await self.post(client, path, body)
                self.assertGreaterEqual(response.status_code, 400)
                self.assertNotIn("x-should-retry", response.headers)
                answer = httpx.Response(503, json={"error": {"message": "overloaded"}})
                response = await self.post(client, path, body)
                self.assertEqual(response.status_code, 503)
                self.assertNotIn("x-should-retry", response.headers)

    async def test_failures_of_the_gateway_after_the_answer(self):
        keys = MemoryClientKeys()
        keys.register("client", ClientAccess("a", frozenset({"chat"})))
        store = MemoryBudget(10**6)
        admit = scoped_text_budget_admit(
            {"a": store}, {("openai", "gpt-4o-mini"): TextRates(1, 1)}, lambda _: str(id(object())),
        )
        client = await self.start(reply, client_keys=keys, client_admit=admit)
        body = {"model": "chat", "messages": HI, "max_tokens": 9}
        for error, status in ((BudgetConflict(), 500), (KeyError("a"), 500), (ZeroDivisionError(), 500)):
            with self.subTest(error), mock.patch.object(MemoryBudget, "settle", side_effect=error):
                response = await client.post("/v1/chat/completions", json=body)
                self.assertEqual((response.status_code, response.headers.get("x-should-retry")), (status, "false"))
        with mock.patch.object(MemoryBudget, "reserve", side_effect=ZeroDivisionError()):
            response = await client.post("/v1/chat/completions", json=body)
            self.assertEqual((response.status_code, response.headers.get("x-should-retry")), (500, None))


if __name__ == "__main__":
    unittest.main()
