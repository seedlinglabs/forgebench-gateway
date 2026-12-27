"""The short path to a handler must answer exactly as the general router does."""

import asyncio
import gc
import json
import unittest
import weakref
from unittest.mock import patch

import httpx
from starlette.responses import PlainTextResponse

from forgebench_gateway.standalone import create_app
from forgebench_gateway.standalone_http import DirectRoutes

CHAT = "/v1/chat/completions"
BODY = {"model": "chat", "messages": [{"role": "user", "content": "Hi"}]}
REPLY = {
    "id": "x", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini",
    "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "Hello"}}],
    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
}
EVENTS = b'data: {"id":"x","choices":[{"index":0,"delta":{"content":"Hi"}}]}\n\ndata: [DONE]\n\n'


class DirectRoutesTest(unittest.IsolatedAsyncioTestCase):
    def app(self, provider):
        return create_app(
            environ={
                "FORGEBENCH_GATEWAY_MODELS": json.dumps({"chat": "openai/gpt-4o-mini"}),
                "OPENAI_API_KEY": "example-provider", "FORGEBENCH_GATEWAY_TOKEN": "example-client-token",
            },
            mock_provider=provider,
        )

    async def ask(self, app, calls):
        results = []
        async with (
            app.router.lifespan_context(app),
            httpx.AsyncClient(
                transport=httpx.ASGITransport(app=app, raise_app_exceptions=False), base_url="http://gateway",
            ) as api,
        ):
            for method, path, options in calls:
                options = {"headers": {"Authorization": "Bearer example-client-token"}, "json": BODY, **options}
                response = await api.request(method, path, **options)
                headers = {k: v for k, v in response.headers.items() if k not in ("x-request-id", "request-id")}
                self.assertRegex(response.headers["x-request-id"], "^[0-9a-f]{32}$")
                results.append((response.status_code, headers, response.content))
        return results

    async def test_same_answers(self):
        def provider(request):
            if json.loads(request.content).get("stream"):
                return httpx.Response(200, content=EVENTS, headers={"content-type": "text/event-stream"})
            if b"fail" in request.content:
                return httpx.Response(429, json={"error": {"message": "slow", "type": "x"}}, headers={"retry-after": "3"})
            return httpx.Response(200, json=REPLY)

        calls = [
            ("POST", CHAT, {}),
            ("POST", CHAT, {"json": {**BODY, "stream": True}}),
            ("POST", CHAT, {"json": {**BODY, "user": "fail"}}),
            ("POST", CHAT, {"headers": {}}),
            ("POST", CHAT, {"json": {**BODY, "model": "other"}}),
            ("POST", CHAT, {"json": {**BODY, "api_base": "x"}}),
            ("POST", CHAT, {"content": b"{", "json": None}),
            ("POST", "/v1/messages", {"headers": {}}),
            ("POST", CHAT + "/", {}),
            ("GET", CHAT, {"json": None}),
            ("POST", "/v1/nothing", {}),
        ]
        direct = await self.ask(self.app(provider), calls)
        with patch.object(DirectRoutes, "__call__", lambda self, *args: self.app(*args)):
            self.assertEqual(direct, await self.ask(self.app(provider), calls))
        self.assertEqual([r[0] for r in direct], [200, 200, 429, 401, 404, 400, 400, 401, 307, 405, 404])

    async def test_requests_leave_no_cycles(self):
        """Collector pauses reach every request on the worker, so finished requests must free themselves."""
        class Server:
            """Like uvicorn, own both the scope and the send that is passed to the app."""

            def __init__(self, body):
                self.body, self.sent = json.dumps(body).encode(), []
                self.scope = {
                    "type": "http", "asgi": {"version": "3.0"}, "http_version": "1.1", "method": "POST",
                    "scheme": "http", "path": CHAT, "raw_path": CHAT.encode(), "query_string": b"", "root_path": "",
                    "headers": [(b"authorization", b"Bearer example-client-token")],
                }

            async def receive(self):
                if self.body is None:
                    await asyncio.Event().wait()  # The client stays connected.
                body, self.body = self.body, None
                return {"type": "http.request", "body": body, "more_body": False}

            async def send(self, message):
                self.sent.append(message)

        def provider(request):
            if json.loads(request.content).get("stream"):
                return httpx.Response(200, content=EVENTS, headers={"content-type": "text/event-stream"})
            return httpx.Response(200, json=REPLY)

        app = self.app(provider)
        async with app.router.lifespan_context(app):
            for stream in (False, True):
                with self.subTest(stream=stream):
                    server = Server({**BODY, "stream": stream})
                    gc.disable()
                    try:
                        await app(server.scope, server.receive, server.send)
                        self.assertEqual(server.sent[0]["status"], 200)
                        alive = weakref.ref(server)
                        del server
                        for _ in range(3):
                            await asyncio.sleep(0)  # Let the cancelled disconnect listener finish.
                        self.assertIsNone(alive())
                    finally:
                        gc.enable()

    async def test_embedder_hooks_still_apply(self):
        class Broken(Exception):
            pass

        def provider(request):
            raise Broken

        app = self.app(provider)

        @app.exception_handler(Broken)
        async def handle(request, exc):
            return PlainTextResponse(f"{type(exc).__name__} {request.scope['route'].path}", 418)

        async def replacement(request):
            return PlainTextResponse("replaced")

        app.router.add_route("/v1/embeddings", replacement, methods=["POST"])
        app.router.routes.insert(0, app.router.routes.pop())
        results = await self.ask(app, [("POST", CHAT, {}), ("POST", "/v1/embeddings", {})])
        self.assertEqual([(r[0], r[2]) for r in results], [(418, f"Broken {CHAT}".encode()), (200, b"replaced")])


if __name__ == "__main__":
    unittest.main()
