"""Strict budgets, the default: whatever arrives at once, spent and held money never pass the cap."""

import asyncio
import json
import random
import unittest
from datetime import datetime, timezone
from pathlib import Path
from tempfile import TemporaryDirectory
from uuid import uuid4

import httpx
from test_settlement import Valkey, holds

from forgebench_gateway.gateway_core.budget import MemoryBudget
from forgebench_gateway.gateway_core.budget_policy import budget_hooks, provision_budget_db
from forgebench_gateway.gateway_core.client_keys import ClientAccess, MemoryClientKeys
from forgebench_gateway.gateway_core.errors import ConfigurationError
from forgebench_gateway.gateway_core.policy import _describe_holds, _model_prices
from forgebench_gateway.gateway_core.text_pricing import TextRates, scoped_text_budget_admit
from forgebench_gateway.gateway_core.valkey_budget import provision_month
from forgebench_gateway.gateway_core.valkey_policy import configure
from forgebench_gateway.standalone import create_app

MODELS = {"mini": "openai/gpt-4o-mini", "claude": "anthropic/claude-sonnet-4-5", "sol": "openai/gpt-6-sol"}
CAP = 200_000
TEXTS = ("word " * 80, "f3a9c1e07b" * 60, "🍕🏽‍🚀" * 40, "예산 한도 " * 60, "!@#$%^&*()" * 50, "\n\t\\\"" * 90)


class StrictBudgetTest(unittest.IsolatedAsyncioTestCase):
    async def start(self, store, folder, *, strict=True, cap=CAP):
        self.store, self.random, self.sent = store, random.Random(7), 0
        prices = {
            tuple(name.split("/")): TextRates(2, 8, reserve_max_output=strict, max_output_tokens=4096) for name in MODELS.values()
        }
        if store == "memory":
            self.budget = MemoryBudget(cap)
            hooks = dict(client_admit=scoped_text_budget_admit({"a": self.budget}, prices, lambda _: uuid4().hex))
        elif store == "sqlite":
            self.path = Path(folder).resolve() / "spend.db"
            admit, _ = budget_hooks(self.path, {"a": {"daily": cap}}, {}, {}, prices, {}, ledger_id=provision_budget_db(self.path))
            hooks = dict(client_admit=admit)
        else:
            self.valkey = Valkey()
            await provision_month(self.valkey, "test", datetime.now(timezone.utc).strftime("%Y-%m"))
            hooks = {"_owned_valkey_client": self.valkey} | configure(
                self.valkey, "test", {"a": {"daily": cap}}, {}, {}, prices, {}, set(), allowances="with" in store,
            )
            hooks.pop("client_unit_admit")
        keys = MemoryClientKeys()
        keys.register("key", ClientAccess("a", frozenset(MODELS)))
        app = create_app(
            environ={"FORGEBENCH_GATEWAY_MODELS": json.dumps(MODELS), "OPENAI_API_KEY": "k", "ANTHROPIC_API_KEY": "k"},
            client_keys=keys, mock_provider=self.provider, **hooks,
        )
        self.lifespan = app.router.lifespan_context(app)
        await self.lifespan.__aenter__()
        self.api = httpx.AsyncClient(
            transport=httpx.ASGITransport(app=app), base_url="http://gateway", headers={"Authorization": "Bearer key"},
        )

    async def stop(self):
        await self.api.aclose()
        await self.lifespan.__aexit__(None, None, None)

    async def provider(self, request):
        """Bills every byte of the text as a token, a tool prompt, and the longest reply or less."""
        self.sent += 1
        body = json.loads(request.content)
        await asyncio.sleep(self.random.random() / 50)
        if self.random.random() < .05:
            return httpx.Response(self.random.choice((429, 500, 529)), json={"error": {"message": "failed"}})
        used = sum(len(str(m.get("content")).encode()) for m in body.get("messages", ())) + len(str(body.get("input", "")).encode())
        limit = body.get("max_tokens") or body.get("max_completion_tokens") or body.get("max_output_tokens") or 4096
        out = self.random.choice((limit, limit, limit // 3, 1)) * body.get("n", 1)
        if request.url.path == "/v1/messages":
            return httpx.Response(200, json={
                "id": "m", "type": "message", "role": "assistant", "model": "m", "stop_reason": "end_turn", "content": [],
                "usage": {"input_tokens": used, "output_tokens": out}})
        if request.url.path == "/v1/responses":
            return httpx.Response(200, json={
                "id": "r", "object": "response", "status": "completed", "model": "m", "output": [], "error": None,
                "usage": {"input_tokens": used, "output_tokens": out, "total_tokens": used + out}})
        return httpx.Response(200, json={
            "id": "c", "object": "chat.completion", "created": 1, "model": "m", "usage": {
                "prompt_tokens": used, "completion_tokens": out, "total_tokens": used + out},
            "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "x"}}]})

    async def total(self):
        if self.store == "memory":
            balance = await self.budget.snapshot()
            return balance.committed, balance.held
        if self.store == "sqlite":
            rows = holds(self.path).values()
            return sum(a or 0 for _, a in rows), sum(e for e, a in rows if a is None)
        ((_, committed, held),) = [v for k, v in self.valkey.ledger.balances().items() if "client:a" in str(k)][:1]
        return committed, held

    async def test_a_burst_never_passes_the_cap(self):
        for store in ("memory", "sqlite", "valkey", "valkey with allowances"):
            with self.subTest(store=store), TemporaryDirectory() as folder:
                await self.start(store, folder)
                rng, worst = random.Random(1), 0

                async def one():
                    nonlocal worst
                    text, limit = rng.choice(TEXTS), rng.choice((1, 50, 300))
                    path, body = rng.choice((
                        ("/v1/chat/completions", {"model": "mini", "messages": [{"role": "user", "content": text}], "max_tokens": limit, "n": rng.choice((1, 3))}),
                        ("/v1/messages", {"model": "claude", "messages": [{"role": "user", "content": "a"}, {"role": "assistant", "content": text}, {"role": "user", "content": "b"}], "max_tokens": limit}),
                        ("/v1/responses", {"model": "sol", "input": text, **rng.choice(({}, {"max_output_tokens": limit}))}),
                    ))
                    reply = await self.api.post(path, json=body)
                    self.assertIn(reply.status_code, (200, 429, 500, 529), reply.text)
                    committed, held = await self.total()
                    worst = max(worst, committed + held)

                for _ in range(3):
                    await asyncio.gather(*(one() for _ in range(200)))
                self.assertLessEqual(worst, CAP)
                self.assertGreater(self.sent, 20)
                await self.stop()

    async def test_the_relaxed_mode_still_lets_a_burst_pass_the_cap(self):
        with TemporaryDirectory() as folder:
            await self.start("memory", folder, strict=False, cap=30_000)
            body = {"model": "mini", "messages": [{"role": "user", "content": "Write a novel."}], "max_tokens": 4096}
            await asyncio.gather(*(self.api.post("/v1/chat/completions", json=body) for _ in range(200)))
            self.assertGreater((await self.total())[0], 10 * 30_000)
            await self.stop()

    async def test_more_usage_than_the_hold_waits_for_the_operator(self):
        with TemporaryDirectory() as folder:
            async def absurd(_):
                return httpx.Response(200, json={
                    "id": "c", "object": "chat.completion", "created": 1, "model": "m", "usage": {
                        "prompt_tokens": 9000, "completion_tokens": 1, "total_tokens": 9001},
                    "choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "x"}}]})
            self.provider = absurd
            await self.start("memory", folder)
            with self.assertLogs("forgebench_gateway.gateway_core.budget", "WARNING") as logs:
                reply = await self.api.post("/v1/chat/completions", json={
                    "model": "mini", "messages": [{"role": "user", "content": "w" * 400}], "max_tokens": 1})
            self.assertEqual(reply.status_code, 200)
            self.assertIn("stays pending", logs.output[0])
            committed, held = await self.total()
            self.assertEqual((committed, held > 0), (0, True))
            await self.stop()

    def test_the_policy_is_strict_unless_it_says_otherwise(self):
        price = {"input_per_token": 1, "output_per_token": 2}
        text, units = _model_prices({"model_prices": {
            "openai": {
                "gpt-4o-mini": {"text": price}, "gpt-4.1": {"text": {**price, "reserve_max_output": False}},
                "unknown-9": {"text": price}, "text-embedding-3-small": {"embeddings_input_per_token": 1},
                "text-embedding-3-large": {"embeddings_input_per_token": 1, "reserve_max_output": False},
                "gpt-5": {"text": {**price, "max_output_tokens": 7}},
            },
            "azure": {"gpt-4o-mini": {"text": price}},
        }})
        found = {key[1]: (rate.reserve_max_output, rate.max_output_tokens) for key, rate in text.items() if key[0] == "openai"}
        self.assertEqual(found, {
            "gpt-4o-mini": (True, 16384), "gpt-4.1": (False, 32768), "unknown-9": (True, None), "gpt-5": (True, 7)})
        self.assertEqual(units.strict_embeddings, {("openai", "text-embedding-3-small")})
        self.assertEqual(_describe_holds(text, units), (
            "Budget holds: strict: openai/gpt-4o-mini, openai/gpt-5, openai/text-embedding-3-small; "
            "strict, needs a limit in the request: azure/gpt-4o-mini, openai/unknown-9; "
            "relaxed: openai/gpt-4.1, openai/text-embedding-3-large; "
            "web search refused, no price: azure/gpt-4o-mini, openai/gpt-4.1, openai/gpt-4o-mini, openai/gpt-5, openai/unknown-9"))
        text, units = _model_prices({"cost_estimate_units_per_usd": 10**6, "model_prices": {
            "openai": {"a": {"text": price}, "b": {"text": {**price, "web_search_per_call": 5, "max_web_searches": 3}}},
            "azure": {"c": {"text": price}}}})
        self.assertEqual([(r.web_search_per_call, r.max_web_searches) for r in text.values()], [(10_000, 10), (5, 3), (None, 10)])
        self.assertIn(
            "web search at the list price of $10 per 1,000: openai/a (10000 units); web search at the policy's price: openai/b (5 units); "
            "web search refused, no price: azure/c", _describe_holds(text, units))
        for wrong in ({"reserve_max_output": True}, {"text": price, "reserve_max_output": 1}, {"text": {**price, "max_output_tokens": 0}}):
            with self.assertRaises(ConfigurationError):
                _model_prices({"model_prices": {"openai": {"m": wrong}}})


if __name__ == "__main__":
    unittest.main()
