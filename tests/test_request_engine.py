"""The one-pass request engine must be invisible, apart from its speed.

Every random request goes to two apps that differ only in the engine setting.
"""

import asyncio
import copy
import importlib.util
import json
import logging
import os
import random
import unittest
from dataclasses import replace
from hashlib import sha256
from time import time
from unittest.mock import patch

import httpx

from forgebench_gateway.gateway_core.chat_cache import ChatCache
from forgebench_gateway.gateway_core.client_keys import ClientAccess, LeasedClientKeys
from forgebench_gateway.gateway_core.errors import LimitExceeded
from forgebench_gateway.gateway_core.idempotency import LocalIdempotencyStore
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.tokens import _EMOJI_RANGES, _LATIN_RANGES, _SCRIPT_RANGES
from forgebench_gateway.providers import execution
from forgebench_gateway.providers.native import Target
from forgebench_gateway.providers.prepared_request import PreparedRequest, RequestEngine
from forgebench_gateway.providers.request_json import request_decoder, strict_json
from forgebench_gateway.standalone import ConfigurationError, create_app

CHAT, MESSAGES = "/v1/chat/completions", "/v1/messages"
CHAT_MODEL, CLAUDE = "gpt-4o-mini", "claude-sonnet-4-5-20250929"
KEY = "client-key-1"
SETTINGS = {
    "FORGEBENCH_GATEWAY_MODELS": json.dumps({
        "chat": f"openai/{CHAT_MODEL}", "smart": "openai/gpt-5", "claude": f"anthropic/{CLAUDE}",
        "private": f"openai/{CHAT_MODEL}",
    }),
    "OPENAI_API_KEY": "synthetic-openai", "ANTHROPIC_API_KEY": "synthetic-anthropic",
}
PYTHON, NATIVE = ({"FORGEBENCH_GATEWAY_REQUEST_ENGINE": name} for name in ("python", "native"))
has_extension = importlib.util.find_spec("forgebench_gateway_accel") is not None
if has_extension:
    import forgebench_gateway_accel

    has_extension = hasattr(forgebench_gateway_accel, "prepare_v1")
needs_extension = unittest.skipUnless(has_extension, "the optional gateway_accel package")

PIECES = [
    "hello world ", "x", "\n", "\t", '"', "\\", "/", "\x00", "\x1f", "\x7f", "\u00e9", "\u0250", "\u6f22\u5b57",
    "\ud55c\uad6d\uc5b4", "\u041f\u0440\u0438", "\u0645\u0631", "\u0928\u092e", "\u0e44\u0e17", "\U0001f600",
    "\u2600\ufe0f", "\u200d", "\uffff", "\U0010ffff", "\U00020000", "\u2028", "cache_control", "a" * 63, "b" * 64,
    "\\\\\\\"", "def f(a):\n    return {\"k\": 'v'}\n",
]


class Bodies:
    """Random requests: mostly ordinary, some with unusual options, some damaged."""

    def __init__(self, seed):
        self.rng = random.Random(seed)

    def odds(self, chance):
        return self.rng.random() < chance

    def text(self):
        count = self.rng.choice((0, 1, 2, 8, 40))
        return "".join(self.rng.choices(self.rng.sample(PIECES, self.rng.randint(1, 5)), k=count))

    def value(self, depth=2):
        if depth and self.odds(0.4):
            if self.odds(0.5):
                return [self.value(depth - 1) for _ in range(self.rng.randrange(4))]
            keys = self.rng.sample(("a", "type", "content", "pattern", "cache_control", "enum", "\u00e9"), 3)
            return {key: self.value(depth - 1) for key in keys}
        return self.rng.choice((None, True, 0, -1, 2**53, 10**17, 0.5, 1e-7, 1e16, 3.25, self.text()))

    def some(self, body, **options):
        for name, (chance, value) in options.items():
            if self.odds(chance):
                body[name] = value() if callable(value) else value
        items = list(body.items())
        if self.odds(0.3):
            self.rng.shuffle(items)
        return dict(items)

    def schema(self):
        return self.some(
            {"type": "object", "properties": {"path": {"type": "string", "description": self.text()}}},
            pattern=(0.05, lambda: self.rng.choice(("^a+$", "("))), anyOf=(0.02, [{"type": "string"}]),
            minimum=(0.2, 0.5), default=(0.1, self.value),
        )

    def parts(self):
        return [self.some({"type": "text", "text": self.text()}, extra=(0.02, 1)) for _ in range(self.rng.randrange(4))]

    def chat(self):
        messages = []
        for _ in range(self.rng.randint(1, 5)):
            role = self.rng.choice(("system", "user", "user", "assistant", "tool"))
            message = {"role": role, "content": self.parts() if role == "user" and self.odds(0.3) else self.text()}
            if role == "tool":
                message["tool_call_id"] = "c1"
            if role == "assistant" and self.odds(0.6):
                message["tool_calls"] = [
                    {"id": f"c{i}", "type": "function", "function": {"name": "a", "arguments": self.text()}}
                    for i in range(self.rng.randint(1, 2))
                ]
                if self.odds(0.5):
                    message["content"] = None
            messages.append(self.some(message, name=(0.05, self.text), refusal=(0.03, None), weird=(0.01, 1)))
        return self.some(
            {"model": self.rng.choice(("chat",) * 12 + ("smart", "private", "missing", 5)), "messages": messages},
            tools=(0.4, lambda: [
                {"type": "function", "function": {"name": "a", "description": self.text(), "parameters": self.schema()}}
                for _ in range(self.rng.randrange(3))
            ]),
            stream=(0.6, lambda: self.odds(0.6)),
            stream_options=(0.25, lambda: self.rng.choice(
                ({}, {"include_usage": True}, {"include_usage": False}, {"include_obfuscation": False}, {"x": 1})
            )),
            tool_choice=(0.1, "auto"), response_format=(0.1, {"type": "json_object"}),
            max_tokens=(0.4, lambda: self.rng.choice((1, 256, 4096, 0, -1, 1.0, True, 10**20))),
            max_completion_tokens=(0.1, 999), n=(0.1, lambda: self.rng.choice((1, 3))),
            temperature=(0.3, lambda: self.rng.choice((0, 0.7, 1e-9, None))), top_p=(0.05, self.value),
            user=(0.1, self.text), source=(0.02, "agent"), timeout=(0.01, 5), team_id=(0.01, "t"),
            metadata=(0.01, {"a": 1}), reasoning_effort=(0.02, "low"),
        )

    def blocks(self, role):
        if self.odds(0.4):
            return self.parts()
        if role == "user":
            return [self.some(
                {"type": "tool_result", "tool_use_id": "c1"},
                content=(0.9, lambda: self.parts() if self.odds(0.4) else self.text()), is_error=(0.1, False),
                cache_control=(0.1, {"type": "ephemeral"}),
            )]
        return [self.rng.choice((
            {"type": "tool_use", "id": "c1", "name": "a", "input": {"path": self.text()}},
            {"type": "thinking", "thinking": self.text(), "signature": "s"},
            {"type": "image", "source": {"type": "url", "url": "https://example.com"}},
        ))]

    def messages(self):
        turns = []
        for _ in range(self.rng.randint(1, 5)):
            role = self.rng.choice(("user", "assistant"))
            content = self.text() if self.odds(0.4) else [b for _ in range(self.rng.randrange(3)) for b in self.blocks(role)]
            turns.append(self.some({"role": role, "content": content}, output_config=(0.02, {})))
        return self.some(
            {"model": self.rng.choice(("claude",) * 12 + ("chat", "missing")), "max_tokens": 256, "messages": turns},
            system=(0.5, lambda: self.parts() if self.odds(0.5) else self.text()),
            tools=(0.4, lambda: [self.some(
                {"name": "a", "description": self.text(), "input_schema": self.schema()},
                type=(0.2, lambda: self.rng.choice(("custom", "advisor_20260301"))),
                cache_control=(0.1, {"type": "ephemeral"}),
            )]),
            stream=(0.6, lambda: self.odds(0.6)), thinking=(0.1, {"type": "enabled", "budget_tokens": 1024}),
            temperature=(0.2, 0.5), context_management=(0.03, {"edits": [{"type": "x"}]}), metadata=(0.1, {"user_id": "u"}),
        )

    def encode(self, body):
        raw = json.dumps(
            body, ensure_ascii=self.odds(0.3), separators=self.rng.choice(((",", ":"), (", ", ": "))),
            indent=2 if self.odds(0.1) else None,
        ).encode()
        if self.odds(0.8):
            return raw
        at = self.rng.randrange(len(raw))
        return self.rng.choice((
            raw[:at], raw[:at] + raw[at + 1:], raw[:at] + self.rng.choice((b'"', b"\\", b"\\ud83d", b"\xff", b"0")) + raw[at:],
            raw.replace(b'"role":', b'"role":"user","role":', 1), raw.replace(b'"model":', b'"model":"claude","model":', 1),
        ))

    def request(self):
        path = self.rng.choice((CHAT, MESSAGES))
        body = self.chat() if path == CHAT else self.messages()
        if self.odds(0.02):
            path = MESSAGES if path == CHAT else CHAT
        headers = {"authorization": f"Bearer {'wrong' if self.odds(0.02) else KEY}"}
        for name, value, chance in (
            ("anthropic-beta", "b,a", 0.1), ("anthropic-version", "2024-01-01", 0.1), ("idempotency-key", "k", 0.05),
            ("x-litellm-num-retries", "0", 0.05), ("x-litellm-timeout", "5", 0.05),
        ):
            if self.odds(chance):
                headers[name] = value
        return path, self.encode(body), headers


def sse(*events):
    return b"".join(b"data: " + json.dumps(e).encode() + b"\n\n" for e in events)


def answer(request, plan):
    """A provider whose reply depends only on the request and the plan."""
    if plan == "signature" and b'"thinking"' in request.content:
        return httpx.Response(400, json={"error": {"message": "Invalid signature in thinking block"}})
    if plan == "refused":
        return httpx.Response(400, json={"error": {"message": "no", "type": "invalid_request_error"}})
    if plan == "limited":
        return httpx.Response(429, headers={"retry-after": "7"}, json={"error": {"message": "slow down"}})
    if plan == "broken":
        return httpx.Response(200, content=b"{")
    if plan == "unreachable":
        raise httpx.ConnectError("refused")
    usage = {"prompt_tokens": 11, "completion_tokens": 3, "total_tokens": 14}
    call = [{"index": 0, "id": "c", "type": "function", "function": {"name": "a", "arguments": "{}"}}] if plan == "call" else None
    body = json.loads(request.content)
    if request.url.path == CHAT:
        reply = {"id": "r", "object": "chat.completion", "created": 1, "model": body["model"]}
        delta = {"role": "assistant", "content": None if call else "Hi", **({"tool_calls": call} if call else {})}
        if not body.get("stream"):
            return httpx.Response(200, json={
                **reply, "choices": [{"index": 0, "message": delta, "finish_reason": "stop"}], "usage": usage,
            })
        chunk = {**reply, "object": "chat.completion.chunk"}
        content = sse(
            {**chunk, "choices": [{"index": 0, "delta": delta}]},
            {**chunk, "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
            {**chunk, "choices": [], "usage": usage},
        ) + b"data: [DONE]\n\n"
        if plan == "cut":
            content = content[:-60]
        return httpx.Response(200, headers={"content-type": "text/event-stream"}, content=content)
    tokens = {"input_tokens": 11, "output_tokens": 3}
    message = {"id": "m", "type": "message", "role": "assistant", "model": body["model"], "content": []}
    if not body.get("stream"):
        return httpx.Response(200, json={**message, "stop_reason": "end_turn", "usage": tokens})
    events = [
        {"type": "message_start", "message": {**message, "usage": {"input_tokens": 11, "output_tokens": 1}}},
        {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 3}},
        {"type": "message_stop"},
    ]
    return httpx.Response(200, headers={"content-type": "text/event-stream"}, content=sse(*events[:2 if plan == "cut" else 3]))


class Registry:
    async def lookup(self, digest):
        if digest == sha256(KEY.encode()).digest():
            return ClientAccess("team", frozenset({"chat", "smart", "claude"}), frozenset({CHAT, MESSAGES}))
        return None


class App:
    """One gateway and everything that can be observed about a request to it."""

    def __init__(self, environ=None, **options):
        self.log = []
        self.plan = "ok"
        self.deny = False
        self.prepared = []
        options.setdefault("client_keys", Registry())
        options.setdefault("client_admit", self.admit)
        self.app = create_app(environ={**SETTINGS, **(environ or {})}, mock_provider=self.provider, **options)

    async def admit(self, client, call):
        self.log.append(("hold", client, repr(call)))
        await asyncio.sleep(0)
        if self.deny:
            raise LimitExceeded("Budget exceeded")

        async def finish(outcome):
            self.log.append(("settle", outcome))

        return finish

    def provider(self, request):
        body = strict_json(request.content)
        # Object order matters for Chat only in what the client wrote.
        canonical = {k: json.dumps(v, sort_keys=k == "stream_options") for k, v in body.items()}
        headers = {k: v for k, v in request.headers.items() if k != "content-length"}
        self.log.append(("sent", str(request.url), canonical, headers))
        self.assert_length(request)
        return answer(request, self.plan)

    @staticmethod
    def assert_length(request):
        assert int(request.headers["content-length"]) == len(request.content)

    async def ask(self, path, raw, headers, plan="ok", deny=False):
        self.log.clear()
        self.plan, self.deny = plan, deny
        transport = httpx.ASGITransport(app=self.app, raise_app_exceptions=False)
        async with httpx.AsyncClient(transport=transport, base_url="http://gateway") as client:
            response = await client.post(path, content=raw, headers={"content-type": "application/json", **headers})
        sent = {k: v for k, v in response.headers.items() if k not in ("x-request-id", "request-id")}
        assert len(response.headers["x-request-id"]) == 32
        return response.status_code, sent, response.content, list(self.log)


@needs_extension
class RequestEngineTest(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.accepted = []
        prepare = RequestEngine.prepare

        def recorded(engine, path, raw):
            result = prepare(engine, path, raw)
            if result is not None:
                self.accepted.append(result)
            return result

        self.enterContext(patch.object(RequestEngine, "prepare", recorded))
        logging.disable(logging.WARNING)
        self.addCleanup(logging.disable, logging.NOTSET)

    async def apps(self, **options):
        pair = []
        for environ in (PYTHON, NATIVE):
            app = App({**options.pop("environ", {}), **environ}, **options)
            await self.enterAsyncContext(app.app.router.lifespan_context(app.app))
            pair.append(app)
        return pair

    async def compare(self, apps, *request, **options):
        ordinary, native = [await app.ask(*request, **options) for app in apps]
        self.assertEqual(native, ordinary, request)
        return ordinary

    async def test_random_requests(self):
        apps = await self.apps()
        bodies = Bodies(int(os.environ.get("ENGINE_TEST_SEED", 1)))
        rounds = int(os.environ.get("ENGINE_TEST_ROUNDS", 600))
        plans = ("ok",) * 6 + ("call", "refused", "limited", "broken", "cut", "unreachable")
        statuses = set()
        for _ in range(rounds):
            plan, deny = bodies.rng.choice(plans), bodies.odds(0.05)
            result = await self.compare(apps, *bodies.request(), plan=plan, deny=deny)
            statuses.add(result[0])
        self.assertGreater(len(self.accepted), rounds // 4)
        self.assertLessEqual({200, 400, 401, 404, 429, 502}, statuses)
        # Nothing on this path needed the parsed body.
        self.assertFalse(any(request.parsed for request in self.accepted))

    async def test_other_admission_settings(self):
        for options in ({"client_admit": None}, {"client_concurrency": {"team": 1}}, {"client_concurrency": {}}):
            with self.subTest(options=options):
                self.accepted.clear()
                apps = await self.apps(**options)
                bodies = Bodies(2)
                for _ in range(100):
                    await self.compare(apps, *bodies.request())
                self.assertTrue(self.accepted)

    async def test_large_requests(self):
        apps = await self.apps()
        code = "def f(a):\n    return {\"k\": 'v'}  # \u2014 \u6f22\u5b57\n"
        for path, model in ((CHAT, "chat"), (MESSAGES, "claude")):
            body = {"model": model, "max_tokens": 9, "stream": True, "messages": [
                {"role": role, "content": code * 4000} for role in ("user", "assistant", "user")
            ]}
            for ascii_only in (False, True):
                raw = json.dumps(body, ensure_ascii=ascii_only).encode()
                status, *_ = await self.compare(apps, path, raw, {"authorization": f"Bearer {KEY}"})
                self.assertEqual(status, 200)
        self.assertEqual(len(self.accepted), 4)

    async def test_response_cost_header(self):
        apps = await self.apps(_response_cost_units_per_usd=100)
        for path, model in ((CHAT, "chat"), (MESSAGES, "claude")):
            for stream in (False, True):
                body = {"model": model, "stream": stream, "max_tokens": 9, "messages": [{"role": "user", "content": "a"}]}
                await self.compare(apps, path, json.dumps(body).encode(), {"authorization": f"Bearer {KEY}"})
        self.assertEqual(len(self.accepted), 4)

    async def test_a_retry_without_thinking_starts_from_the_encoded_body(self):
        apps = await self.apps()
        raw = json.dumps({"model": "claude", "max_tokens": 9, "thinking": {"type": "enabled", "budget_tokens": 1024}, "messages": [
            {"role": "user", "content": "a"},
            {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "b", "signature": "c"}, {"type": "text", "text": "d"},
            ]},
            {"role": "user", "content": "e"},
        ]}).encode()
        status, *_, log = await self.compare(apps, MESSAGES, raw, {"authorization": f"Bearer {KEY}"}, plan="signature")
        self.assertEqual((status, [event[0] for event in log]), (200, ["hold", "sent", "sent", "settle"]))
        self.assertEqual(len(self.accepted), 1)

    async def test_features_that_need_the_body_keep_the_ordinary_path(self):
        body = json.dumps({"model": "chat", "messages": [{"role": "user", "content": "a"}]}).encode()
        for options in (
            {"tool_allowlists": {"chat": []}},
            {"messages_via_chat": ["chat"]},
            {"chat_cache": ChatCache(ttl_seconds=9)},
            {"idempotency_store": LocalIdempotencyStore()},
            {"client_admit": None, "client_limits": {"team": MinuteLimiter(rpm=9)}},
        ):
            with self.subTest(options=options.keys()):
                (app,) = (await self.apps(**options))[1:]
                status, *_ = await app.ask(CHAT, body, {"authorization": f"Bearer {KEY}"})
                self.assertEqual(status, 200)
                self.assertEqual(self.accepted, [])

    async def test_a_grant_changed_during_the_upload(self):
        for path, model, damaged in ((CHAT, "chat", False), (MESSAGES, "claude", False), (CHAT, "chat", True)):
            raw = json.dumps({"model": model, "max_tokens": 9, "messages": [{"role": "user", "content": "a"}]}).encode()
            raw = raw[:-1] if damaged else raw
            results = []
            for environ in (PYTHON, NATIVE):
                keys = LeasedClientKeys(max_age_seconds=60)
                digest = sha256(KEY.encode()).digest()

                def publish(revision, models):
                    access = ClientAccess("team", frozenset(models), frozenset({CHAT, MESSAGES}))
                    keys.publish({digest: access}, revision=revision, issued_at=int(time()))

                async def upload():
                    yield raw[:9]
                    publish(2, {"other"})
                    yield raw[9:]

                publish(1, {model})
                app = App(environ, client_keys=keys)
                async with app.app.router.lifespan_context(app.app):
                    results.append(await app.ask(path, upload(), {"authorization": f"Bearer {KEY}"}))
            self.assertEqual(*results)
            self.assertEqual((results[0][0], results[0][3]), (400 if damaged else 403, []))
        self.assertEqual(len(self.accepted), 2)


@needs_extension
class PreparedRequestTest(unittest.TestCase):
    def engine(self):
        return RequestEngine({
            "chat": Target("openai", CHAT_MODEL, "k"), "claude": Target("anthropic", CLAUDE, "k"),
        }, request_decoder(require_encodable=True))

    def test_every_field_can_still_be_read(self):
        body = {
            "model": "chat", "stream": True, "stream_options": {"include_usage": True, "include_obfuscation": False},
            "messages": [{"role": "user", "content": "a"}], "tools": [], "temperature": 0.5,
        }
        engine = self.engine()
        for name in body:
            request = engine.prepare(CHAT, json.dumps(body).encode())
            self.assertIsInstance(request, PreparedRequest)
            self.assertEqual(request[name], body[name])
            self.assertEqual(request.parsed, name not in ("model", "stream"))
        self.assertEqual({**request}, body)
        self.assertEqual(copy.copy(dict(request)), body)
        del body["stream"], body["stream_options"]
        request = engine.prepare(CHAT, json.dumps(body).encode())
        self.assertNotIn("stream", request)
        self.assertIsNone(request.get("stream_options"))
        self.assertFalse(request.parsed)
        self.assertNotIn("functions", request)

    def test_every_script_is_priced_alike(self):
        engine = self.engine()
        edges = {0x7f, 0x80, 0x7ff, 0x800, 0xffff, 0x10000, 0x10ffff}
        for ranges in (_LATIN_RANGES, _EMOJI_RANGES, *(ranges for ranges, _ in _SCRIPT_RANGES)):
            for low, high in ranges:
                edges |= {low - 1, low, high, high + 1}
        rng = random.Random(1)
        texts = [chr(c) * n for c in sorted(edges) for n in (1, 7, 500)]
        texts += ["".join(chr(c) for c in rng.choices(sorted(edges), k=300)) for _ in range(300)]
        for text in texts:
            body = {"messages": [{"role": "user", "content": text}, {"role": "assistant", "tool_calls": [
                {"id": text, "type": "function", "function": {"name": "a", "arguments": text}},
            ]}]}
            raw = json.dumps({"model": "chat", **body}).encode()
            call = execution.Call.from_request(CHAT, "chat", "openai", False, {"model": CHAT_MODEL, **body})
            made = engine.prepare(CHAT, raw).call
            self.assertGreaterEqual(made.input_ceiling, len(raw))  # Without a server, only the engine knows the length.
            self.assertEqual(replace(made, input_ceiling=call.input_ceiling), call)

    def test_hostile_input_is_declined_quickly(self):
        engine = self.engine()
        start = b'{"model":"chat",'
        for raw in (
            b"", b" ", b"[" * 10**6, start + b'"tools":' + b"[" * 10**6, start + b'"stop":[' + b"{}," * 10**6,
            b'{"a":' * 10**5, b'{"model":"' + b"a" * 10**6, start + b'"messages":[]}', b" " * (17 << 20),
            start + b'"temperature":{' + b",".join(b'"%d":1' % i for i in range(10**5)) + b"}}",
        ):
            self.assertIsNone(engine.prepare(CHAT, raw))
        with self.assertRaises(TypeError):
            engine._prepare(False, b"", bytearray(b"{}"))


class EngineSettingTest(unittest.TestCase):
    def test_setting(self):
        with self.assertRaises(ConfigurationError):
            App({"FORGEBENCH_GATEWAY_REQUEST_ENGINE": "fast"})
        with patch.dict("sys.modules", forgebench_gateway_accel=None):
            App({"FORGEBENCH_GATEWAY_REQUEST_ENGINE": "python"})
            with self.assertRaisesRegex(RuntimeError, "gateway_accel"):
                App(NATIVE)


if __name__ == "__main__":
    unittest.main()
