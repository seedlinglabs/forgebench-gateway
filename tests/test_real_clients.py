"""Requests as real applications send them, reduced to synthetic text, with and without a budget."""

import base64
import copy
import json
import unittest
from uuid import uuid4

import httpx

from forgebench_gateway.gateway_core.budget import MemoryBudget
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.text_pricing import NOT_ONLY_TOKENS, TextRates, scoped_text_budget_admit
from forgebench_gateway.standalone import create_app

RESPONSES, CHAT, MESSAGES = "/v1/responses", "/v1/chat/completions", "/v1/messages"
MODELS = {"sol": "openai/gpt-6.2-sol", "mini": "openai/gpt-5.4-mini"}
SEARCH = {"type": "web_search", "external_web_access": True}


def function(name):
    return {
        "type": "function", "name": name, "description": "Run it.", "strict": False,
        "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}},
    }


def message(role, text, id_):
    kind = "output_text" if role == "assistant" else "input_text"
    return {"type": "message", "role": role, "id": id_, "content": [{"type": kind, "text": text}]}


NAMESPACE = {"type": "namespace", "name": "clock", "description": "Time.", "tools": [function("sleep")]}
EXEC = {
    "type": "custom", "name": "exec", "description": "Runs a script.",
    "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"},
}
# Codex CLI 0.180.0, second request of a turn.
CODEX = {
    "model": "sol", "stream": False, "store": False, "tool_choice": "auto", "parallel_tool_calls": False,
    "reasoning": {"effort": "low", "context": "all_turns"}, "include": ["reasoning.encrypted_content"],
    "prompt_cache_key": "0-0", "text": {"verbosity": "low"},
    "client_metadata": {"x-codex-installation-id": "installation-7", "x-codex-turn-metadata": '{"thread_id":"thread-7"}'},
    "input": [
        {"type": "additional_tools", "role": "developer", "id": "at_01a2-90",
         "tools": [{"type": "namespace", "name": "functions", "description": "Local.", "tools": [EXEC, function("wait")]},
                   NAMESPACE]},
        message("developer", "Be brief.", "msg_01a2-91"),
        message("user", "Read notes.txt.", "msg_01a2-92"),
        {"type": "reasoning", "id": "rs_1", "summary": [], "content": None, "encrypted_content": "gAAAAsecret"},
        {**message("assistant", "I look.", "msg_1"), "status": "completed"},
        {"type": "custom_tool_call", "id": "ctc_1", "call_id": "call_1", "namespace": "functions", "name": "exec",
         "input": "cat notes.txt"},
        {"type": "custom_tool_call_output", "id": "ctco_01a2-93", "call_id": "call_1",
         "output": [{"type": "input_text", "text": "The ferry leaves at 7."}]},
        {"type": "function_call", "id": "fc_1", "call_id": "call_2", "namespace": "clock", "name": "sleep",
         "arguments": "{}", "status": "completed"},
        {"type": "function_call_output", "id": "fco_01a2-94", "call_id": "call_2", "output": "done"},
    ],
}


class RealClientsTest(unittest.IsolatedAsyncioTestCase):
    async def start(self, *, price=None, tools=None, models=MODELS, limits=None, search_limits=None):
        self.reply = None
        self.sent, self.budget = [], MemoryBudget(10**9)
        keys = MemoryClientKeys()
        keys.register("client", ClientAccess("a", frozenset(models)))
        options = {}
        if price is not None:
            options["client_admit"] = scoped_text_budget_admit(
                {"a": self.budget}, {tuple(name.split("/", 1)): price for name in models.values()}, lambda _: uuid4().hex,
            )
        app = create_app(
            environ={
                "FORGEBENCH_GATEWAY_MODELS": json.dumps(models), "OPENAI_API_KEY": "provider-key",
                "ANTHROPIC_API_KEY": "provider-key", "GEMINI_API_KEY": "provider-key", "COHERE_API_KEY": "provider-key",
                "OPENROUTER_API_KEY": "provider-key",
                "MISTRAL_API_KEY": "provider-key",
            },
            client_keys=keys, mock_provider=self.provider, tool_allowlists=tools, client_limits=limits, _web_search_limits=search_limits, **options,
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.api = await self.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://gateway",
            headers={"Authorization": "Bearer client", "originator": "codex_exec"},
        ))

    def provider(self, request):
        self.sent.append(request)
        if self.reply is not None:
            status, body, headers = (*self.reply, None)[:3]
            if isinstance(body, str):
                return httpx.Response(status, text=body, headers=headers)
            return httpx.Response(status, json=body, headers=headers)
        if request.url.path == MESSAGES:
            return httpx.Response(200, json={
                "id": "m", "type": "message", "role": "assistant", "model": "m", "stop_reason": "end_turn",
                "content": [], "usage": {"input_tokens": 4, "output_tokens": 3}})
        return httpx.Response(200, json={
            "id": "resp_1", "object": "response", "status": "completed", "model": "m", "error": None, "output": [],
            "usage": {"input_tokens": 30, "output_tokens": 5, "total_tokens": 35,
                      "input_tokens_details": {"cached_tokens": 0}, "output_tokens_details": {"reasoning_tokens": 0}},
        })

    async def refused(self, body, status=400, path=RESPONSES):
        self.sent.clear()
        reply = await self.api.post(path, json=body)
        self.assertEqual((reply.status_code, self.sent), (status, []), reply.text)
        self.assertEqual((await self.budget.snapshot()).held, 0)
        return reply.text

    async def test_codex_turns_reach_openai(self):
        expected = copy.deepcopy(CODEX)
        del expected["client_metadata"]
        for item in expected["input"]:
            if item["type"] != "reasoning":
                del item["id"]
            else:
                del item["content"]
        expected["model"] = "gpt-6.2-sol"
        full = TextRates(2, 5, reserve_max_output=True, max_output_tokens=1000)
        for price in (None, TextRates(2, 5), full):
            with self.subTest(price=price):
                await self.start(price=price)
                reply = await self.api.post(RESPONSES, json=CODEX)
                self.assertEqual(reply.status_code, 200, reply.text)
                (request,) = self.sent
                self.assertEqual(json.loads(request.content), expected)
                self.assertNotIn("installation-7", str(request.headers) + request.content.decode())
                balance = await self.budget.snapshot()
                self.assertEqual((balance.committed, balance.held), (0 if price is None else 85, 0))

    async def test_every_declared_tool_and_call_counts(self):
        from forgebench_gateway.providers import execution, native
        from forgebench_gateway.providers.native import Target

        def size(body):
            target = Target("openai", "gpt-6.2-sol", "key", 30)
            ready = native._replayable(target, RESPONSES, body)
            return execution.Call.from_request(
                RESPONSES, "sol", "openai", False, native._prepare_responses(target, RESPONSES, ready, {})[1],
            )

        text = "word " * 2000
        plain = {"model": "sol", "input": [message("user", "Hi", "msg_1")]}
        small = size(plain)
        for change in (
            {"tools": [{**NAMESPACE, "description": text}]},
            {"input": [*plain["input"], {"type": "additional_tools", "role": "developer", "tools": [{**EXEC, "description": text}]}]},
            {"input": [*plain["input"], {"type": "custom_tool_call_output", "call_id": "c", "output": text}]},
        ):
            large = size({**plain, **change})
            self.assertGreater(large.estimated_prompt_tokens, small.estimated_prompt_tokens + 2000)
            self.assertGreater(large.prompt_bound.text, small.prompt_bound.text + len(text))
        call = {"type": "custom_tool_call", "call_id": "c", "name": "exec", "input": text}
        history = size({**plain, "input": [*plain["input"], call]})
        self.assertEqual(history.estimated_prompt_tokens, small.estimated_prompt_tokens)  # As for function calls.
        self.assertGreater(execution.full_input_tokens(history, {
            **plain, "input": [{"type": "function_call", "call_id": "c", "name": "exec", "arguments": text}],
        }), small.estimated_prompt_tokens + 2000)

    async def test_a_reply_without_a_limit_needs_the_models_maximum(self):
        body = {"model": "sol", "input": "Hi"}
        await self.start(price=TextRates(2, 5, reserve_max_output=True))
        self.assertIn("max_output_tokens", await self.refused(body))
        await self.start(price=TextRates(0, 10**9, reserve_max_output=True, max_output_tokens=2))
        self.assertIn("insufficient_quota", await self.refused(body, 429))
        for wrong in (0, -1, True, "9", 2**53):
            with self.assertRaises(ValueError):
                TextRates(1, 1, max_output_tokens=wrong)

    async def test_search_needs_a_price(self):
        body = {"model": "mini", "input": "Hi", "tools": [function("shell"), SEARCH]}
        hidden = {"model": "mini", "input": [
            {"type": "additional_tools", "role": "developer", "tools": [SEARCH]}, {"role": "user", "content": "Hi"},
        ]}
        await self.start()
        for request in (body, hidden):
            self.assertEqual((await self.api.post(RESPONSES, json=request)).status_code, 200)
        self.assertEqual(json.loads(self.sent[0].content)["tools"], body["tools"])
        await self.start(price=TextRates(2, 5))
        for request in (body, hidden, {**body, "max_tool_calls": 3}):
            self.assertIn('web_search = \\"disabled\\"', await self.refused(request))
        # An earlier search is history. It was charged when it ran.
        past = {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "ferry"}}
        reply = await self.api.post(RESPONSES, json={"model": "mini", "input": [past, {"role": "user", "content": "Hi"}]})
        self.assertEqual(reply.status_code, 200, reply.text)

    async def test_priced_searches_are_bounded_held_and_counted(self):
        found = {"id": "r", "object": "response", "status": "completed", "model": "m", "error": None,
                 "usage": {"input_tokens": 5000, "output_tokens": 5, "total_tokens": 5005}}
        call = {"type": "web_search_call", "id": "ws_1", "status": "completed"}
        listed = [{**call, "action": {"type": "search"}}, {**call, "action": {"type": "open_page"}}, call]
        claude = {"id": "m", "type": "message", "role": "assistant", "model": "m", "stop_reason": "end_turn",
                  "content": [{"type": "server_tool_use", "id": "s", "name": "web_search", "input": {}}]}
        spent = {"input_tokens": 5000, "output_tokens": 5}
        openai = {"model": "mini", "input": "Hi", "max_output_tokens": 9, "tools": [SEARCH]}
        messages = {"model": "claude", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}],
                    "tools": [{"type": "web_search_20250305", "name": "web_search"}]}
        models = {**MODELS, "claude": "anthropic/claude-sonnet-5-6", "block": "openai/gpt-4.1-mini"}
        limits = {tuple(name.split("/", 1)): 10 for name in models.values()}
        for name, path, body, answer, searches in (
            ("reported", RESPONSES, openai, {**found, "output": listed, "tool_usage": {"image_gen": {}, "web_search": {"num_requests": 4}}}, 4),
            ("listed", RESPONSES, openai, {**found, "output": listed}, 2), ("none", RESPONSES, openai, {**found, "output": []}, 0),
            ("broken", RESPONSES, openai, {**found, "output": [], "tool_usage": {"web_search": {"num_requests": "4"}}}, None),
            ("fixed block", RESPONSES, {**openai, "model": "block"}, {**found, "output": listed}, 2),
            ("claude", MESSAGES, messages, {**claude, "usage": {**spent, "server_tool_use": {"web_search_requests": 3}}}, 3),
            ("claude, silent", MESSAGES, messages, {**claude, "usage": spent}, None),
            ("claude, none", MESSAGES, messages, {**claude, "content": [], "usage": spent}, 0),
        ):
            for stream in (False, True):
                with self.subTest(name=name, stream=stream):
                    price = TextRates(1, 1, reserve_max_output=True, web_search_per_call=1000)
                    await self.start(price=price, models=models, search_limits=limits)
                    self.reply = 200, answer
                    if stream:
                        events = [{"type": "response.completed", "response": answer}] if path == RESPONSES else [
                            {"type": "message_start", "message": {**answer, "content": [], "usage": spent}},
                            *({"type": "content_block_start", "index": 0, "content_block": block} for block in answer.get("content", ())),
                            {"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": answer["usage"]}, {"type": "message_stop"}]
                        self.reply = 200, "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events), {"content-type": "text/event-stream"}
                    reply = await self.api.post(path, json={**body, "stream": stream})
                    self.assertEqual(reply.status_code, 200, reply.text)
                    sent = json.loads(self.sent[0].content)
                    self.assertEqual(sent["max_tool_calls"] if path == RESPONSES else sent["tools"][0]["max_uses"], 10)
                    balance = await self.budget.snapshot()
                    block = 8000 if name == "fixed block" else 0
                    if searches is None:
                        self.assertEqual(balance.committed, 0)
                        self.assertGreater(balance.held, 10 * 1000 + 128_000)
                    else:
                        self.assertEqual((balance.committed, balance.held), (5005 + searches * (1000 + block), 0))
        # The client's own limit is what is held, and it stays as it is.
        await self.start(price=price, models=models, search_limits=limits)
        self.reply = 500, {"error": {"message": "failed"}}
        await self.api.post(RESPONSES, json={**openai, "max_tool_calls": 300})
        self.assertEqual(json.loads(self.sent[0].content)["max_tool_calls"], 300)
        self.assertGreater((await self.budget.snapshot()).held, 300 * 1000 + 128_000)

    async def test_a_fixed_block_per_search_is_held_and_charged_once(self):
        price = TextRates(2, 8, reserve_max_output=True, web_search_per_call=1000)
        call = {"type": "web_search_call", "id": "ws", "status": "completed", "action": {"type": "search"}}
        for model in ("gpt-4o-mini", "gpt-4.1-mini", "gpt-4o-mini-2024-07-18"):
            for searches in (1, 4, 10):
                block = 8000 * searches
                # Without the block, with it, and with found text besides it.
                for reported, billed in (
                    (10, 10 + block), (block - 1, 2 * block - 1), (block, block), (block + 10, block + 10),
                    (block + 100_000, block + 100_000),
                ):
                    with self.subTest(model=model, searches=searches, reported=reported):
                        await self.start(price=price, models={"mini": f"openai/{model}"})
                        self.reply = 200, {
                            "id": "r", "object": "response", "status": "completed", "model": "m", "error": None,
                            "output": [call] * searches,
                            "usage": {"input_tokens": reported, "output_tokens": 1, "total_tokens": reported + 1},
                        }
                        reply = await self.api.post(RESPONSES, json={
                            "model": "mini", "input": "Hi", "max_output_tokens": 16, "tools": [SEARCH],
                            "max_tool_calls": searches,
                        })
                        self.assertEqual(reply.status_code, 200, reply.text)
                        ((held, charged),) = self.budget._entries.values()
                        self.assertEqual(charged, 2 * billed + 8 + 1000 * searches)
                        self.assertGreaterEqual(held, 2 * (128_000 + block) + 1000 * searches)
                        self.assertLessEqual(held, 2 * (128_000 + block + 2000) + 8 * 16 + 1000 * searches)
                        self.assertLessEqual(charged, held)

    async def test_search_results_raise_the_input_of_a_streamed_answer(self):
        price = TextRates(1, 1, reserve_max_output=True, web_search_per_call=1000)
        ran = {"type": "content_block_start", "index": 0, "content_block": {"type": "server_tool_use", "id": "s", "name": "web_search", "input": {}}}
        body = {"model": "claude", "max_tokens": 9, "stream": True, "messages": [{"role": "user", "content": "Hi"}],
                "tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 5}]}
        first = {"input_tokens": 2679, "cache_read_input_tokens": 100, "output_tokens": 3}
        for name, blocks, last, cut, charged in (
            ("one search", [ran], {"input_tokens": 10682, "output_tokens": 5, "server_tool_use": {"web_search_requests": 1}}, False, 10682 + 100 + 5 + 1000),
            ("three, with cache", [ran] * 3, {"input_tokens": 9000, "cache_read_input_tokens": 700, "output_tokens": 5, "server_tool_use": {"web_search_requests": 3}}, False, 9705 + 3000),
            ("hidden blocks", [], {"input_tokens": 9000, "output_tokens": 5, "server_tool_use": {"web_search_requests": 2}}, False, 9105 + 2000),
            ("over several windows", [ran] * 5, {"input_tokens": 5_000_000, "output_tokens": 5, "server_tool_use": {"web_search_requests": 5}}, False, 5_000_105 + 5000),
            ("impossible", [ran] * 5, {"input_tokens": 7_000_000, "output_tokens": 5, "server_tool_use": {"web_search_requests": 5}}, False, None),
            ("lower", [ran], {"input_tokens": 9, "output_tokens": 5, "server_tool_use": {"web_search_requests": 1}}, False, None),
            ("no tool ran", [], {"input_tokens": 9000, "output_tokens": 5}, False, None),
            ("cut", [ran], {"input_tokens": 9000, "output_tokens": 5}, True, None),
        ):
            with self.subTest(name=name):
                await self.start(price=price, models={"claude": "anthropic/claude-sonnet-5-6"})
                events = [{"type": "message_start", "message": {"id": "m", "type": "message", "role": "assistant", "model": "m", "content": [], "usage": first}}, *blocks]
                if not cut:
                    events += [{"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": last}, {"type": "message_stop"}]
                self.reply = 200, "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events), {"content-type": "text/event-stream"}
                self.assertEqual((await self.api.post(MESSAGES, json=body)).status_code, 200)
                balance = await self.budget.snapshot()
                self.assertEqual((balance.committed, balance.held > 0), (charged or 0, charged is None))

    async def test_chat_runs_no_provider_tools_under_a_budget(self):
        hi = {"model": "any", "max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]}
        plain = {"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}
        for change in (
            {"tools": [{"type": "openrouter:web_search"}]}, {"tools": [plain, {"type": "web_search_preview"}]}, {"tools": [{"googleSearch": {}}]},
            {"plugins": [{"id": "web"}]}, {"models": ["x/y"]}, {"route": "fallback"}, {"web_search_options": {"a": 1}}, {"search_parameters": {"mode": "on"}},
        ):
            for strict in (False, True):
                with self.subTest(change=change, strict=strict):
                    await self.start(price=TextRates(1, 1, reserve_max_output=strict), models={"any": "openrouter/vendor/model"})
                    await self.refused({**hi, **change}, path=CHAT)
        await self.start(price=TextRates(1, 1), models={"any": "openrouter/vendor/model"})
        self.reply = 500, {"error": {"message": "failed"}}
        self.assertEqual((await self.api.post(CHAT, json={**hi, "tools": [plain]})).status_code, 500)

    async def test_images_hold_the_most_they_can_cost(self):
        small = "data:image/png;base64," + base64.b64encode(
            b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" + (1920).to_bytes(4) + (1080).to_bytes(4) + bytes(3000)).decode()
        chat = {"model": "mini", "max_tokens": 100, "messages": [{"role": "user", "content": [
            {"type": "text", "text": "What?"}, {"type": "image_url", "image_url": {"url": small}}]}]}
        shot = {"type": "input_image", "image_url": small, "detail": "high"}
        body = {"model": "mini", "max_output_tokens": 100, "input": [
            {"role": "user", "content": [{"type": "input_text", "text": "What?"}, shot]},
            {"type": "custom_tool_call", "call_id": "c", "name": "exec", "input": "look"},
            {"type": "custom_tool_call_output", "call_id": "c", "output": [shot]},
        ]}
        picture = {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": small[22:]}}
        messages = {"model": "claude", "max_tokens": 100, "messages": [{"role": "user", "content": [
            picture, {"type": "tool_result", "tool_use_id": "t", "content": [picture]}]}]}
        for path, request, tokens in ((CHAT, chat, 5019), (RESPONSES, body, 2 * 5019), (MESSAGES, messages, 2 * 4784)):
            for strict in (False, True):
                with self.subTest(path=path, strict=strict):
                    await self.start(price=TextRates(1, 0, reserve_max_output=strict), models={**MODELS, "claude": "anthropic/claude-sonnet-5-6"})
                    self.reply = 500, {"error": {"message": "failed"}}
                    reply = await self.api.post(path, json=request)
                    self.assertEqual((reply.status_code, len(self.sent)), (500, 1), reply.text)
                    held = (await self.budget.snapshot()).held
                    # The strict hold adds every byte that is not part of an image, and the margins.
                    self.assertTrue(tokens <= held < tokens + (2500 if strict else 300), (tokens, held))
        await self.start(price=TextRates(1, 1), models={"own": "cohere/command-r-plus-08-2024"})
        await self.refused({**chat, "model": "own"}, path=CHAT)

    async def test_what_a_provider_charges_beyond_tokens_never_runs_unpriced(self):
        hi = {"max_tokens": 9, "messages": [{"role": "user", "content": "Hi"}]}
        for path, extra in (
            *((MESSAGES, {"tools": [{"type": kind, "name": "x"}]}) for kind in (
                "web_fetch_20250910", "code_execution_20250825", "tool_search_tool_regex_20251119")),
            (MESSAGES, {"mcp_servers": [{"type": "url", "url": "https://a.example", "name": "a"}]}), (MESSAGES, {"speed": "fast"}),
            (MESSAGES, {"inference_geo": "us"}), (MESSAGES, {"service_tier": "priority"}), (MESSAGES, {"container": "c"}),
            (MESSAGES, {"context_management": {"edits": [{"type": "compact_20260112"}]}}), (CHAT, {"service_tier": "priority"}),
        ):
            for strict in (False, True):
                with self.subTest(extra=extra, strict=strict):
                    await self.start(price=TextRates(1, 1, reserve_max_output=strict), models={"claude": "anthropic/claude-sonnet-5-6", "chat": "openai/gpt-4.1-mini"})
                    text = await self.refused({**hi, "model": "claude" if path == MESSAGES else "chat", **extra}, path=path)
                    self.assertIn("budget covers tokens", text)
        await self.start(price=TextRates(1, 1), models={"claude": "anthropic/claude-sonnet-5-6"})
        tools = [{"type": "bash_20250124", "name": "bash"}, {"name": "f", "input_schema": {"type": "object"}}]
        self.assertEqual((await self.api.post(MESSAGES, json={**hi, "model": "claude", "tools": tools})).status_code, 200)

    async def test_a_spent_budget_tells_clients_to_stop(self):
        models = {**MODELS, "claude": "anthropic/claude-sonnet-5-6", "gemini": "gemini/gemini-2.5-flash"}
        await self.start(price=TextRates(10**9, 1), models=models)
        hi = [{"role": "user", "content": "Hi"}]
        for path, body in (
            (CHAT, {"model": "mini", "messages": hi, "max_tokens": 9}), (MESSAGES, {"model": "claude", "messages": hi, "max_tokens": 9}),
            (RESPONSES, {"model": "mini", "input": "Hi"}),
            ("/v1beta/models/gemini:generateContent", {"contents": [{"role": "user", "parts": [{"text": "Hi"}]}]}),
        ):
            reply = await self.api.post(path, json=body)
            self.assertEqual((reply.status_code, reply.headers.get("x-should-retry")), (429, "false"), (path, reply.text))
        await self.start(price=None, limits={"a": MinuteLimiter(rpm=1)})
        for status in (200, 429):
            reply = await self.api.post(RESPONSES, json={"model": "mini", "input": "Hi"})
            self.assertEqual((reply.status_code, reply.headers.get("x-should-retry")), (status, None))
        self.assertIn("retry-after", reply.headers)

    async def test_the_providers_own_advice_reaches_the_client(self):
        await self.start()
        for body in ({"model": "mini", "input": "Hi"}, CODEX):
            for value, expected in (("false", "false"), ("true", None), ("secret", None)):
                self.reply = 500, {"error": {"message": "failed"}}, {"x-should-retry": value}
                reply = await self.api.post(RESPONSES, json=body)
                self.assertEqual((reply.status_code, reply.headers.get("x-should-retry")), (500, expected))

    async def test_stored_references_name_the_setting(self):
        await self.start()
        user = {"role": "user", "content": "Hi"}
        for change in (
            {"input": [user, {"type": "item_reference", "id": "msg_1"}]}, {"previous_response_id": "resp_1"}, {"store": True},
        ):
            self.assertIn("Set store to false", await self.refused({"model": "mini", "input": [user], **change}))

    async def test_free_calls_need_no_price_and_take_no_money(self):
        models = {"claude": "anthropic/claude-sonnet-5-6", "moderate": "openai/omni-moderation-latest", "other": "mistral/mistral-moderation-latest"}
        await self.start(price=TextRates(10**9, 10**9), models=models)
        self.reply = 200, {"input_tokens": 9}
        reply = await self.api.post(MESSAGES + "/count_tokens", json={"model": "claude", "messages": [{"role": "user", "content": "Hi"}]})
        self.assertEqual((reply.status_code, reply.json()), (200, {"input_tokens": 9}))
        self.assertEqual((await self.budget.snapshot()).held, 0)

    async def test_a_new_text_model_works_in_chat(self):
        names = ("gpt-6.2-sol", "gpt-7", "gpt-6.2-search", "gpt-6-audio", "gpt-7-realtime", "gpt-6-tts", "my-model", "gpt-5-chat-9")
        await self.start(models={name: "openai/" + name for name in names})
        self.reply = 200, {"id": "c", "object": "chat.completion", "created": 1, "model": "m", "choices": [
            {"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "Hi"}}]}
        body = {"messages": [{"role": "user", "content": "Hi"}], "max_completion_tokens": 9, "reasoning_effort": "low",
                "tools": [{"type": "function", "function": {"name": "f", "parameters": {"type": "object"}}}], "tool_choice": "auto"}
        for name in names[:2]:
            self.assertEqual((await self.api.post(CHAT, json={"model": name, **body})).status_code, 200, name)
            sent = json.loads(self.sent[-1].content)
            self.assertEqual((sent["model"], sent["reasoning_effort"], sent["tool_choice"]), (name, "low", "auto"))
        for name in names[2:]:
            self.assertIn("bundled", await self.refused({"model": name, **body}, path=CHAT))

    async def test_nothing_else_gets_through(self):
        await self.start()
        user = {"role": "user", "content": "Hi"}

        def tools(*declared):
            yield {"model": "sol", "input": [user], "tools": list(declared)}
            yield {"model": "sol", "input": [{"type": "additional_tools", "role": "developer", "tools": list(declared)}, user]}

        hosted = [{"type": kind} for kind in (
            "file_search", "code_interpreter", "image_generation", "mcp", "computer", "shell", "tool_search",
            "web_search_preview", "web_search_2025_08_26", "programmatic_tool_calling", "video_read",
        )]
        wrong = [
            *hosted, *({**NAMESPACE, "tools": [tool]} for tool in (*hosted, SEARCH, NAMESPACE)),
            {**NAMESPACE, "tools": []}, {**NAMESPACE, "extra": 1}, {**SEARCH, "extra": 1}, {**EXEC, "extra": 1},
            {**EXEC, "allowed_callers": ["programmatic"]}, {**EXEC, "format": {"type": "grammar"}}, {"type": "custom"},
            {**NAMESPACE, "tools": [{**function("a"), "defer_loading": True}]}, {**EXEC, "name": "a b"},
        ]
        for tool in wrong:
            for body in tools(tool):
                with self.subTest(body=body):
                    await self.refused(body)
        for change in (
            {"client_metadata": {"a": 1}}, {"client_metadata": "a"}, {"client_data": {}}, {"metadata": {"a": "b"}},
            {"input": [{**user, "id": "ms_1"}]}, {"input": [{**user, "type": "message", "id": 1}]},
            {"input": [{"type": "additional_tools", "role": "user", "tools": []}, user]},
            {"input": [{"type": "custom_tool_call", "call_id": "c", "name": "a", "input": "", "caller": {}}, user]},
            {"input": [{"type": "custom_tool_call_output", "call_id": "c", "output": [{"type": "input_file", "file_id": "f"}]}]},
        ):
            with self.subTest(change=change):
                await self.refused({"model": "sol", "input": [user], **change})

    async def test_tool_rules_cover_the_new_shapes(self):
        await self.start(tools={"sol": ["wait"]})
        for body in (CODEX, {"model": "sol", "input": "Hi", "tools": [NAMESPACE]}):
            await self.refused(body, 403)
        user = [{"role": "user", "content": "Hi"}]
        for tool in (NAMESPACE, {**NAMESPACE, "name": "wait"}, EXEC, {**EXEC, "name": "wait"}, SEARCH):
            await self.refused({"model": "sol", "messages": user, "tools": [tool]}, 403, CHAT)


if __name__ == "__main__":
    unittest.main()
