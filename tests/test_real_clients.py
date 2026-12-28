"""Requests as real applications send them, reduced to synthetic text, with and without a budget."""

import copy
import json
import unittest
from uuid import uuid4

import httpx

from forgebench_gateway.gateway_core.budget import MemoryBudget
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.text_pricing import NOT_ONLY_TOKENS, TextRates, scoped_text_budget_admit
from forgebench_gateway.standalone import create_app

RESPONSES, CHAT = "/v1/responses", "/v1/chat/completions"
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
    async def start(self, *, price=None, tools=None, models=MODELS):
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
                "ANTHROPIC_API_KEY": "provider-key",
            },
            client_keys=keys, mock_provider=self.provider, tool_allowlists=tools, **options,
        )
        await self.enterAsyncContext(app.router.lifespan_context(app))
        self.api = await self.enterAsyncContext(httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://gateway",
            headers={"Authorization": "Bearer client", "originator": "codex_exec"},
        ))

    def provider(self, request):
        self.sent.append(request)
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
        self.assertIn("output limit", await self.refused(body))
        await self.start(price=TextRates(0, 10**9, reserve_max_output=True, max_output_tokens=2))
        self.assertIn("insufficient_quota", await self.refused(body, 429))
        for wrong in (0, -1, True, "9", 2**53):
            with self.assertRaises(ValueError):
                TextRates(1, 1, max_output_tokens=wrong)

    async def test_search_runs_only_without_a_budget(self):
        body = {"model": "mini", "input": "Hi", "tools": [function("shell"), SEARCH]}
        hidden = {"model": "mini", "input": [
            {"type": "additional_tools", "role": "developer", "tools": [SEARCH]}, {"role": "user", "content": "Hi"},
        ]}
        await self.start()
        for request in (body, hidden):
            self.assertEqual((await self.api.post(RESPONSES, json=request)).status_code, 200)
        self.assertEqual(json.loads(self.sent[0].content)["tools"], body["tools"])
        await self.start(price=TextRates(2, 5))
        for request in (body, hidden):
            self.assertIn(NOT_ONLY_TOKENS, await self.refused(request))
        # An earlier search is history. It was charged when it ran.
        past = {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search", "query": "ferry"}}
        reply = await self.api.post(RESPONSES, json={"model": "mini", "input": [past, {"role": "user", "content": "Hi"}]})
        self.assertEqual(reply.status_code, 200, reply.text)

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
            {"input": [user, {"type": "item_reference", "id": "msg_1"}]},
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
