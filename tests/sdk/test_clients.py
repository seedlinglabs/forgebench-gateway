"""Run the same SDK calls against local and externally managed client keys."""

import json
import time
import unittest
from unittest.mock import patch

import anthropic
import httpx
import openai

from forgebench_gateway.gateway_core.client_keys import (
    ClientAccess,
    LeasedClientKeys,
    MemoryClientKeys,
    registration_digest,
)
from forgebench_gateway.standalone import create_app
from forgebench_gateway.standalone_demo import SETTINGS, reply

TOKEN = SETTINGS["FORGEBENCH_GATEWAY_TOKEN"]
MODELS = {"chat": "openai/gpt-4o-mini", "writer": "anthropic/claude-sonnet-4-5"}
GRANT = ClientAccess(
    "reader",
    frozenset(MODELS),
    frozenset(
        {
            "/v1/models",
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/messages",
        }
    ),
)
MESSAGES = [{"role": "user", "content": "Hello"}]


def responses_reply():
    return httpx.Response(
        200,
        json={
            "id": "resp_test",
            "object": "response",
            "created_at": 1,
            "model": "gpt-4o-mini",
            "status": "completed",
            "store": False,
            "parallel_tool_calls": False,
            "tools": [],
            "tool_choice": "auto",
            "output": [
                {
                    "type": "message",
                    "id": "msg_test",
                    "role": "assistant",
                    "status": "completed",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Hello",
                            "annotations": [],
                            "logprobs": [],
                        }
                    ],
                }
            ],
            "usage": {
                "input_tokens": 2,
                "output_tokens": 1,
                "total_tokens": 3,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens_details": {"reasoning_tokens": 0},
            },
        },
    )


def messages_reply():
    return httpx.Response(
        200,
        json={
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "model": "claude-sonnet-4-5",
            "stop_reason": "tool_use",
            "stop_sequence": None,
            "usage": {"input_tokens": 7, "output_tokens": 3},
            "content": [
                {
                    "type": "tool_use",
                    "id": "tool_test",
                    "name": "lookup",
                    "input": {"term": "hello"},
                }
            ],
        },
    )


class ClientTest(unittest.IsolatedAsyncioTestCase):
    async def test_local_keys(self):
        keys = MemoryClientKeys()
        keys.register(TOKEN, GRANT)
        await self.check_clients(keys)

    async def test_external_keys(self):
        keys = LeasedClientKeys(max_age_seconds=60)
        keys.publish(
            {registration_digest(TOKEN): GRANT}, revision=1, issued_at=int(time.time())
        )
        await self.check_clients(keys)

    async def check_clients(self, keys):
        self.enterContext(patch.dict("os.environ", {}, clear=True))
        self.sent = []
        app = create_app(
            client_keys=keys,
            mock_provider=self.provider,
            environ={
                "FORGEBENCH_GATEWAY_MODELS": json.dumps(MODELS),
                "OPENAI_API_KEY": SETTINGS["OPENAI_API_KEY"],
                "ANTHROPIC_API_KEY": "offline-messages-provider",
            },
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))

        def http():
            return httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app), trust_env=False
            )

        client = await self.enterAsyncContext(
            openai.AsyncOpenAI(
                api_key=TOKEN,
                base_url="http://gateway/v1",
                max_retries=0,
                http_client=http(),
            )
        )
        writer = await self.enterAsyncContext(
            anthropic.AsyncAnthropic(
                api_key=TOKEN,
                base_url="http://gateway",
                max_retries=0,
                http_client=http(),
            )
        )
        for sdk in (client, writer):
            self.assertEqual(
                {m.id for m in (await sdk.models.list()).data}, set(MODELS)
            )

        chat = await client.chat.completions.create(model="chat", messages=MESSAGES)
        self.assertEqual(chat.model, "chat")
        stream = await client.chat.completions.create(
            model="chat", messages=MESSAGES, stream=True
        )
        parts = [c.delta.content or "" async for chunk in stream for c in chunk.choices]
        self.assertEqual("".join(parts), chat.choices[0].message.content)

        response = await client.responses.create(
            model="chat", input="Hello", store=False
        )
        self.assertEqual((response.model, response.output_text), ("chat", "Hello"))
        message = await writer.messages.create(
            model="writer",
            messages=MESSAGES,
            max_tokens=64,
            tools=[
                {
                    "name": "lookup",
                    "input_schema": {
                        "type": "object",
                        "properties": {"term": {"type": "string"}},
                    },
                }
            ],
        )
        self.assertEqual((message.model, message.stop_reason), ("writer", "tool_use"))
        self.assertEqual(message.content[0].input, {"term": "hello"})
        with self.assertRaises(openai.PermissionDeniedError):
            await client.embeddings.create(model="chat", input="Hello")
        self.assertEqual(
            self.sent,
            [
                "/v1/chat/completions",
                "/v1/chat/completions",
                "/v1/responses",
                "/v1/messages",
            ],
        )

    def provider(self, request):
        self.sent.append(request.url.path)
        self.assertNotIn(TOKEN, " ".join(request.headers.values()))
        body = json.loads(request.content)
        if request.url.path == "/v1/messages":
            self.assertEqual(request.headers["x-api-key"], "offline-messages-provider")
            self.assertEqual(body["model"], "claude-sonnet-4-5")
            self.assertEqual(body["tools"][0]["name"], "lookup")
            return messages_reply()
        self.assertEqual(
            request.headers["authorization"], "Bearer " + SETTINGS["OPENAI_API_KEY"]
        )
        self.assertEqual(body["model"], "gpt-4o-mini")
        return (
            responses_reply() if request.url.path == "/v1/responses" else reply(request)
        )
